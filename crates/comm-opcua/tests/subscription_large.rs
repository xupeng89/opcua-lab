//! 大订阅回归：单订阅超过 async-opcua 默认 1000 个监控项上限与单条 Publish
//! 通知体积上限时，客户端分片创建监控项、服务端分片发布通知，全部初始值可达。

use std::{collections::HashMap, time::Duration};

use comm_config::OpcuaConfig;
use comm_core::{PointQuality, PointStore};
use comm_opcua::{
    client::{ClientHandle, NodeRef, SubscriptionOptions, SubscriptionSession},
    security::SecuritySettings,
    server::{start_server_instance, sync_points_to_store},
};
use comm_points::PointsConfig;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

const POINTS: usize = 7000;
const NAMESPACE_URI: &str = "urn:opcua-lab:large-subscription";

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
        application_uri: "urn:opcua-lab:large-subscription-test".to_owned(),
        namespace_uris: vec![NAMESPACE_URI.to_owned()],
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

fn points_toml() -> String {
    let mut text = String::from(
        "[[objects]]\nid = \"fleet\"\nbrowse_name = \"Fleet\"\ndisplay_name = \"Fleet\"\n",
    );
    for index in 0..POINTS {
        text.push_str(&format!(
            "\n[[points]]\nid = \"p{index}\"\nparent = \"fleet\"\nbrowse_name = \"P{index}\"\ndisplay_name = \"P{index}\"\ndata_type = \"double\"\ninitial_value = {index}.0\naccess = \"read_write\"\n"
        ));
    }
    text
}

#[tokio::test]
async fn large_subscription_chunks_create_and_delivers_all_initial_values() {
    let points: PointsConfig = toml::from_str(&points_toml()).expect("parse points");
    let store = PointStore::new(POINTS * 2);
    sync_points_to_store(&store, &points).expect("sync points");
    let config = test_config(free_port());
    let cancel = CancellationToken::new();
    let server = start_server_instance(&config, &points, store, cancel.child_token())
        .await
        .expect("start server");
    tokio::time::sleep(Duration::from_millis(150)).await;

    let security = SecuritySettings::from_config(&config).expect("security");
    let client = ClientHandle::connect(&config, &security)
        .await
        .expect("connect client");
    let ns = *server
        .shared()
        .namespaces
        .read()
        .unwrap()
        .get(NAMESPACE_URI)
        .expect("namespace registered");
    let targets: Vec<(String, NodeRef)> = (0..POINTS)
        .map(|index| {
            (
                format!("p{index}"),
                NodeRef::string(ns, &format!("p{index}")),
            )
        })
        .collect();
    let (tx, mut rx) = mpsc::channel(POINTS + 64);
    let subscription = SubscriptionSession::start(
        &client,
        &targets,
        tx,
        SubscriptionOptions {
            publishing_interval: Duration::from_millis(100),
            sampling_interval: None,
            queue_size: 1,
            ..SubscriptionOptions::default()
        },
    )
    .await
    .expect("start large subscription");

    let mut seen = std::collections::HashSet::with_capacity(POINTS);
    let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    while seen.len() < POINTS {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        assert!(
            !remaining.is_zero(),
            "等待初始通知超时: {}/{}",
            seen.len(),
            POINTS
        );
        let update = tokio::time::timeout(remaining, rx.recv())
            .await
            .expect("等待初始通知超时")
            .expect("订阅通道已关闭");
        assert_eq!(update.quality, PointQuality::Good, "{}", update.point_id);
        seen.insert(update.point_id);
    }
    assert_eq!(seen.len(), POINTS);

    let _ = subscription.shutdown().await;
    let _ = client.disconnect().await;
    cancel.cancel();
    server.shutdown().await.expect("shutdown server");
}
