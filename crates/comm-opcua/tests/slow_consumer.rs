//! 慢消费者故障隔离：一个客户端订阅通道容量仅 1 且长期不消费，更新洪泛期间
//! 只增加该客户端的丢弃计数，不影响另一个客户端正常读写；排空后订阅可继续收到最新值。

use std::{collections::HashMap, time::Duration};

use comm_config::OpcuaConfig;
use comm_core::{PointQuality, PointStore, PointValue};
use comm_opcua::{
    client::{
        ClientHandle, NodeRef, SubscriptionOptions, SubscriptionSession, read_values, write_values,
    },
    security::SecuritySettings,
    server::{start_server_instance, sync_points_to_store},
};
use comm_points::PointsConfig;
use opcua::types::{DataValue, Variant};
use tokio::{sync::mpsc, time::timeout};
use tokio_util::sync::CancellationToken;

const POINTS: &str = r#"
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
initial_value = 10.0
access = "read_write"

[[points]]
id = "ping"
parent = "plant"
browse_name = "Ping"
display_name = "Ping"
data_type = "double"
initial_value = 0.0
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
        application_uri: "urn:opcua-lab:slow-consumer-test".to_owned(),
        namespace_uris: vec!["urn:opcua-lab:slow-consumer".to_owned()],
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
async fn slow_subscription_consumer_does_not_block_other_client_or_lose_latest() {
    let port = free_port();
    let config = test_config(port);
    let points: PointsConfig = toml::from_str(POINTS).expect("parse points");
    let store = PointStore::new(128);
    sync_points_to_store(&store, &points).expect("sync points");
    let cancel = CancellationToken::new();
    let server = start_server_instance(&config, &points, store.clone(), cancel.child_token())
        .await
        .expect("start server");
    let security = SecuritySettings::from_config(&config).expect("security");
    let slow_client = ClientHandle::connect(&config, &security)
        .await
        .expect("connect slow client");
    let fast_client = ClientHandle::connect(&config, &security)
        .await
        .expect("connect fast client");
    let ns = *server
        .shared()
        .namespaces
        .read()
        .unwrap()
        .get("urn:opcua-lab:slow-consumer")
        .expect("namespace registered");
    let temp = NodeRef::string(ns, "temp");
    let ping = NodeRef::string(ns, "ping");

    let (tx, mut rx) = mpsc::channel(1);
    let subscription = SubscriptionSession::start(
        &slow_client,
        &[("temp".to_owned(), temp.clone())],
        tx,
        SubscriptionOptions {
            publishing_interval: Duration::from_millis(50),
            sampling_interval: Some(Duration::from_millis(20)),
            queue_size: 1,
            ..SubscriptionOptions::default()
        },
    )
    .await
    .expect("start slow subscription");
    let initial = timeout(Duration::from_secs(3), rx.recv())
        .await
        .expect("initial update timeout")
        .expect("subscription channel closed");
    assert_eq!(initial.quality, PointQuality::Good);

    // 慢消费者不再读取 rx，持续制造更新；同时另一客户端正常读写。
    for round in 0..80u32 {
        store
            .update_with_quality_at(
                "temp",
                PointValue::Double(20.0 + f64::from(round) * 0.5),
                PointQuality::Good,
                Some(std::time::SystemTime::now()),
            )
            .expect("update temp");
        if round % 10 == 0 {
            let reads = read_values(&fast_client, &[temp.clone(), ping.clone()])
                .await
                .expect("fast client read");
            assert!(
                reads.iter().all(|item| item.status.is_good()),
                "fast client read bad"
            );
            let value = f64::from(round);
            let writes = write_values(
                &fast_client,
                &[(ping.clone(), DataValue::new_now(Variant::Double(value)))],
            )
            .await
            .expect("fast client write");
            assert!(
                writes.iter().all(|item| item.status.is_good()),
                "fast client write bad"
            );
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    tokio::time::sleep(Duration::from_millis(150)).await;

    let diagnostics = subscription.diagnostics(1, config.endpoint.clone(), None);
    let dropped = diagnostics.subscriptions[0].dropped_notifications;
    assert!(
        dropped > 0,
        "慢消费者应累计丢弃计数，实际 dropped_notifications={dropped}"
    );
    let notifications = diagnostics.subscriptions[0].notification_count;
    assert!(
        notifications >= dropped,
        "通知统计应不小于丢弃数: notifications={notifications}, dropped={dropped}"
    );

    // 排空积压后恢复消费，写入终值并确认订阅仍能收到最新通知。
    while rx.try_recv().is_ok() {}
    store
        .update_with_quality_at(
            "temp",
            PointValue::Double(777.0),
            PointQuality::Good,
            Some(std::time::SystemTime::now()),
        )
        .expect("update final temp");
    let deadline = tokio::time::Instant::now() + Duration::from_secs(4);
    loop {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        assert!(!remaining.is_zero(), "慢消费者恢复后未收到终值 777.0");
        let update = timeout(remaining, rx.recv())
            .await
            .expect("wait final update timeout")
            .expect("subscription channel closed");
        let value = update
            .value
            .as_deref()
            .and_then(|raw| raw.parse::<f64>().ok());
        if update.quality == PointQuality::Good
            && value.is_some_and(|value| (value - 777.0).abs() < 1e-6)
        {
            break;
        }
    }

    let _ = subscription.shutdown().await;
    slow_client.disconnect().await.expect("disconnect slow");
    fast_client.disconnect().await.expect("disconnect fast");
    server.shutdown().await.expect("shutdown server");
}
