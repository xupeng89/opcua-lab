//! 嵌套结构数组字段端到端测试：schema 解析、整值/字段写入、订阅展开与历史样本。

use std::{collections::HashMap, time::Duration};

use comm_config::OpcuaConfig;
use comm_core::{PointStore, PointValue, StructureFieldValue};
use comm_opcua::{
    client::{
        ClientHandle, HistoryReadOptions, NodeRef, StructFieldKind, SubscriptionOptions,
        SubscriptionSession, prepare_struct_field_write, read_history_raw, read_point_metadata,
        read_typed_value_with_schema, write_prepared, write_typed_value,
    },
    security::SecuritySettings,
    server::{start_server_instance, sync_points_to_store},
};
use comm_points::{PointsConfig, validate_points};
use opcua::types::{Variant, custom::DynamicStructure};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

const POINTS: &str = r#"
[history]
enabled = true
capacity = 8

[[objects]]
id = "plant"
browse_name = "Plant"
display_name = "Plant"

[[struct_types]]
id = "DeviceConfig"
display_name = "设备配置"
fields = [
  { name = "Name", data_type = "string" },
  { name = "Gain", data_type = "double" },
]

[[struct_types]]
id = "RackConfig"
display_name = "机架配置"
fields = [
  { name = "Label", data_type = "string" },
  { name = "Devices", data_type = "structure", struct_type = "DeviceConfig", value_rank = 1 },
]

[[points]]
id = "rack"
parent = "plant"
browse_name = "Rack"
display_name = "Rack"
data_type = "structure"
struct_type = "RackConfig"
initial_value = { Label = "init", Devices = [{ Name = "A", Gain = 1.0 }, { Name = "B", Gain = 2.0 }] }
access = "read_write"
"#;

fn free_port() -> u16 {
    std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

fn test_config(port: u16) -> OpcuaConfig {
    OpcuaConfig {
        endpoint: format!("opc.tcp://127.0.0.1:{port}/opcua-lab"),
        application_uri: "urn:opcua-lab:structure-nested-arrays-test".to_owned(),
        namespace_uris: vec!["urn:opcua-lab:structure-nested-arrays".to_owned()],
        namespace_aliases: HashMap::new(),
        security_policy: "None".to_owned(),
        security_mode: "None".to_owned(),
        subscription: None,
        reliability: None,
        security: None,
        discovery: None,
        events: None,
        lds_server: None,
        mapping_cache_path: None,
    }
}

fn stored_structure(store: &PointStore) -> comm_core::StructureValue {
    let PointValue::Structure(structure) = store.get("rack").expect("rack stored").value else {
        panic!("rack point should stay structure in PointStore");
    };
    structure
}

fn device(name: &str, gain: f64) -> comm_core::StructureValue {
    comm_core::StructureValue {
        fields: vec![
            comm_core::StructureField {
                name: "Name".into(),
                value: StructureFieldValue::String(name.into()),
            },
            comm_core::StructureField {
                name: "Gain".into(),
                value: StructureFieldValue::Double(gain),
            },
        ],
    }
}

async fn wait_for_history_label(
    client: &ClientHandle,
    node: &NodeRef,
    expected_label: &str,
) -> comm_opcua::client::HistoryReadPage {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    loop {
        let page = read_history_raw(client, node.clone(), &HistoryReadOptions::default())
            .await
            .expect("read history");
        let matched = page.values.last().is_some_and(|value| {
            let Some(Variant::ExtensionObject(object)) = value.value.as_ref() else {
                return false;
            };
            object
                .inner_as::<DynamicStructure>()
                .and_then(|dynamic| match dynamic.get_field_by_name("Label") {
                    Some(Variant::String(label)) => Some(label.as_ref() == expected_label),
                    _ => None,
                })
                .unwrap_or(false)
        });
        if matched {
            return page;
        }
        if tokio::time::Instant::now() >= deadline {
            panic!(
                "历史样本未出现预期 Label={expected_label}: actual={}",
                page.values.len()
            );
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

#[tokio::test]
async fn nested_structure_array_schema_read_write_subscription_and_history() {
    let port = free_port();
    let config = test_config(port);
    let points: PointsConfig = toml::from_str(POINTS).unwrap();
    validate_points(&points).expect("嵌套结构数组配置应通过校验");
    let store = PointStore::new(256);
    sync_points_to_store(&store, &points).unwrap();
    let cancel = CancellationToken::new();
    let server = start_server_instance(&config, &points, store.clone(), cancel.child_token())
        .await
        .expect("start server");
    let security = SecuritySettings::from_config(&config).unwrap();
    let client = ClientHandle::connect(&config, &security)
        .await
        .expect("connect client");
    let ns = *server
        .shared()
        .namespaces
        .read()
        .unwrap()
        .get("urn:opcua-lab:structure-nested-arrays")
        .expect("primary namespace registered");
    let rack_node = NodeRef::string(ns, "rack");

    // 元数据：Devices 字段解析为嵌套结构数组并携带元素 schema。
    let metadata = read_point_metadata(&client, rack_node.clone())
        .await
        .expect("read rack metadata");
    let schema = metadata.struct_schema.expect("rack point schema");
    assert_eq!(
        schema.type_id.as_ref(),
        Some(&NodeRef::string(ns, "RackConfig"))
    );
    let kinds: Vec<StructFieldKind> = schema.fields.iter().map(|field| field.kind).collect();
    assert_eq!(
        kinds,
        [StructFieldKind::String, StructFieldKind::StructureArray]
    );
    let devices_meta = &schema.fields[1];
    assert_eq!(
        devices_meta.type_id.as_ref(),
        Some(&NodeRef::string(ns, "DeviceConfig"))
    );
    let device_schema = devices_meta
        .structure
        .as_deref()
        .expect("Devices should carry nested element schema");
    assert_eq!(
        device_schema
            .fields
            .iter()
            .map(|field| field.kind)
            .collect::<Vec<_>>(),
        [StructFieldKind::String, StructFieldKind::Double]
    );

    // 初始值读取：结构数组字段展开为 JSON 对象数组。
    let initial_text = read_typed_value_with_schema(&client, rack_node.clone(), Some(&schema))
        .await
        .expect("read rack initial value");
    let initial_json: serde_json::Value =
        serde_json::from_str(&initial_text).expect("rack value should be JSON");
    assert_eq!(initial_json["Label"], serde_json::json!("init"));
    assert_eq!(
        initial_json["Devices"],
        serde_json::json!([{"Name":"A","Gain":1.0},{"Name":"B","Gain":2.0}])
    );

    // 整值 JSON 写入：结构数组字段保持 StructureArray 存入 PointStore。
    write_typed_value(
        &client,
        rack_node.clone(),
        r#"{"Label":"remote","Devices":[{"Name":"C","Gain":3.5}]}"#,
    )
    .await
    .expect("write nested array whole value");
    let stored = stored_structure(&store);
    assert_eq!(
        stored.field("Label"),
        Some(&StructureFieldValue::String("remote".to_owned()))
    );
    assert_eq!(
        stored.field("Devices"),
        Some(&StructureFieldValue::StructureArray(vec![device("C", 3.5)]))
    );

    // 字段级写入结构数组：输入为 JSON 对象数组文本。
    let prepared = prepare_struct_field_write(
        &client,
        rack_node.clone(),
        "Devices",
        r#"[{"Name":"D","Gain":4.0},{"Name":"E","Gain":5.0}]"#,
    )
    .await
    .expect("prepare nested array field write");
    write_prepared(&client, &prepared)
        .await
        .expect("write nested array field");
    let stored = stored_structure(&store);
    assert_eq!(
        stored.field("Devices"),
        Some(&StructureFieldValue::StructureArray(vec![
            device("D", 4.0),
            device("E", 5.0),
        ]))
    );
    assert_eq!(
        stored.field("Label"),
        Some(&StructureFieldValue::String("remote".to_owned()))
    );

    // 整值写入空数组应允许。
    write_typed_value(
        &client,
        rack_node.clone(),
        r#"{"Label":"empty","Devices":[]}"#,
    )
    .await
    .expect("write empty nested array");
    let stored = stored_structure(&store);
    assert_eq!(
        stored.field("Devices"),
        Some(&StructureFieldValue::StructureArray(Vec::new()))
    );

    // 订阅：通知值按 schema 展开，结构数组字段为 JSON 对象数组。
    write_typed_value(
        &client,
        rack_node.clone(),
        r#"{"Label":"sub-start","Devices":[{"Name":"F","Gain":6.0}]}"#,
    )
    .await
    .expect("restore non-empty nested array");
    let (tx, mut rx) = mpsc::channel(16);
    let mut schemas = HashMap::new();
    schemas.insert("rack".to_owned(), schema.clone());
    let subscription = SubscriptionSession::start_with_schemas(
        &client,
        &[("rack".to_owned(), rack_node.clone())],
        tx,
        SubscriptionOptions::default(),
        schemas,
    )
    .await
    .expect("start rack subscription");
    tokio::time::sleep(Duration::from_millis(200)).await;
    let prepared = prepare_struct_field_write(&client, rack_node.clone(), "Label", "sub")
        .await
        .expect("prepare label write");
    write_prepared(&client, &prepared)
        .await
        .expect("write label");
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    loop {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        let update = tokio::time::timeout(remaining, rx.recv())
            .await
            .expect("rack subscription timeout")
            .expect("rack subscription closed");
        if update.point_id == "rack"
            && let Some(value) = update.value.as_deref()
            && let Ok(json) = serde_json::from_str::<serde_json::Value>(value)
            && json["Label"] == serde_json::json!("sub")
        {
            assert_eq!(
                json["Devices"],
                serde_json::json!([{"Name":"F","Gain":6.0}])
            );
            break;
        }
    }
    subscription.shutdown().await;

    // 历史样本：结构数组字段按嵌套 ExtensionObject 数组编码并可按 schema 解码。
    let page = wait_for_history_label(&client, &rack_node, "sub").await;
    let last = page.values.last().expect("latest history sample");
    let Some(Variant::ExtensionObject(object)) = last.value.as_ref() else {
        panic!("结构历史样本应为 ExtensionObject，实际 {:?}", last.value);
    };
    let dynamic = object
        .inner_as::<DynamicStructure>()
        .expect("历史响应的结构 ExtensionObject 应按 schema 解码");
    assert_eq!(
        dynamic.get_field_by_name("Label"),
        Some(&Variant::String("sub".into()))
    );
    let Some(Variant::Array(array)) = dynamic.get_field_by_name("Devices") else {
        panic!("Devices history field should be Variant::Array");
    };
    let Variant::ExtensionObject(first) = &array.values[0] else {
        panic!("Devices array element should be ExtensionObject");
    };
    let first = first
        .inner_as::<DynamicStructure>()
        .expect("Devices element should decode as DynamicStructure");
    assert_eq!(
        first.get_field_by_name("Name"),
        Some(&Variant::String("F".into()))
    );
    assert_eq!(first.get_field_by_name("Gain"), Some(&Variant::Double(6.0)));

    client.disconnect().await.expect("disconnect");
    server.shutdown().await.expect("server shutdown");
}
