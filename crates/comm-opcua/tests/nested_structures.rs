//! 嵌套结构字段端到端测试：schema 递归解析、整值/字段写入与订阅展开。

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

[[enums]]
id = "ProcessMode"
display_name = "过程模式"
variants = [
  { name = "Idle", value = 0 },
  { name = "Running", value = 10, display_name = "运行" },
]

[[struct_types]]
id = "InnerConfig"
display_name = "内层配置"
fields = [
  { name = "Threshold", data_type = "double" },
  { name = "Mode", data_type = "enum", enum_type = "ProcessMode" },
]

[[struct_types]]
id = "OuterConfig"
display_name = "外层配置"
fields = [
  { name = "Enabled", data_type = "boolean" },
  { name = "Inner", data_type = "structure", struct_type = "InnerConfig" },
  { name = "Label", data_type = "string" },
]

[[points]]
id = "nested"
parent = "plant"
browse_name = "Nested"
display_name = "Nested"
data_type = "structure"
struct_type = "OuterConfig"
initial_value = { Enabled = true, Inner = { Threshold = 0.5, Mode = "Idle" }, Label = "init" }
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
        application_uri: "urn:opcua-lab:nested-structures-test".to_owned(),
        namespace_uris: vec!["urn:opcua-lab:nested".to_owned()],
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

#[tokio::test]
async fn nested_structure_schema_read_write_field_and_subscription() {
    let port = free_port();
    let config = test_config(port);
    let points: PointsConfig = toml::from_str(POINTS).unwrap();
    validate_points(&points).expect("嵌套结构配置应通过校验");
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
        .get("urn:opcua-lab:nested")
        .expect("primary namespace registered");
    let nested_node = NodeRef::string(ns, "nested");

    // 元数据：外层字段 Inner 解析为嵌套 schema，嵌套枚举标签与枚举点位一致。
    let metadata = read_point_metadata(&client, nested_node.clone())
        .await
        .expect("read nested metadata");
    let schema = metadata.struct_schema.expect("nested point schema");
    assert_eq!(
        schema.type_id.as_ref(),
        Some(&NodeRef::string(ns, "OuterConfig"))
    );
    let kinds: Vec<StructFieldKind> = schema.fields.iter().map(|field| field.kind).collect();
    assert_eq!(
        kinds,
        [
            StructFieldKind::Boolean,
            StructFieldKind::Structure,
            StructFieldKind::String,
        ]
    );
    let inner_meta = &schema.fields[1];
    assert_eq!(
        inner_meta.type_id.as_ref(),
        Some(&NodeRef::string(ns, "InnerConfig"))
    );
    let inner_schema = inner_meta
        .structure
        .as_deref()
        .expect("Inner should carry nested schema");
    assert_eq!(
        inner_schema.type_id.as_ref(),
        Some(&NodeRef::string(ns, "InnerConfig"))
    );
    assert_eq!(inner_schema.fields[0].kind, StructFieldKind::Double);
    assert_eq!(inner_schema.fields[1].kind, StructFieldKind::Enum);
    assert_eq!(inner_schema.fields[1].enum_values.len(), 2);
    assert_eq!(inner_schema.fields[1].enum_label(10), Some("运行"));

    // 初始值读取：嵌套字段展开为 JSON 对象。
    let initial_text = read_typed_value_with_schema(&client, nested_node.clone(), Some(&schema))
        .await
        .expect("read nested initial value");
    let initial_json: serde_json::Value =
        serde_json::from_str(&initial_text).expect("nested value should be JSON");
    assert_eq!(initial_json["Enabled"], serde_json::json!(true));
    assert_eq!(initial_json["Inner"]["Threshold"], serde_json::json!(0.5));
    assert_eq!(initial_json["Inner"]["Mode"], serde_json::json!(0));
    assert_eq!(initial_json["Label"], serde_json::json!("init"));

    // 整值 JSON 写入：嵌套枚举支持名称，PointStore 保持嵌套结构值。
    write_typed_value(
        &client,
        nested_node.clone(),
        r#"{"Enabled":false,"Inner":{"Threshold":1.5,"Mode":"运行"},"Label":"remote"}"#,
    )
    .await
    .expect("write nested whole value");
    let stored = store.get("nested").expect("nested stored").value;
    let PointValue::Structure(outer) = stored else {
        panic!("nested point should stay structure in PointStore");
    };
    assert_eq!(
        outer.field("Enabled"),
        Some(&StructureFieldValue::Boolean(false))
    );
    let Some(StructureFieldValue::Structure(inner)) = outer.field("Inner") else {
        panic!("Inner should be nested structure");
    };
    assert_eq!(
        inner.field("Threshold"),
        Some(&StructureFieldValue::Double(1.5))
    );
    assert_eq!(inner.field("Mode"), Some(&StructureFieldValue::Int32(10)));

    // 字段级写入嵌套字段：输入为嵌套结构 JSON 对象。
    let prepared = prepare_struct_field_write(
        &client,
        nested_node.clone(),
        "Inner",
        r#"{"Threshold":2.25,"Mode":"Idle"}"#,
    )
    .await
    .expect("prepare nested field write");
    write_prepared(&client, &prepared)
        .await
        .expect("write nested field");
    let stored = store.get("nested").expect("nested stored").value;
    let PointValue::Structure(outer) = stored else {
        panic!("nested point should stay structure in PointStore");
    };
    let Some(StructureFieldValue::Structure(inner)) = outer.field("Inner") else {
        panic!("Inner should be nested structure");
    };
    assert_eq!(
        inner.field("Threshold"),
        Some(&StructureFieldValue::Double(2.25))
    );
    assert_eq!(inner.field("Mode"), Some(&StructureFieldValue::Int32(0)));
    assert_eq!(
        outer.field("Label"),
        Some(&StructureFieldValue::String("remote".to_owned()))
    );

    // 订阅：通知值按 schema 递归展开为 JSON。
    let (tx, mut rx) = mpsc::channel(16);
    let mut schemas = HashMap::new();
    schemas.insert("nested".to_owned(), schema.clone());
    let subscription = SubscriptionSession::start_with_schemas(
        &client,
        &[("nested".to_owned(), nested_node.clone())],
        tx,
        SubscriptionOptions::default(),
        schemas,
    )
    .await
    .expect("start nested subscription");
    tokio::time::sleep(Duration::from_millis(200)).await;
    let prepared = prepare_struct_field_write(&client, nested_node.clone(), "Label", "sub")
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
            .expect("nested subscription timeout")
            .expect("nested subscription closed");
        if update.point_id == "nested"
            && let Some(value) = update.value.as_deref()
            && let Ok(json) = serde_json::from_str::<serde_json::Value>(value)
            && json["Label"] == serde_json::json!("sub")
        {
            assert_eq!(json["Inner"]["Threshold"], serde_json::json!(2.25));
            assert_eq!(json["Inner"]["Mode"], serde_json::json!(0));
            break;
        }
    }

    subscription.shutdown().await;
    client.disconnect().await.expect("disconnect");
    server.shutdown().await.expect("server shutdown");
}
