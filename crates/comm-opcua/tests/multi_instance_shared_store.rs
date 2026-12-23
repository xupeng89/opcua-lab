//! 多实例共享 PointStore：一个实例写入，另一个实例即时可见并推送订阅。

use std::{collections::HashMap, time::Duration};

use comm_config::OpcuaConfig;
use comm_core::{PointQuality, PointStore, PointValue};
use comm_opcua::{
    client::{ClientHandle, NodeRef, SubscriptionOptions, SubscriptionSession},
    security::SecuritySettings,
    server::{start_server_instance, sync_points_to_store},
};
use comm_points::PointsConfig;
use opcua::types::{NodeId, StatusCode, Variant};
use tokio::sync::mpsc;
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
"#,
    )
    .unwrap()
}

fn config(port: u16) -> OpcuaConfig {
    OpcuaConfig {
        endpoint: format!("opc.tcp://127.0.0.1:{port}/opcua-lab"),
        application_uri: format!("urn:opcua-lab:multi-{port}"),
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

#[tokio::test]
async fn two_servers_share_point_store_and_notify_cross_instance() {
    let points = points();
    let store = PointStore::new(256);
    sync_points_to_store(&store, &points).unwrap();
    let cancel = CancellationToken::new();

    let config_a = config(free_port());
    let config_b = config(free_port());
    let server_a = start_server_instance(&config_a, &points, store.clone(), cancel.child_token())
        .await
        .expect("start server A");
    let server_b = start_server_instance(&config_b, &points, store.clone(), cancel.child_token())
        .await
        .expect("start server B");
    tokio::time::sleep(Duration::from_millis(300)).await;

    let client_a = ClientHandle::connect(
        &config_a,
        &SecuritySettings::from_config(&config_a).unwrap(),
    )
    .await
    .expect("connect A");
    let client_b = ClientHandle::connect(
        &config_b,
        &SecuritySettings::from_config(&config_b).unwrap(),
    )
    .await
    .expect("connect B");

    let ns_a = *server_a
        .shared()
        .namespaces
        .read()
        .unwrap()
        .get("urn:opcua-lab:test")
        .unwrap();
    let ns_b = *server_b
        .shared()
        .namespaces
        .read()
        .unwrap()
        .get("urn:opcua-lab:test")
        .unwrap();
    assert_eq!(ns_a, ns_b, "共享主命名空间索引应一致");
    let node_a = NodeRef::string(ns_a, "temp");
    let node_b = NodeRef::string(ns_b, "temp");

    let (tx, mut rx) = mpsc::channel(16);
    let subscription = SubscriptionSession::start(
        &client_b,
        &[("temp".to_owned(), node_b.clone())],
        tx,
        SubscriptionOptions::default(),
    )
    .await
    .expect("subscription on B");
    tokio::time::sleep(Duration::from_millis(200)).await;

    let status = client_a
        .write_value(&node_a, Variant::Double(77.5))
        .await
        .expect("write through A");
    assert_eq!(status, StatusCode::Good);
    assert_eq!(store.get("temp").unwrap().value, PointValue::Double(77.5));

    let read_b = client_b.read_value(&node_b).await.expect("read through B");
    assert_eq!(read_b.value, Some(Variant::Double(77.5)));

    let update = tokio::time::timeout(Duration::from_secs(3), rx.recv())
        .await
        .expect("B subscription timeout")
        .expect("channel closed");
    assert_eq!(update.point_id, "temp");
    assert_eq!(update.value.as_deref(), Some("77.5"));
    assert_eq!(update.quality, PointQuality::Good);

    // 外部写入直写共享 store 后，A/B 都能读到新值。
    let _ = store.update_with_quality_at(
        "temp",
        PointValue::Double(91.25),
        PointQuality::Good,
        Some(std::time::SystemTime::now()),
    );
    let update = tokio::time::timeout(Duration::from_secs(3), rx.recv())
        .await
        .expect("B subscription timeout after external update")
        .expect("channel closed");
    assert_eq!(update.value.as_deref(), Some("91.25"));

    let diag_a = NodeId::new(ns_a, "server_external_writes");
    let writes = client_a
        .read_value(&diag_a)
        .await
        .expect("read A diagnostics");
    assert_eq!(writes.value, Some(Variant::Int64(1)));
    let diag_b = NodeId::new(ns_b, "server_external_writes");
    let writes_b = client_b
        .read_value(&diag_b)
        .await
        .expect("read B diagnostics");
    assert_eq!(writes_b.value, Some(Variant::Int64(0)));

    subscription.shutdown().await;
    client_a.disconnect().await.expect("disconnect A");
    client_b.disconnect().await.expect("disconnect B");
    server_a.shutdown().await.expect("shutdown A");
    server_b.shutdown().await.expect("shutdown B");
}
