//! 多客户端并发会话、并发读写与共享订阅推送端到端测试。

use std::{collections::HashMap, time::Duration, time::SystemTime};

use comm_config::OpcuaConfig;
use comm_core::{PointQuality, PointStore, PointValue};
use comm_opcua::{
    client::{ClientHandle, NodeRef, SubscriptionOptions, SubscriptionSession, resolve_namespace},
    security::SecuritySettings,
    server::{start_server_instance, sync_points_to_store},
};
use comm_points::PointsConfig;
use opcua::types::{StatusCode, Variant};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

const CLIENTS: usize = 4;

fn free_port() -> u16 {
    std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

fn test_points() -> PointsConfig {
    let mut text = String::from(
        "[[objects]]\nid = \"plant\"\nbrowse_name = \"Plant\"\ndisplay_name = \"Plant\"\n\n[[points]]\nid = \"temp\"\nparent = \"plant\"\nbrowse_name = \"Temperature\"\ndisplay_name = \"Temperature\"\ndata_type = \"double\"\ninitial_value = 20.5\naccess = \"read_write\"\n",
    );
    for index in 0..CLIENTS {
        text.push_str(&format!(
            "\n[[points]]\nid = \"c{index}\"\nparent = \"plant\"\nbrowse_name = \"C{index}\"\ndisplay_name = \"C{index}\"\ndata_type = \"double\"\ninitial_value = 0.0\naccess = \"read_write\"\n"
        ));
    }
    toml::from_str(&text).unwrap()
}

fn test_config(port: u16) -> OpcuaConfig {
    OpcuaConfig {
        endpoint: format!("opc.tcp://127.0.0.1:{port}/opcua-lab"),
        application_uri: "urn:opcua-lab:multi-client-server".to_owned(),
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
async fn concurrent_clients_read_write_and_receive_shared_updates() {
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

    let (ready_tx, mut ready_rx) = mpsc::channel(CLIENTS);
    let mut tasks = Vec::with_capacity(CLIENTS);
    for index in 0..CLIENTS {
        let mut client_config = config.clone();
        client_config.application_uri = format!("urn:opcua-lab:multi-client-{index}");
        let ready_tx = ready_tx.clone();
        tasks.push(tokio::spawn(async move {
            let security = SecuritySettings::from_config(&client_config).unwrap();
            let client = ClientHandle::connect(&client_config, &security)
                .await
                .expect("connect client");
            let ns = resolve_namespace(&client, "urn:opcua-lab:test")
                .await
                .expect("resolve namespace");
            let own = NodeRef::string(ns, &format!("c{index}"));
            let initial = client.read_value(&own).await.expect("read own point");
            assert_eq!(initial.status, Some(StatusCode::Good));
            assert_eq!(initial.value, Some(Variant::Double(0.0)));

            let target = 10.0 + index as f64;
            let status = client
                .write_value(&own, Variant::Double(target))
                .await
                .expect("write own point");
            assert_eq!(status, StatusCode::Good);
            let readback = client.read_value(&own).await.expect("read back own point");
            assert_eq!(readback.value, Some(Variant::Double(target)));

            let (tx, mut rx) = mpsc::channel(16);
            let subscription = SubscriptionSession::start(
                &client,
                &[("temp".to_owned(), NodeRef::string(ns, "temp"))],
                tx,
                SubscriptionOptions::default(),
            )
            .await
            .expect("start subscription");
            ready_tx.send(index).await.expect("signal ready");

            let update = tokio::time::timeout(Duration::from_secs(5), async {
                loop {
                    let update = rx.recv().await.expect("subscription channel closed");
                    if update.point_id == "temp" && update.value.as_deref() == Some("88.5") {
                        break update;
                    }
                }
            })
            .await
            .expect("wait for shared update");
            assert_eq!(update.value.as_deref(), Some("88.5"));

            subscription.shutdown().await;
            client.disconnect().await.expect("disconnect client");
        }));
    }

    for _ in 0..CLIENTS {
        ready_rx.recv().await.expect("all clients ready");
    }
    tokio::time::sleep(Duration::from_millis(200)).await;
    store
        .update_with_quality_at(
            "temp",
            PointValue::Double(88.5),
            PointQuality::Good,
            Some(SystemTime::now()),
        )
        .expect("update shared store");

    for task in tasks {
        task.await.expect("client task panicked");
    }
    for index in 0..CLIENTS {
        assert_eq!(
            store.get(&format!("c{index}")).unwrap().value,
            PointValue::Double(10.0 + index as f64)
        );
    }
    server.shutdown().await.expect("shutdown server");
}
