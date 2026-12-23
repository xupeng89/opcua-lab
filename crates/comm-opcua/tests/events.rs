//! 服务端事件规则 + 客户端事件订阅端到端测试。

use std::{collections::HashMap, time::Duration};

use comm_config::OpcuaConfig;
use comm_core::{PointStore, PointValue};
use comm_opcua::{
    client::{ClientHandle, EventOptions, EventSession, NodeRef, discover_event_sources},
    security::SecuritySettings,
    server::{start_server_instance, sync_points_to_store},
};
use comm_points::PointsConfig;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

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
        application_uri: "urn:opcua-lab:events-test".to_owned(),
        namespace_uris: vec!["urn:opcua-lab:events".to_owned()],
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

const BASE_POINTS: &str = r#"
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
initial_value = 20.0
access = "read_only"

[[events]]
id = "TemperatureHigh"
display_name = "Temperature High"
source = "plant"
point = "temp"
condition = "above"
threshold = 38.0
severity = 600
"#;

async fn set_temp(store: &PointStore, value: f64) {
    store
        .update_with_quality_at(
            "temp",
            PointValue::Double(value),
            comm_core::PointQuality::Good,
            Some(std::time::SystemTime::now()),
        )
        .expect("update temp");
}

#[tokio::test]
async fn server_threshold_event_reaches_client_subscription() {
    let port = free_port();
    let config = test_config(port);
    let points: PointsConfig = toml::from_str(BASE_POINTS).unwrap();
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
        .get("urn:opcua-lab:events")
        .expect("primary namespace registered");
    let plant = NodeRef::string(ns, "plant");

    let sources = discover_event_sources(&client, std::slice::from_ref(&plant)).await;
    assert_eq!(sources, vec![plant.clone()]);

    let (tx, mut rx) = mpsc::unbounded_channel();
    let options = EventOptions {
        publishing_interval: Duration::from_millis(100),
        ..EventOptions::default()
    };
    let session = EventSession::start(&client, &plant, tx, options)
        .await
        .expect("start event session");

    set_temp(&store, 42.5).await;
    let event = tokio::time::timeout(Duration::from_secs(3), rx.recv())
        .await
        .expect("event timeout")
        .expect("event channel closed");
    assert_eq!(event.severity, 600);
    assert_eq!(event.source_name, "Plant");
    assert!(event.message.contains("temp=42.500"), "{}", event.message);
    assert!(!event.event_id_bytes.is_empty());
    assert!(event.event_type.contains("2041"), "{}", event.event_type);
    assert!(event.time.is_some());
    assert!(event.receive_time.is_some());

    // 阈值持续越限只报一次；回落后再次越限才重新报。
    set_temp(&store, 45.0).await;
    assert!(
        tokio::time::timeout(Duration::from_millis(700), rx.recv())
            .await
            .is_err(),
        "持续越限不应重复触发"
    );
    set_temp(&store, 30.0).await;
    tokio::time::sleep(Duration::from_millis(400)).await;
    set_temp(&store, 50.0).await;
    let second = tokio::time::timeout(Duration::from_secs(3), rx.recv())
        .await
        .expect("second event timeout")
        .expect("event channel closed");
    assert!(second.message.contains("50.000"), "{}", second.message);

    // 服务端 WhereClause：severity 下限高于事件 severity 时不下发。
    let (filtered_tx, mut filtered_rx) = mpsc::unbounded_channel();
    let filtered_options = EventOptions {
        publishing_interval: Duration::from_millis(100),
        min_severity: 700,
        ..EventOptions::default()
    };
    let filtered_session = EventSession::start(&client, &plant, filtered_tx, filtered_options)
        .await
        .expect("start filtered event session");
    set_temp(&store, 30.0).await;
    tokio::time::sleep(Duration::from_millis(400)).await;
    set_temp(&store, 60.0).await;
    assert!(
        tokio::time::timeout(Duration::from_millis(900), filtered_rx.recv())
            .await
            .is_err(),
        "低于 min_severity 的事件不应到达客户端"
    );

    let triggers = server
        .shared()
        .counters
        .event_triggers
        .load(std::sync::atomic::Ordering::Relaxed);
    assert!(
        triggers >= 3,
        "EventTriggers 计数应至少为 3，实际 {triggers}"
    );

    filtered_session
        .shutdown()
        .await
        .expect("shutdown filtered");
    session.shutdown().await.expect("shutdown event");
    client.disconnect().await.expect("disconnect");
    server.shutdown().await.expect("server shutdown");
}

#[tokio::test]
async fn custom_event_type_fields_are_delivered() {
    let points: PointsConfig = toml::from_str(&format!(
        r#"{BASE_POINTS}

[[event_types]]
id = "ProcessAlarm"
display_name = "Process Alarm"

[[event_types.fields]]
name = "CurrentValue"
data_type = "double"

[[event_types.fields]]
name = "Threshold"
data_type = "double"

[[events]]
id = "CustomHigh"
display_name = "Custom High"
source = "plant"
point = "temp"
condition = "above"
threshold = 30.0
severity = 700
event_type = "ProcessAlarm"
fields = {{ CurrentValue = "{{value}}", Threshold = "{{threshold}}" }}
"#
    ))
    .unwrap();
    let port = free_port();
    let config = test_config(port);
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
        .get("urn:opcua-lab:events")
        .expect("primary namespace registered");
    let plant = NodeRef::string(ns, "plant");

    let (tx, mut rx) = mpsc::unbounded_channel();
    let options = EventOptions {
        publishing_interval: Duration::from_millis(100),
        min_severity: 700,
        extra_fields: vec!["CurrentValue".to_owned(), "Threshold".to_owned()],
        ..EventOptions::default()
    };
    let session = EventSession::start(&client, &plant, tx, options)
        .await
        .expect("start custom event session");
    set_temp(&store, 35.0).await;
    let event = tokio::time::timeout(Duration::from_secs(3), rx.recv())
        .await
        .expect("custom event timeout")
        .expect("event channel closed");
    assert_eq!(event.severity, 700);
    assert!(
        event.event_type.contains("ProcessAlarm"),
        "event_type 应为自定义类型: {}",
        event.event_type
    );
    assert_eq!(
        event.extra_fields,
        vec![
            ("CurrentValue".to_owned(), "35".to_owned()),
            ("Threshold".to_owned(), "30".to_owned()),
        ]
    );

    session.shutdown().await.expect("shutdown event");
    client.disconnect().await.expect("disconnect");
    server.shutdown().await.expect("server shutdown");
}
