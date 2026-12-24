//! 写队列重放前校验：路径一致、权限可写、DataType/ValueRank 匹配才补发，否则丢弃且不误写。

use std::{collections::HashMap, time::Duration, time::SystemTime};

use comm_config::OpcuaConfig;
use comm_core::{PointStore, PointValue, StructureFieldValue};
use comm_opcua::{
    client::{
        ClientHandle, NamespaceScope, NodeRef, QueuedWrite, ReplayPolicy, ServerIdentity,
        WriteQueue, WriteQueueOutcome, WriteTarget, flush_one, prepare_typed_write,
        resolve_namespace,
    },
    security::SecuritySettings,
    server::{start_server_instance, sync_points_to_store},
};
use comm_points::PointsConfig;
use tokio_util::sync::CancellationToken;

fn free_port() -> u16 {
    std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

fn points() -> PointsConfig {
    toml::from_str(
        r#"
[[objects]]
id = "plant"
browse_name = "Plant"
display_name = "Plant"

[[points]]
id = "temp"
parent = "plant"
browse_name = "Temperature"
display_name = "Temperature"
data_type = "double"
initial_value = 20.5
access = "read_write"

[[points]]
id = "setpoint"
parent = "plant"
browse_name = "Setpoint"
display_name = "Setpoint"
data_type = "int32"
initial_value = 5
access = "read_write"

[[points]]
id = "samples"
parent = "plant"
browse_name = "Samples"
display_name = "Samples"
data_type = "double_array"
initial_value = [1.0, 2.0]
access = "read_write"

[[points]]
id = "counter"
parent = "plant"
browse_name = "Counter"
display_name = "Counter"
data_type = "int32"
initial_value = 7
access = "read_only"

[[enums]]
id = "ProcessMode"
display_name = "过程模式"
variants = [
  { name = "Idle", value = 0 },
  { name = "Running", value = 10, display_name = "运行" },
]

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
"#,
    )
    .unwrap()
}

fn config(port: u16) -> OpcuaConfig {
    OpcuaConfig {
        endpoint: format!("opc.tcp://127.0.0.1:{port}/opcua-lab"),
        application_uri: "urn:opcua-lab:write-queue-test".to_owned(),
        namespace_uris: vec!["urn:opcua-lab:test".to_owned()],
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

fn target(node: &NodeRef, uri: &str, path: &str) -> WriteTarget {
    WriteTarget::from_node_id(node.clone(), uri, Some(path.to_owned())).unwrap()
}

#[tokio::test]
async fn flush_one_validates_path_access_type_and_rank_before_replay() {
    let port = free_port();
    let config = config(port);
    let points = points();
    let store = PointStore::new(256);
    sync_points_to_store(&store, &points).unwrap();
    let cancel = CancellationToken::new();
    let server = start_server_instance(&config, &points, store.clone(), cancel.child_token())
        .await
        .expect("start server");
    tokio::time::sleep(Duration::from_millis(300)).await;

    let security = SecuritySettings::from_config(&config).unwrap();
    let client = ClientHandle::connect(&config, &security)
        .await
        .expect("connect client");
    let ns = resolve_namespace(&client, "urn:opcua-lab:test")
        .await
        .expect("resolve namespace");
    let scope =
        NamespaceScope::new(&["urn:opcua-lab:test".to_owned()], &[ns], &HashMap::new()).unwrap();
    let temp = NodeRef::string(ns, "temp");
    let setpoint = NodeRef::string(ns, "setpoint");
    let counter = NodeRef::string(ns, "counter");
    let samples = NodeRef::string(ns, "samples");
    let identity = ServerIdentity::new(
        config.endpoint.clone(),
        Some(config.application_uri.clone()),
    );

    // 1. 正常补发：路径一致、可写、Double 标量与节点类型匹配。
    let prepared = prepare_typed_write(&client, temp.clone(), "33.5")
        .await
        .unwrap();
    let mut queue = WriteQueue::new(8);
    assert!(
        queue.push(
            QueuedWrite::new(
                "Temperature = 33.5",
                prepared,
                target(&temp, "urn:opcua-lab:test", "Plant.Temperature"),
                identity.clone(),
                "连接中断",
                SystemTime::now(),
            )
            .with_replay_policy(ReplayPolicy::Idempotent)
        )
    );
    let outcome = flush_one(
        &client,
        &mut queue,
        &identity,
        &scope,
        Duration::from_secs(2),
    )
    .await
    .expect("outcome");
    assert!(
        matches!(outcome, WriteQueueOutcome::Wrote { .. }),
        "{outcome:?}"
    );
    assert!(queue.is_empty());
    assert_eq!(store.get("temp").unwrap().value, PointValue::Double(33.5));

    // 2. 权限不足：Counter 为只读节点，使用可写的 Int32 预检值但指向 Counter，丢弃且不写入。
    let prepared = prepare_typed_write(&client, setpoint.clone(), "9")
        .await
        .unwrap();
    assert!(
        queue.push(
            QueuedWrite::new(
                "Counter = 9",
                prepared,
                target(&counter, "urn:opcua-lab:test", "Plant.Counter"),
                identity.clone(),
                "连接中断",
                SystemTime::now(),
            )
            .with_replay_policy(ReplayPolicy::Idempotent)
        )
    );
    let outcome = flush_one(
        &client,
        &mut queue,
        &identity,
        &scope,
        Duration::from_secs(2),
    )
    .await
    .expect("outcome");
    match outcome {
        WriteQueueOutcome::Dropped { state, reason, .. } => {
            assert_eq!(state, comm_opcua::client::WriteQueueState::TargetChanged);
            assert!(reason.contains("写权限"), "{reason}");
        }
        other => panic!("预期 Dropped，实际 {other:?}"),
    }
    assert!(queue.is_empty());
    assert_eq!(store.get("counter").unwrap().value, PointValue::Int32(7));

    // 3. 数据类型变化：Double 写入值指向 Int32 的 Setpoint，丢弃且不写入。
    let prepared = prepare_typed_write(&client, temp.clone(), "12.0")
        .await
        .unwrap();
    assert!(
        queue.push(
            QueuedWrite::new(
                "Setpoint = 12.0",
                prepared,
                target(&setpoint, "urn:opcua-lab:test", "Plant.Setpoint"),
                identity.clone(),
                "连接中断",
                SystemTime::now(),
            )
            .with_replay_policy(ReplayPolicy::Idempotent)
        )
    );
    let outcome = flush_one(
        &client,
        &mut queue,
        &identity,
        &scope,
        Duration::from_secs(2),
    )
    .await
    .expect("outcome");
    match outcome {
        WriteQueueOutcome::Dropped { state, reason, .. } => {
            assert_eq!(state, comm_opcua::client::WriteQueueState::TargetChanged);
            assert!(reason.contains("数据类型已变化"), "{reason}");
        }
        other => panic!("预期 Dropped，实际 {other:?}"),
    }
    assert!(queue.is_empty());
    assert_eq!(store.get("setpoint").unwrap().value, PointValue::Int32(5));

    // 4. ValueRank 不匹配：标量 Double 指向一维数组节点，丢弃且不写入。
    let prepared = prepare_typed_write(&client, temp.clone(), "8.0")
        .await
        .unwrap();
    assert!(
        queue.push(
            QueuedWrite::new(
                "Samples = 8.0",
                prepared,
                target(&samples, "urn:opcua-lab:test", "Plant.Samples"),
                identity.clone(),
                "连接中断",
                SystemTime::now(),
            )
            .with_replay_policy(ReplayPolicy::Idempotent)
        )
    );
    let outcome = flush_one(
        &client,
        &mut queue,
        &identity,
        &scope,
        Duration::from_secs(2),
    )
    .await
    .expect("outcome");
    match outcome {
        WriteQueueOutcome::Dropped { state, reason, .. } => {
            assert_eq!(state, comm_opcua::client::WriteQueueState::TargetChanged);
            assert!(reason.contains("ValueRank 已变化"), "{reason}");
        }
        other => panic!("预期 Dropped，实际 {other:?}"),
    }
    assert!(queue.is_empty());
    assert_eq!(
        store.get("samples").unwrap().value,
        PointValue::DoubleArray(vec![1.0, 2.0])
    );

    // 4. 点位路径与稳定 NodeId 不一致：目标 temp 但路径指向 Setpoint，丢弃且不写入。
    let prepared = prepare_typed_write(&client, temp.clone(), "44.0")
        .await
        .unwrap();
    assert!(
        queue.push(
            QueuedWrite::new(
                "Temperature = 44.0",
                prepared,
                target(&temp, "urn:opcua-lab:test", "Plant.Setpoint"),
                identity.clone(),
                "连接中断",
                SystemTime::now(),
            )
            .with_replay_policy(ReplayPolicy::Idempotent)
        )
    );
    let outcome = flush_one(
        &client,
        &mut queue,
        &identity,
        &scope,
        Duration::from_secs(2),
    )
    .await
    .expect("outcome");
    match outcome {
        WriteQueueOutcome::Dropped { state, reason, .. } => {
            assert_eq!(state, comm_opcua::client::WriteQueueState::TargetChanged);
            assert!(reason.contains("不一致"), "{reason}");
        }
        other => panic!("预期 Dropped，实际 {other:?}"),
    }
    assert!(queue.is_empty());
    assert_eq!(store.get("temp").unwrap().value, PointValue::Double(33.5));

    server.shutdown().await.expect("shutdown server");
}

#[tokio::test]
async fn flush_one_replays_persisted_structure_write_and_checks_type() {
    let port = free_port();
    let config = config(port);
    let points = points();
    let store = PointStore::new(256);
    sync_points_to_store(&store, &points).unwrap();
    let cancel = CancellationToken::new();
    let server = start_server_instance(&config, &points, store.clone(), cancel.child_token())
        .await
        .expect("start server");
    tokio::time::sleep(Duration::from_millis(300)).await;

    let security = SecuritySettings::from_config(&config).unwrap();
    let client = ClientHandle::connect(&config, &security)
        .await
        .expect("connect client");
    let ns = resolve_namespace(&client, "urn:opcua-lab:test")
        .await
        .expect("resolve namespace");
    let scope =
        NamespaceScope::new(&["urn:opcua-lab:test".to_owned()], &[ns], &HashMap::new()).unwrap();
    let controller = NodeRef::string(ns, "controller");
    let identity = ServerIdentity::new(
        config.endpoint.clone(),
        Some(config.application_uri.clone()),
    );

    let prepared = prepare_typed_write(
        &client,
        controller.clone(),
        r#"{"Enabled":false,"Gain":4.5,"Mode":"运行","Label":"queued","Count":9}"#,
    )
    .await
    .expect("prepare structure write");
    let queued = QueuedWrite::new(
        "controller = {...}",
        prepared,
        target(&controller, "urn:opcua-lab:test", "Plant.Controller"),
        identity.clone(),
        "连接中断",
        SystemTime::now(),
    )
    .with_replay_policy(ReplayPolicy::Idempotent);
    let json = queued
        .to_json()
        .expect("structure queue item should serialize");
    let parsed: serde_json::Value = serde_json::from_str(&json).unwrap();
    assert_eq!(parsed["value"]["type"], "structure");
    let restored = QueuedWrite::from_json(&json).expect("restore structure queue item");

    let mut queue = WriteQueue::new(8);
    assert!(queue.push(restored));
    let outcome = flush_one(
        &client,
        &mut queue,
        &identity,
        &scope,
        Duration::from_secs(2),
    )
    .await
    .expect("outcome");
    assert!(
        matches!(outcome, WriteQueueOutcome::Wrote { .. }),
        "expected structure replay success, got {outcome:?}"
    );
    assert!(queue.is_empty());
    let PointValue::Structure(value) = store.get("controller").unwrap().value else {
        panic!("controller should stay structure in PointStore");
    };
    assert_eq!(value.field("Gain"), Some(&StructureFieldValue::Double(4.5)));
    assert_eq!(value.field("Mode"), Some(&StructureFieldValue::Int32(10)));
    assert_eq!(
        value.field("Label"),
        Some(&StructureFieldValue::String("queued".to_owned()))
    );

    // 结构类型改变后的旧队列条目应被校验拦截，不写入。
    let mut wrong = parsed;
    wrong["value"]["schema"]["type_id"] = serde_json::Value::String("ns=2;s=OtherStruct".into());
    let wrong = QueuedWrite::from_json(&wrong.to_string()).expect("restore changed schema item");
    assert!(queue.push(wrong));
    let outcome = flush_one(
        &client,
        &mut queue,
        &identity,
        &scope,
        Duration::from_secs(2),
    )
    .await
    .expect("outcome");
    match outcome {
        WriteQueueOutcome::Dropped { state, reason, .. } => {
            assert_eq!(state, comm_opcua::client::WriteQueueState::TargetChanged);
            assert!(reason.contains("数据类型已变化"), "{reason}");
        }
        other => panic!("预期 Dropped，实际 {other:?}"),
    }
    assert!(queue.is_empty());
    let PointValue::Structure(value) = store.get("controller").unwrap().value else {
        panic!("controller should stay structure in PointStore");
    };
    assert_eq!(value.field("Gain"), Some(&StructureFieldValue::Double(4.5)));

    client.disconnect().await.expect("disconnect");
    server.shutdown().await.expect("shutdown server");
}
