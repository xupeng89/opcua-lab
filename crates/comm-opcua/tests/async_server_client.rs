//! async-opcua Server + Client 端到端冒烟测试。

use std::{collections::HashMap, time::Duration};

use comm_config::OpcuaConfig;
use comm_core::{PointStore, PointValue};
use comm_opcua::{
    client::{ClientHandle, NodeRef},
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

fn test_points() -> PointsConfig {
    toml::from_str(
        r#"
[[objects]]
id = "plant"
browse_name = "Plant"
display_name = "Plant"
description = "工厂对象描述"

[[points]]
id = "temp"
parent = "plant"
browse_name = "Temperature"
display_name = "Temperature"
description = "入口温度"
data_type = "double"
initial_value = 20.5
access = "read_write"

[[points]]
id = "counter"
parent = "plant"
browse_name = "Counter"
display_name = "Counter"
data_type = "int32"
initial_value = 7
access = "read_only"
"#,
    )
    .unwrap()
}

fn test_config(port: u16) -> OpcuaConfig {
    OpcuaConfig {
        endpoint: format!("opc.tcp://127.0.0.1:{port}/opcua-lab"),
        application_uri: "urn:opcua-lab:test-server".to_owned(),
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
async fn server_client_read_write_and_subscription() {
    let port = free_port();
    let config = test_config(port);
    let points = test_points();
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
    let ns = *server
        .shared()
        .namespaces
        .read()
        .unwrap()
        .get("urn:opcua-lab:test")
        .expect("primary namespace registered");
    let node = NodeRef::string(ns, "temp");
    let value = client.read_value(&node).await.expect("read temp");
    assert_eq!(value.status, Some(StatusCode::Good));
    assert_eq!(value.value, Some(Variant::Double(20.5)));

    let desc_node = NodeId::new(ns, "temp.__meta.Description");
    let desc = client
        .read_value(&desc_node)
        .await
        .expect("read description");
    assert_eq!(desc.value, Some(Variant::String("入口温度".into())));

    let plant_desc_node = NodeId::new(ns, "plant.__meta.Description");
    let plant_desc = client
        .read_value(&plant_desc_node)
        .await
        .expect("read object description property");
    assert_eq!(plant_desc.status, Some(StatusCode::Good));
    assert_eq!(
        plant_desc.value,
        Some(Variant::String("工厂对象描述".into()))
    );
    let plant_meta = comm_opcua::client::read_point_metadata(&client, NodeRef::string(ns, "plant"))
        .await
        .expect("read object metadata");
    assert_eq!(plant_meta.description.as_deref(), Some("工厂对象描述"));

    let status = client
        .write_value(&node, Variant::Double(42.25))
        .await
        .expect("write temp");
    assert_eq!(status, StatusCode::Good);
    assert_eq!(store.get("temp").unwrap().value, PointValue::Double(42.25));

    let ro = NodeRef::string(ns, "counter");
    let status = client
        .write_value(&ro, Variant::Int32(9))
        .await
        .expect("write counter");
    assert!(status.is_bad(), "只读点位写入应返回 Bad，实际 {status}");
    assert_eq!(store.get("counter").unwrap().value, PointValue::Int32(7));

    let (tx, mut rx) = mpsc::channel(16);
    let options = comm_opcua::client::SubscriptionOptions::default();
    let subscription = comm_opcua::client::SubscriptionSession::start(
        &client,
        &[("temp".to_owned(), node.clone())],
        tx,
        options,
    )
    .await
    .expect("start subscription");
    tokio::time::sleep(Duration::from_millis(200)).await;
    let _ = store.update_with_quality_at(
        "temp",
        PointValue::Double(55.5),
        comm_core::PointQuality::Good,
        Some(std::time::SystemTime::now()),
    );
    let update = tokio::time::timeout(Duration::from_secs(3), rx.recv())
        .await
        .expect("subscription timeout")
        .expect("subscription channel closed");
    assert_eq!(update.point_id, "temp");
    assert_eq!(update.value.as_deref(), Some("55.5"));
    subscription.shutdown().await;

    let diag = NodeId::new(ns, "server_external_writes");
    let writes = client.read_value(&diag).await.expect("read diagnostics");
    assert_eq!(writes.value, Some(Variant::Int64(1)));

    client.disconnect().await.expect("disconnect");
    server.shutdown().await.expect("server shutdown");
}
