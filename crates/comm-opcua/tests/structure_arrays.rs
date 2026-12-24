//! 结构数组字段端到端测试：schema 解析、整值/字段写入与订阅展开。

use std::{collections::HashMap, time::Duration};

use comm_config::OpcuaConfig;
use comm_core::{PointStore, PointValue, StructureFieldValue};
use comm_opcua::{
    client::{
        ClientHandle, NodeRef, StructFieldKind, SubscriptionOptions, SubscriptionSession,
        prepare_struct_field_write, read_point_metadata, read_typed_value_with_schema,
        write_prepared, write_typed_value,
    },
    security::SecuritySettings,
    server::{start_server_instance, sync_points_to_store},
};
use comm_points::{PointsConfig, validate_points};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

const POINTS: &str = r#"
[[objects]]
id = "plant"
browse_name = "Plant"
display_name = "Plant"

[[struct_types]]
id = "TrendConfig"
display_name = "趋势配置"
fields = [
  { name = "Curve", data_type = "double_array" },
  { name = "Codes", data_type = "int32_array" },
  { name = "Label", data_type = "string" },
]

[[points]]
id = "trend"
parent = "plant"
browse_name = "Trend"
display_name = "Trend"
data_type = "structure"
struct_type = "TrendConfig"
initial_value = { Curve = [1.0, 2.5], Codes = [1, -2], Label = "init" }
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
        application_uri: "urn:opcua-lab:structure-arrays-test".to_owned(),
        namespace_uris: vec!["urn:opcua-lab:structure-arrays".to_owned()],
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
    let PointValue::Structure(structure) = store.get("trend").expect("trend stored").value else {
        panic!("trend point should stay structure in PointStore");
    };
    structure
}

#[tokio::test]
async fn structure_array_fields_schema_read_write_and_subscription() {
    let port = free_port();
    let config = test_config(port);
    let points: PointsConfig = toml::from_str(POINTS).unwrap();
    validate_points(&points).expect("结构数组字段配置应通过校验");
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
        .get("urn:opcua-lab:structure-arrays")
        .expect("primary namespace registered");
    let trend_node = NodeRef::string(ns, "trend");

    // 元数据：double_array / int32_array 字段解析为对应数组类型。
    let metadata = read_point_metadata(&client, trend_node.clone())
        .await
        .expect("read trend metadata");
    let schema = metadata.struct_schema.expect("trend point schema");
    assert_eq!(
        schema.type_id.as_ref(),
        Some(&NodeRef::string(ns, "TrendConfig"))
    );
    let kinds: Vec<StructFieldKind> = schema.fields.iter().map(|field| field.kind).collect();
    assert_eq!(
        kinds,
        [
            StructFieldKind::DoubleArray,
            StructFieldKind::Int32Array,
            StructFieldKind::String,
        ]
    );

    // 初始值读取：数组字段展开为 JSON 数组。
    let initial_text = read_typed_value_with_schema(&client, trend_node.clone(), Some(&schema))
        .await
        .expect("read trend initial value");
    let initial_json: serde_json::Value =
        serde_json::from_str(&initial_text).expect("trend value should be JSON");
    assert_eq!(initial_json["Curve"], serde_json::json!([1.0, 2.5]));
    assert_eq!(initial_json["Codes"], serde_json::json!([1, -2]));
    assert_eq!(initial_json["Label"], serde_json::json!("init"));

    // 整值 JSON 写入：数组字段保持原始类型存入 PointStore。
    write_typed_value(
        &client,
        trend_node.clone(),
        r#"{"Curve":[3.5,4.0],"Codes":[7,-8],"Label":"remote"}"#,
    )
    .await
    .expect("write array whole value");
    let stored = stored_structure(&store);
    assert_eq!(
        stored.field("Curve"),
        Some(&StructureFieldValue::DoubleArray(vec![3.5, 4.0]))
    );
    assert_eq!(
        stored.field("Codes"),
        Some(&StructureFieldValue::Int32Array(vec![7, -8]))
    );

    // 字段级写入数组字段：输入按 `[a, b]` 文本解析。
    let prepared = prepare_struct_field_write(&client, trend_node.clone(), "Curve", "[5.25, 6]")
        .await
        .expect("prepare curve field write");
    write_prepared(&client, &prepared)
        .await
        .expect("write curve field");
    let stored = stored_structure(&store);
    assert_eq!(
        stored.field("Curve"),
        Some(&StructureFieldValue::DoubleArray(vec![5.25, 6.0]))
    );
    assert_eq!(
        stored.field("Label"),
        Some(&StructureFieldValue::String("remote".to_owned()))
    );

    let prepared = prepare_struct_field_write(&client, trend_node.clone(), "Codes", "[9, -10]")
        .await
        .expect("prepare codes field write");
    write_prepared(&client, &prepared)
        .await
        .expect("write codes field");
    let stored = stored_structure(&store);
    assert_eq!(
        stored.field("Codes"),
        Some(&StructureFieldValue::Int32Array(vec![9, -10]))
    );

    // 订阅：通知值按 schema 展开，数组字段为 JSON 数组。
    let (tx, mut rx) = mpsc::channel(16);
    let mut schemas = HashMap::new();
    schemas.insert("trend".to_owned(), schema.clone());
    let subscription = SubscriptionSession::start_with_schemas(
        &client,
        &[("trend".to_owned(), trend_node.clone())],
        tx,
        SubscriptionOptions::default(),
        schemas,
    )
    .await
    .expect("start trend subscription");
    tokio::time::sleep(Duration::from_millis(200)).await;
    let prepared = prepare_struct_field_write(&client, trend_node.clone(), "Label", "sub")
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
            .expect("trend subscription timeout")
            .expect("trend subscription closed");
        if update.point_id == "trend"
            && let Some(value) = update.value.as_deref()
            && let Ok(json) = serde_json::from_str::<serde_json::Value>(value)
            && json["Label"] == serde_json::json!("sub")
        {
            assert_eq!(json["Curve"], serde_json::json!([5.25, 6.0]));
            assert_eq!(json["Codes"], serde_json::json!([9, -10]));
            break;
        }
    }

    subscription.shutdown().await;
    client.disconnect().await.expect("disconnect");
    server.shutdown().await.expect("server shutdown");
}
