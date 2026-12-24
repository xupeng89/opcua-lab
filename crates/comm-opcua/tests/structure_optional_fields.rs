//! 结构可选字段端到端测试：schema、省略/null 读写、字段级修改、订阅与历史。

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

[[enums]]
id = "ProcessMode"
display_name = "过程模式"
variants = [
  { name = "Idle", value = 0 },
  { name = "Running", value = 10 },
]

[[struct_types]]
id = "InnerConfig"
display_name = "内层配置"
fields = [
  { name = "X", data_type = "double" },
]

[[struct_types]]
id = "OptionalConfig"
display_name = "可选字段配置"
fields = [
  { name = "Required", data_type = "string" },
  { name = "Gain", data_type = "double", optional = true },
  { name = "Mode", data_type = "enum", enum_type = "ProcessMode", optional = true },
  { name = "Inner", data_type = "structure", struct_type = "InnerConfig", optional = true },
  { name = "Curve", data_type = "double_array", optional = true },
]

[[points]]
id = "optional"
parent = "plant"
browse_name = "Optional"
display_name = "Optional"
data_type = "structure"
struct_type = "OptionalConfig"
initial_value = { Required = "init" }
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
        application_uri: "urn:opcua-lab:structure-optional-test".to_owned(),
        namespace_uris: vec!["urn:opcua-lab:structure-optional".to_owned()],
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
    let PointValue::Structure(structure) = store.get("optional").expect("optional stored").value
    else {
        panic!("optional point should stay structure in PointStore");
    };
    structure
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
                .and_then(|dynamic| match dynamic.get_field_by_name("Required") {
                    Some(Variant::String(text)) => Some(text.as_ref() == expected_label),
                    _ => None,
                })
                .unwrap_or(false)
        });
        if matched {
            return page;
        }
        if tokio::time::Instant::now() >= deadline {
            panic!(
                "历史样本未出现预期 Required={expected_label}: actual={}",
                page.values.len()
            );
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

#[tokio::test]
async fn optional_structure_fields_schema_read_write_subscription_and_history() {
    let port = free_port();
    let config = test_config(port);
    let points: PointsConfig = toml::from_str(POINTS).unwrap();
    validate_points(&points).expect("可选字段结构配置应通过校验");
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
        .get("urn:opcua-lab:structure-optional")
        .expect("primary namespace registered");
    let node = NodeRef::string(ns, "optional");

    // 元数据：StructureDefinition 的 is_optional 映射到 schema.optional。
    let metadata = read_point_metadata(&client, node.clone())
        .await
        .expect("read metadata");
    let schema = metadata.struct_schema.expect("optional point schema");
    let optional_flags: Vec<bool> = schema.fields.iter().map(|field| field.optional).collect();
    assert_eq!(optional_flags, [false, true, true, true, true]);
    let kinds: Vec<StructFieldKind> = schema.fields.iter().map(|field| field.kind).collect();
    assert_eq!(
        kinds,
        [
            StructFieldKind::String,
            StructFieldKind::Double,
            StructFieldKind::Enum,
            StructFieldKind::Structure,
            StructFieldKind::DoubleArray,
        ]
    );

    // 初始值：省略的可选字段读取为 null。
    let initial_text = read_typed_value_with_schema(&client, node.clone(), Some(&schema))
        .await
        .expect("read initial value");
    let initial_json: serde_json::Value =
        serde_json::from_str(&initial_text).expect("value should be JSON");
    assert_eq!(initial_json["Required"], serde_json::json!("init"));
    for field in ["Gain", "Mode", "Inner", "Curve"] {
        assert_eq!(initial_json[field], serde_json::Value::Null, "{field}");
    }
    let stored = stored_structure(&store);
    assert_eq!(stored.field("Gain"), Some(&StructureFieldValue::Null));

    // 整值写入：省略可选字段或写 null 均可；必填字段仍必须提供。
    write_typed_value(&client, node.clone(), r#"{"Required":"remote","Gain":1.5}"#)
        .await
        .expect("write optional whole value");
    let stored = stored_structure(&store);
    assert_eq!(
        stored.field("Required"),
        Some(&StructureFieldValue::String("remote".into()))
    );
    assert_eq!(
        stored.field("Gain"),
        Some(&StructureFieldValue::Double(1.5))
    );
    assert_eq!(stored.field("Mode"), Some(&StructureFieldValue::Null));
    assert!(
        write_typed_value(&client, node.clone(), r#"{"Required":null}"#)
            .await
            .is_err()
    );
    assert!(
        write_typed_value(&client, node.clone(), r#"{"Gain":2.0}"#)
            .await
            .is_err()
    );

    // 字段级写入：可选字段可写入新值，也可写 null 清空；必填字段不接受 null。
    let prepared = prepare_struct_field_write(&client, node.clone(), "Inner", r#"{"X":2.25}"#)
        .await
        .expect("prepare optional nested write");
    write_prepared(&client, &prepared)
        .await
        .expect("write optional nested");
    let prepared = prepare_struct_field_write(&client, node.clone(), "Gain", "null")
        .await
        .expect("prepare optional clear");
    write_prepared(&client, &prepared)
        .await
        .expect("clear optional field");
    let stored = stored_structure(&store);
    assert_eq!(stored.field("Gain"), Some(&StructureFieldValue::Null));
    let Some(StructureFieldValue::Structure(inner)) = stored.field("Inner") else {
        panic!("Inner should be nested structure");
    };
    assert_eq!(inner.field("X"), Some(&StructureFieldValue::Double(2.25)));

    // 订阅：通知 JSON 中未设置的可选字段为 null。
    let (tx, mut rx) = mpsc::channel(16);
    let mut schemas = HashMap::new();
    schemas.insert("optional".to_owned(), schema.clone());
    let subscription = SubscriptionSession::start_with_schemas(
        &client,
        &[("optional".to_owned(), node.clone())],
        tx,
        SubscriptionOptions::default(),
        schemas,
    )
    .await
    .expect("start subscription");
    tokio::time::sleep(Duration::from_millis(200)).await;
    let prepared = prepare_struct_field_write(&client, node.clone(), "Required", "sub")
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
            .expect("subscription timeout")
            .expect("subscription closed");
        if update.point_id == "optional"
            && let Some(value) = update.value.as_deref()
            && let Ok(json) = serde_json::from_str::<serde_json::Value>(value)
            && json["Required"] == serde_json::json!("sub")
        {
            assert_eq!(json["Gain"], serde_json::Value::Null);
            assert_eq!(json["Inner"]["X"], serde_json::json!(2.25));
            break;
        }
    }
    subscription.shutdown().await;

    // 历史样本：可选字段为空时编码为 Variant::Empty，可按 schema 解码。
    let page = wait_for_history_label(&client, &node, "sub").await;
    let last = page.values.last().expect("latest history sample");
    let Some(Variant::ExtensionObject(object)) = last.value.as_ref() else {
        panic!("结构历史样本应为 ExtensionObject");
    };
    let dynamic = object
        .inner_as::<DynamicStructure>()
        .expect("历史结构样本应可解码");
    assert_eq!(dynamic.get_field_by_name("Gain"), Some(&Variant::Empty));
    assert_eq!(
        dynamic.get_field_by_name("Required"),
        Some(&Variant::String("sub".into()))
    );

    client.disconnect().await.expect("disconnect");
    server.shutdown().await.expect("server shutdown");
}
