//! 服务端 Method 节点与客户端调用端到端测试。

use std::{collections::HashMap, time::Duration};

use comm_config::OpcuaConfig;
use comm_core::{PointStore, PointValue, StructureFieldValue};
use comm_opcua::{
    METHOD_CALLS_NODE_ID, METHOD_REJECTS_NODE_ID,
    client::{
        ClientHandle, MethodCallError, MethodCallFailure, NodeRef, SubscriptionOptions,
        SubscriptionSession, call_method_with_default_timeout, prepare_struct_field_write,
        prepare_typed_write, read_method_arguments, read_point_metadata, read_struct_schema,
        read_typed_value_with_schema, write_prepared, write_typed_value,
    },
    security::SecuritySettings,
    server::{start_server_instance, sync_points_to_store},
};
use comm_points::PointsConfig;
use opcua::types::{DataTypeId, NodeId, StatusCode, Variant, custom::DynamicStructure};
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

[[points]]
id = "counter"
parent = "plant"
browse_name = "Counter"
display_name = "Counter"
data_type = "int64"
initial_value = 5
access = "read_write"

[[points]]
id = "valve"
parent = "plant"
browse_name = "Valve"
display_name = "Valve"
data_type = "double"
initial_value = 10.0
access = "read_write"

[points.write_limits]
min = 0.0
max = 100.0

[[points]]
id = "mode"
parent = "plant"
browse_name = "Mode"
display_name = "Mode"
data_type = "enum"
enum_type = "ProcessMode"
initial_value = "Idle"
access = "read_write"

[[struct_types]]
id = "ControllerConfig"
display_name = "控制器配置"
fields = [
  { name = "Enabled", data_type = "boolean" },
  { name = "Gain", data_type = "double" },
  { name = "Mode", data_type = "enum", enum_type = "ProcessMode" },
  { name = "Label", data_type = "string" },
  { name = "Count", data_type = "int64" },
]

[[points]]
id = "controller"
parent = "plant"
browse_name = "Controller"
display_name = "Controller"
data_type = "structure"
struct_type = "ControllerConfig"
initial_value = { Enabled = true, Gain = 1.5, Mode = "Idle", Label = "main", Count = 7 }
access = "read_write"

[[points]]
id = "batch"
parent = "plant"
browse_name = "Batch"
display_name = "Batch"
data_type = "int32_array"
initial_value = [1, 2]
access = "read_write"

[[methods]]
id = "ResetCounter"
display_name = "Reset Counter"
parent = "plant"
role = "operator"
target = "counter"
value = 0
output_args = [{ name = "Current", type = "int64" }]
idempotent = true

[[methods]]
id = "SetCounter"
display_name = "Set Counter"
parent = "plant"
role = "operator"
target = "counter"
input_args = [{ name = "Value", type = "uint32", description = "新的计数值" }]
output_args = [{ name = "Current", type = "uint32" }]
idempotent = true

[[methods]]
id = "SetValve"
display_name = "Set Valve"
parent = "plant"
role = "operator"
target = "valve"
input_args = [{ name = "Opening", type = "double" }]
output_args = [{ name = "Current", type = "double" }]

[[methods]]
id = "SetModeByLabel"
display_name = "Set Mode By Label"
parent = "plant"
role = "operator"
target = "mode"
input_args = [{ name = "Mode", type = "string" }]
output_args = [{ name = "Current", type = "int32" }]

[[methods]]
id = "ClearBatch"
display_name = "Clear Batch"
parent = "plant"
role = "operator"
target = "batch"
input_args = [{ name = "Values", type = "int32_array" }]
output_args = [{ name = "Current", type = "int32_array" }]

[[methods]]
id = "SetController"
display_name = "Set Controller"
parent = "plant"
role = "operator"
target = "controller"
input_args = [{ name = "Config", type = "structure", struct_type = "ControllerConfig" }]
output_args = [{ name = "Current", type = "structure", struct_type = "ControllerConfig" }]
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
        application_uri: "urn:opcua-lab:methods-test".to_owned(),
        namespace_uris: vec!["urn:opcua-lab:methods".to_owned()],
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

fn rejected(error: MethodCallError) -> (String, MethodCallFailure, Option<u32>) {
    match error {
        MethodCallError::Rejected {
            status_code,
            status_name,
            failure,
        } => (status_name, failure, Some(status_code)),
        other => panic!("预期方法调用被拒绝，实际: {other}"),
    }
}

#[tokio::test]
async fn server_methods_call_write_read_and_audit() {
    let port = free_port();
    let config = test_config(port);
    let points: PointsConfig = toml::from_str(POINTS).unwrap();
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
        .get("urn:opcua-lab:methods")
        .expect("primary namespace registered");
    let plant = NodeRef::string(ns, "plant");
    let counter_node = NodeRef::string(ns, "counter");
    let reset = NodeRef::string(ns, "ResetCounter");
    let set_counter = NodeRef::string(ns, "SetCounter");
    let set_valve = NodeRef::string(ns, "SetValve");
    let set_mode = NodeRef::string(ns, "SetModeByLabel");
    let clear_batch = NodeRef::string(ns, "ClearBatch");

    // 枚举点位：DataType 指向配置级枚举节点，客户端可读取 EnumValues 元数据。
    let mode = NodeRef::string(ns, "mode");
    let mode_metadata = read_point_metadata(&client, mode.clone())
        .await
        .expect("read mode metadata");
    assert_eq!(
        mode_metadata.enum_values,
        Some(vec![
            comm_opcua::client::EnumValue {
                value: 0,
                label: "Idle".to_owned()
            },
            comm_opcua::client::EnumValue {
                value: 10,
                label: "运行".to_owned()
            },
        ])
    );
    let mode_data_type = comm_opcua::client::read_data_type(&client, mode.clone())
        .await
        .expect("read mode data type");
    assert_eq!(
        mode_data_type.as_ua_node_id(),
        &NodeId::new(ns, "ProcessMode")
    );

    // 自定义结构 DataType：服务端暴露 StructureDefinition 与编码节点，客户端解析字段 schema。
    let controller_type = NodeRef::string(ns, "ControllerConfig");
    let schema = read_struct_schema(&client, &controller_type)
        .await
        .expect("read controller struct schema")
        .expect("controller type should expose struct schema");
    let field_names: Vec<&str> = schema.fields.iter().map(|f| f.name.as_str()).collect();
    assert_eq!(field_names, ["Enabled", "Gain", "Mode", "Label", "Count"]);
    assert_eq!(
        schema.fields[0].kind,
        comm_opcua::client::StructFieldKind::Boolean
    );
    assert_eq!(
        schema.fields[1].kind,
        comm_opcua::client::StructFieldKind::Double
    );
    assert_eq!(
        schema.fields[2].kind,
        comm_opcua::client::StructFieldKind::Enum
    );
    assert_eq!(
        schema.fields[2].enum_values,
        vec![
            comm_opcua::client::EnumValue {
                value: 0,
                label: "Idle".to_owned()
            },
            comm_opcua::client::EnumValue {
                value: 10,
                label: "运行".to_owned()
            },
        ]
    );
    assert_eq!(
        schema.fields[3].kind,
        comm_opcua::client::StructFieldKind::String
    );
    assert_eq!(
        schema.fields[4].kind,
        comm_opcua::client::StructFieldKind::Int64
    );
    assert_eq!(
        schema.encoding_id,
        Some(NodeRef::string(
            ns,
            "ControllerConfig__Encoding_DefaultBinary"
        ))
    );
    // 结构点位：整值按 ExtensionObject 编解码，读回来是字段名 JSON。
    let controller_node = NodeRef::string(ns, "controller");
    let controller_metadata = read_point_metadata(&client, controller_node.clone())
        .await
        .expect("read controller metadata");
    let controller_schema = controller_metadata
        .struct_schema
        .clone()
        .expect("controller point should expose struct schema");
    assert_eq!(controller_schema.type_id.as_ref(), Some(&controller_type));
    let initial_text =
        read_typed_value_with_schema(&client, controller_node.clone(), Some(&controller_schema))
            .await
            .expect("read controller value");
    let initial_json: serde_json::Value =
        serde_json::from_str(&initial_text).expect("controller value should be JSON");
    assert_eq!(initial_json["Enabled"], serde_json::json!(true));
    assert_eq!(initial_json["Gain"], serde_json::json!(1.5));
    assert_eq!(initial_json["Mode"], serde_json::json!(0));
    assert_eq!(initial_json["Label"], serde_json::json!("main"));
    assert_eq!(initial_json["Count"], serde_json::json!(7));

    // 整值 JSON 写入（枚举可写名称或数值）。
    write_typed_value(
        &client,
        controller_node.clone(),
        r#"{"Enabled":false,"Gain":2.5,"Mode":"运行","Label":"remote","Count":11}"#,
    )
    .await
    .expect("write controller whole value");
    let stored = store.get("controller").expect("controller stored").value;
    let PointValue::Structure(structure) = stored else {
        panic!("controller should stay structure in PointStore");
    };
    assert_eq!(
        structure.field("Mode"),
        Some(&StructureFieldValue::Int32(10))
    );
    assert_eq!(
        structure.field("Gain"),
        Some(&StructureFieldValue::Double(2.5))
    );

    // 字段级读-改-写：仅替换 Gain，其余字段保持不变。
    let prepared = prepare_struct_field_write(&client, controller_node.clone(), "Gain", "4.25")
        .await
        .expect("prepare struct field write");
    write_prepared(&client, &prepared)
        .await
        .expect("write struct field");
    let stored = store.get("controller").expect("controller stored").value;
    let PointValue::Structure(structure) = stored else {
        panic!("controller should stay structure in PointStore");
    };
    assert_eq!(
        structure.field("Gain"),
        Some(&StructureFieldValue::Double(4.25))
    );
    assert_eq!(
        structure.field("Label"),
        Some(&StructureFieldValue::String("remote".to_owned()))
    );
    let updated_text =
        read_typed_value_with_schema(&client, controller_node.clone(), Some(&controller_schema))
            .await
            .expect("read controller after field write");
    let updated_json: serde_json::Value =
        serde_json::from_str(&updated_text).expect("controller value should be JSON");
    assert_eq!(updated_json["Gain"], serde_json::json!(4.25));

    // 订阅结构点位：通知值也按 schema 展开为 JSON，且字段写入触发推送。
    let (struct_tx, mut struct_rx) = mpsc::channel(16);
    let mut struct_schemas = HashMap::new();
    struct_schemas.insert("controller".to_owned(), controller_schema.clone());
    let struct_subscription = SubscriptionSession::start_with_schemas(
        &client,
        &[("controller".to_owned(), controller_node.clone())],
        struct_tx,
        SubscriptionOptions::default(),
        struct_schemas,
    )
    .await
    .expect("start struct subscription");
    tokio::time::sleep(Duration::from_millis(200)).await;
    let prepared = prepare_struct_field_write(&client, controller_node.clone(), "Label", "sub")
        .await
        .expect("prepare label write");
    write_prepared(&client, &prepared)
        .await
        .expect("write label");
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    loop {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        let update = tokio::time::timeout(remaining, struct_rx.recv())
            .await
            .expect("struct subscription timeout")
            .expect("struct subscription closed");
        if update.point_id == "controller"
            && let Some(value) = update.value.as_deref()
            && let Ok(json) = serde_json::from_str::<serde_json::Value>(value)
            && json["Label"] == serde_json::json!("sub")
        {
            assert_eq!(json["Gain"], serde_json::json!(4.25));
            break;
        }
    }
    let _ = struct_subscription.shutdown().await;

    // 方法签名：InputArguments 属性节点存在且类型/维度正确。
    let signature = read_method_arguments(&client, &set_counter)
        .await
        .expect("read InputArguments");
    assert_eq!(signature.len(), 1);
    assert_eq!(signature[0].name, "Value");
    assert_eq!(signature[0].value_rank, -1);
    assert_eq!(
        signature[0].data_type.as_ua_node_id(),
        &NodeId::from(DataTypeId::UInt32)
    );
    let outputs = read_method_arguments(&client, &reset)
        .await
        .expect("read ResetCounter InputArguments");
    assert!(outputs.is_empty());
    let array_signature = read_method_arguments(&client, &clear_batch)
        .await
        .expect("read array InputArguments");
    assert_eq!(array_signature[0].value_rank, 1);
    assert_eq!(
        array_signature[0].data_type.as_ua_node_id(),
        &NodeId::from(DataTypeId::Int32)
    );

    // 订阅 counter，后续验证方法写入同样会推送数据变化。
    let (tx, mut rx) = mpsc::channel(16);
    let subscription = SubscriptionSession::start(
        &client,
        &[("counter".to_owned(), counter_node.clone())],
        tx,
        SubscriptionOptions::default(),
    )
    .await
    .expect("start subscription");
    tokio::time::sleep(Duration::from_millis(200)).await;

    // 无输入参数 + 固定值 + 输出参数。
    let out = call_method_with_default_timeout(&client, &plant, &reset, &[])
        .await
        .expect("call ResetCounter");
    assert_eq!(out.as_ref(), &[Variant::Int64(0)]);
    assert_eq!(store.get("counter").unwrap().value, PointValue::Int64(0));

    // 带输入参数 + 输出回读，并触发订阅通知。
    let out =
        call_method_with_default_timeout(&client, &plant, &set_counter, &[Variant::UInt32(42)])
            .await
            .expect("call SetCounter");
    assert_eq!(out.as_ref(), &[Variant::UInt32(42)]);
    assert_eq!(store.get("counter").unwrap().value, PointValue::Int64(42));
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    loop {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        let update = tokio::time::timeout(remaining, rx.recv())
            .await
            .expect("subscription timeout")
            .expect("subscription closed");
        if update.point_id == "counter" && update.value.as_deref() == Some("42") {
            break;
        }
    }
    let read_back = client
        .read_value(&counter_node)
        .await
        .expect("read counter");
    assert_eq!(read_back.value, Some(Variant::Int64(42)));

    // 类型不匹配、参数过多、缺少参数、越界均拒绝且不落库。
    let (status, failure, _) = rejected(
        call_method_with_default_timeout(&client, &plant, &set_counter, &[Variant::Int32(7)])
            .await
            .expect_err("type mismatch"),
    );
    assert!(status.starts_with("BadTypeMismatch"), "{status}");
    assert_eq!(failure, MethodCallFailure::TypeMismatch);
    let (status, _, _) = rejected(
        call_method_with_default_timeout(
            &client,
            &plant,
            &set_counter,
            &[Variant::UInt32(1), Variant::UInt32(2)],
        )
        .await
        .expect_err("too many args"),
    );
    assert!(status.starts_with("BadTooManyArguments"), "{status}");
    let (status, _, _) = rejected(
        call_method_with_default_timeout(&client, &plant, &set_counter, &[])
            .await
            .expect_err("missing args"),
    );
    assert!(
        status.starts_with("Bad"),
        "缺少参数应返回 Bad 状态，实际 {status}"
    );
    let (status, failure, _) = rejected(
        call_method_with_default_timeout(&client, &plant, &set_valve, &[Variant::Double(105.0)])
            .await
            .expect_err("out of limits"),
    );
    assert!(status.starts_with("BadOutOfRange"), "{status}");
    assert_eq!(failure, MethodCallFailure::OutOfRange);
    assert_eq!(store.get("counter").unwrap().value, PointValue::Int64(42));
    assert_eq!(store.get("valve").unwrap().value, PointValue::Double(10.0));

    // 合法 Double 写入。
    let out =
        call_method_with_default_timeout(&client, &plant, &set_valve, &[Variant::Double(55.5)])
            .await
            .expect("call SetValve");
    assert_eq!(out.as_ref(), &[Variant::Double(55.5)]);
    assert_eq!(store.get("valve").unwrap().value, PointValue::Double(55.5));

    // 枚举：按名称匹配（大小写不敏感），未知名称拒绝。
    let out = call_method_with_default_timeout(
        &client,
        &plant,
        &set_mode,
        &[Variant::String("running".into())],
    )
    .await
    .expect("call SetModeByLabel");
    assert_eq!(out.as_ref(), &[Variant::Int32(10)]);
    assert_eq!(store.get("mode").unwrap().value, PointValue::Int32(10));
    let (status, failure, _) = rejected(
        call_method_with_default_timeout(
            &client,
            &plant,
            &set_mode,
            &[Variant::String("bogus".into())],
        )
        .await
        .expect_err("unknown enum label"),
    );
    assert!(status.starts_with("BadInvalidArgument"), "{status}");
    assert_eq!(failure, MethodCallFailure::TypeMismatch);

    // Int32 数组输入 + 数组输出。
    let out = call_method_with_default_timeout(
        &client,
        &plant,
        &clear_batch,
        &[Variant::from(vec![7_i32, 8, 9])],
    )
    .await
    .expect("call ClearBatch");
    assert_eq!(out.len(), 1);
    assert_eq!(out[0], Variant::from(vec![7_i32, 8, 9]));
    assert_eq!(
        store.get("batch").unwrap().value,
        PointValue::Int32Array(vec![7, 8, 9])
    );

    // 诊断计数：成功 5 次；参数过多由上游 validate_method_calls 直接拒绝，不进入执行器计数。
    let calls = client
        .read_value(&NodeRef::string(ns, METHOD_CALLS_NODE_ID))
        .await
        .expect("read MethodCalls");
    assert_eq!(calls.status, Some(StatusCode::Good));
    assert_eq!(calls.value, Some(Variant::Int64(5)));
    let rejects = client
        .read_value(&NodeRef::string(ns, METHOD_REJECTS_NODE_ID))
        .await
        .expect("read MethodRejects");
    assert_eq!(rejects.value, Some(Variant::Int64(4)));

    subscription.shutdown().await;
    client.disconnect().await.expect("disconnect");
    server.shutdown().await.expect("server shutdown");
}

#[tokio::test]
async fn methods_support_structure_input_output_and_reject_invalid() {
    let port = free_port();
    let config = test_config(port);
    let points: PointsConfig = toml::from_str(POINTS).unwrap();
    comm_points::validate_points(&points).expect("结构方法配置应通过校验");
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
        .get("urn:opcua-lab:methods")
        .expect("primary namespace registered");
    let plant = NodeRef::string(ns, "plant");
    let controller_node = NodeRef::string(ns, "controller");
    let set_controller = NodeRef::string(ns, "SetController");

    // 方法签名的结构参数 DataType 指向配置内结构类型节点，ValueRank 为 -1。
    let signature = read_method_arguments(&client, &set_controller)
        .await
        .expect("read structure method signature");
    assert_eq!(signature.len(), 1);
    assert_eq!(signature[0].name, "Config");
    assert_eq!(signature[0].value_rank, -1);
    assert_eq!(
        signature[0].data_type.as_ua_node_id(),
        &NodeId::new(ns, "ControllerConfig")
    );

    // 用结构点位元数据生成带 DynamicStructure 的 ExtensionObject 参数。
    let prepared = prepare_typed_write(
        &client,
        controller_node.clone(),
        r#"{"Enabled":false,"Gain":9.5,"Mode":"运行","Label":"via-method","Count":99}"#,
    )
    .await
    .expect("prepare structure argument");
    let structure_argument = prepared
        .variant()
        .cloned()
        .expect("prepared structure variant");
    assert!(matches!(structure_argument, Variant::ExtensionObject(_)));

    let out = call_method_with_default_timeout(
        &client,
        &plant,
        &set_controller,
        std::slice::from_ref(&structure_argument),
    )
    .await
    .expect("call SetController");
    assert_eq!(out.len(), 1);
    let Variant::ExtensionObject(output_object) = &out[0] else {
        panic!("结构输出应为 ExtensionObject，实际 {:?}", out[0]);
    };
    let output = output_object
        .inner_as::<DynamicStructure>()
        .expect("输出结构应可解码为 DynamicStructure");
    assert_eq!(
        output.values(),
        [
            Variant::Boolean(false),
            Variant::Double(9.5),
            Variant::Int32(10),
            Variant::String("via-method".into()),
            Variant::Int64(99),
        ]
    );

    let stored = store.get("controller").expect("controller stored").value;
    let PointValue::Structure(structure) = stored else {
        panic!("controller 应保持结构值");
    };
    assert_eq!(
        structure.field("Enabled"),
        Some(&StructureFieldValue::Boolean(false))
    );
    assert_eq!(
        structure.field("Gain"),
        Some(&StructureFieldValue::Double(9.5))
    );
    assert_eq!(
        structure.field("Mode"),
        Some(&StructureFieldValue::Int32(10))
    );
    assert_eq!(
        structure.field("Label"),
        Some(&StructureFieldValue::String("via-method".to_owned()))
    );
    assert_eq!(
        structure.field("Count"),
        Some(&StructureFieldValue::Int64(99))
    );

    // 失败语义：非 ExtensionObject 类型不符、空 ExtensionObject 无法解码为结构、
    // 缺少参数与参数过多均拒绝且不改变已写入值。
    let (status, failure, _) = rejected(
        call_method_with_default_timeout(&client, &plant, &set_controller, &[Variant::Int32(1)])
            .await
            .expect_err("scalar for structure arg"),
    );
    assert!(status.starts_with("BadTypeMismatch"), "{status}");
    assert_eq!(failure, MethodCallFailure::TypeMismatch);
    let (status, _, _) = rejected(
        call_method_with_default_timeout(
            &client,
            &plant,
            &set_controller,
            &[Variant::ExtensionObject(
                opcua::types::ExtensionObject::null(),
            )],
        )
        .await
        .expect_err("null extension object"),
    );
    assert!(status.starts_with("BadTypeMismatch"), "{status}");
    let (status, _, _) = rejected(
        call_method_with_default_timeout(&client, &plant, &set_controller, &[])
            .await
            .expect_err("missing structure arg"),
    );
    assert!(status.starts_with("Bad"), "{status}");
    let (status, _, _) = rejected(
        call_method_with_default_timeout(
            &client,
            &plant,
            &set_controller,
            &[structure_argument.clone(), structure_argument],
        )
        .await
        .expect_err("too many arguments"),
    );
    assert!(status.starts_with("BadTooManyArguments"), "{status}");
    assert_eq!(
        store.get("controller").expect("controller stored").value,
        PointValue::Structure(structure)
    );

    client.disconnect().await.expect("disconnect");
    server.shutdown().await.expect("server shutdown");
}
