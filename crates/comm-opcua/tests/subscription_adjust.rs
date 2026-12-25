//! 客户端订阅运行期动态调整测试：修改/清除 DataChangeFilter、按监控项单独设置死区、
//! 非法参数拒绝保持旧过滤行为，以及修改发布/采样间隔后快照同步。

use std::{collections::HashMap, time::Duration};

use comm_config::{OpcuaConfig, SubscriptionDeadbandType};
use comm_core::{PointQuality, PointStore, PointValue};
use comm_opcua::{
    client::{ClientHandle, NodeRef, PointUpdate, SubscriptionOptions, SubscriptionSession},
    security::SecuritySettings,
    server::{start_server_instance, sync_points_to_store},
};
use comm_points::PointsConfig;
use tokio::sync::mpsc;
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
id = "temp_range"
parent = "plant"
browse_name = "TemperatureRange"
display_name = "TemperatureRange"
data_type = "double"
initial_value = 50.0
access = "read_write"
engineering_range = { low = 0.0, high = 100.0 }

[[points]]
id = "valve"
parent = "plant"
browse_name = "Valve"
display_name = "Valve"
data_type = "boolean"
initial_value = false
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
        application_uri: "urn:opcua-lab:subscription-adjust-test".to_owned(),
        namespace_uris: vec!["urn:opcua-lab:subscription-adjust".to_owned()],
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

async fn collect_for(rx: &mut mpsc::Receiver<PointUpdate>, duration: Duration) -> Vec<PointUpdate> {
    let deadline = tokio::time::Instant::now() + duration;
    let mut updates = Vec::new();
    loop {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            break;
        }
        match tokio::time::timeout(remaining, rx.recv()).await {
            Ok(Some(update)) => updates.push(update),
            _ => break,
        }
    }
    updates
}

async fn wait_for_point(
    rx: &mut mpsc::Receiver<PointUpdate>,
    point_id: &str,
    predicate: impl Fn(&PointUpdate) -> bool,
) -> PointUpdate {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    loop {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        let update = tokio::time::timeout(remaining, rx.recv())
            .await
            .expect("等待订阅更新超时")
            .expect("订阅通道已关闭");
        if update.point_id == point_id && predicate(&update) {
            return update;
        }
    }
}

async fn assert_suppressed(
    rx: &mut mpsc::Receiver<PointUpdate>,
    store: &PointStore,
    point_id: &str,
    value: f64,
) {
    store
        .update_with_quality(point_id, PointValue::Double(value), PointQuality::Good)
        .unwrap();
    let updates = collect_for(rx, Duration::from_millis(250)).await;
    assert!(
        !updates.iter().any(|update| update.point_id == point_id),
        "小于死区的变化不应上报（{point_id}={value}）: {updates:?}"
    );
}

fn options(deadband: Option<f64>, deadband_type: SubscriptionDeadbandType) -> SubscriptionOptions {
    SubscriptionOptions {
        publishing_interval: Duration::from_millis(50),
        sampling_interval: Some(Duration::from_millis(20)),
        queue_size: 1,
        deadband,
        deadband_type,
        ..SubscriptionOptions::default()
    }
}

#[tokio::test]
async fn subscription_runtime_deadband_adjust_absolute_item_validation_and_rollback() {
    let port = free_port();
    let config = test_config(port);
    let points: PointsConfig = toml::from_str(POINTS).unwrap();
    let store = PointStore::new(256);
    sync_points_to_store(&store, &points).unwrap();
    let cancel = CancellationToken::new();
    let server = start_server_instance(&config, &points, store.clone(), cancel.child_token())
        .await
        .expect("start server");
    tokio::time::sleep(Duration::from_millis(150)).await;
    let security = SecuritySettings::from_config(&config).unwrap();
    let client = ClientHandle::connect(&config, &security)
        .await
        .expect("connect client");
    let ns = *server
        .shared()
        .namespaces
        .read()
        .unwrap()
        .get("urn:opcua-lab:subscription-adjust")
        .expect("namespace registered");
    let (tx, mut rx) = mpsc::channel(128);
    let mut subscription = SubscriptionSession::start(
        &client,
        &[
            ("temp".to_owned(), NodeRef::string(ns, "temp")),
            ("temp_range".to_owned(), NodeRef::string(ns, "temp_range")),
            ("valve".to_owned(), NodeRef::string(ns, "valve")),
        ],
        tx,
        options(Some(5.0), SubscriptionDeadbandType::Absolute),
    )
    .await
    .expect("start subscription");

    let initial = collect_for(&mut rx, Duration::from_millis(300)).await;
    for point_id in ["temp", "temp_range", "valve"] {
        assert!(
            initial.iter().any(|update| update.point_id == point_id),
            "初始值应包含 {point_id}: {initial:?}"
        );
    }

    // 初始绝对死区 5：基线 10，+2 抑制，+6 上报。
    assert_suppressed(&mut rx, &store, "temp", 12.0).await;
    store
        .update_with_quality("temp", PointValue::Double(16.0), PointQuality::Good)
        .unwrap();
    wait_for_point(&mut rx, "temp", |update| {
        update.value.as_deref() == Some("16")
    })
    .await;

    // 运行期收紧到绝对死区 1：基线 16，+0.5 抑制，+2 上报。
    subscription
        .modify_deadband(Some(1.0), SubscriptionDeadbandType::Absolute)
        .await
        .expect("modify deadband to 1");
    assert_suppressed(&mut rx, &store, "temp", 16.5).await;
    store
        .update_with_quality("temp", PointValue::Double(18.0), PointQuality::Good)
        .unwrap();
    wait_for_point(&mut rx, "temp", |update| {
        update.value.as_deref() == Some("18")
    })
    .await;

    // 非法阈值在发请求前拒绝，旧过滤行为（1.0）保持不变。
    assert!(
        subscription
            .modify_deadband(Some(-0.5), SubscriptionDeadbandType::Absolute)
            .await
            .is_err()
    );
    assert!(
        subscription
            .modify_deadband(Some(100.5), SubscriptionDeadbandType::Percent)
            .await
            .is_err()
    );
    assert_suppressed(&mut rx, &store, "temp", 18.4).await;
    store
        .update_with_quality("temp", PointValue::Double(19.5), PointQuality::Good)
        .unwrap();
    wait_for_point(&mut rx, "temp", |update| {
        update.value.as_deref() == Some("19.5")
    })
    .await;

    // async-opcua 0.20.1 只在创建订阅时按 Percent 请求读取 EURange，ModifyMonitoredItems
    // 不刷新 EURange；因此从非 Percent 创建后切换 Percent 会被服务端拒绝。
    // API 必须回滚已部分应用的其他监控项并保留旧绝对死区 1.0。
    let percent_error = subscription
        .modify_deadband(Some(10.0), SubscriptionDeadbandType::Percent)
        .await
        .expect_err("非 Percent 创建的监控项切换百分比死区应被服务端拒绝");
    let percent_message = percent_error.to_string();
    assert!(
        percent_message.contains("BadDeadbandFilterInvalid"),
        "{percent_message}"
    );
    assert!(
        percent_message.contains("服务端已回滚 3 个监控项"),
        "{percent_message}"
    );
    assert_suppressed(&mut rx, &store, "temp", 19.9).await;
    store
        .update_with_quality("temp", PointValue::Double(21.0), PointQuality::Good)
        .unwrap();
    wait_for_point(&mut rx, "temp", |update| {
        update.value.as_deref() == Some("21")
    })
    .await;

    // 清除过滤器后任意小变化都上报。
    subscription
        .modify_deadband(None, SubscriptionDeadbandType::Absolute)
        .await
        .expect("clear deadband");
    store
        .update_with_quality("temp", PointValue::Double(21.1), PointQuality::Good)
        .unwrap();
    wait_for_point(&mut rx, "temp", |update| {
        update.value.as_deref() == Some("21.1")
    })
    .await;

    // 修改发布/采样间隔成功后，快照反映新值，且后续更新仍可达。
    subscription
        .modify_intervals(120, Some(80))
        .await
        .expect("modify intervals");
    let snapshot = subscription.snapshot();
    assert_eq!(snapshot.publishing_interval, Duration::from_millis(120));
    assert_eq!(snapshot.sampling_interval, Some(Duration::from_millis(80)));
    store
        .update_with_quality("temp", PointValue::Double(21.2), PointQuality::Good)
        .unwrap();
    wait_for_point(&mut rx, "temp", |update| {
        update.value.as_deref() == Some("21.2")
    })
    .await;

    // 按单监控项设置绝对死区 3：仅 temp 被抑制，temp_range 不受影响。
    let diagnostics = subscription.diagnostics(1, "test", None);
    let temp_id = diagnostics.subscriptions[0]
        .items
        .iter()
        .find(|item| item.point_path.as_deref() == Some("temp"))
        .expect("temp monitored item")
        .monitored_item_id;
    subscription
        .modify_item_deadband(temp_id, Some(3.0), SubscriptionDeadbandType::Absolute)
        .await
        .expect("modify temp item deadband");
    assert_suppressed(&mut rx, &store, "temp", 23.0).await;
    store
        .update_with_quality("temp_range", PointValue::Double(50.5), PointQuality::Good)
        .unwrap();
    wait_for_point(&mut rx, "temp_range", |update| {
        update.value.as_deref() == Some("50.5")
    })
    .await;
    store
        .update_with_quality("temp", PointValue::Double(25.0), PointQuality::Good)
        .unwrap();
    wait_for_point(&mut rx, "temp", |update| {
        update.value.as_deref() == Some("25")
    })
    .await;
    assert!(
        subscription
            .modify_item_deadband(u32::MAX, Some(1.0), SubscriptionDeadbandType::Absolute)
            .await
            .is_err()
    );
    assert_suppressed(&mut rx, &store, "temp", 25.5).await;
    subscription
        .modify_item_deadband(temp_id, None, SubscriptionDeadbandType::Absolute)
        .await
        .expect("clear temp item deadband");
    store
        .update_with_quality("temp", PointValue::Double(25.6), PointQuality::Good)
        .unwrap();
    wait_for_point(&mut rx, "temp", |update| {
        update.value.as_deref() == Some("25.6")
    })
    .await;

    subscription.shutdown().await;
    client.disconnect().await.expect("disconnect");
    server.shutdown().await.expect("server shutdown");
}

#[tokio::test]
async fn subscription_runtime_percent_deadband_adjust_when_created_with_percent() {
    let port = free_port();
    let config = test_config(port);
    let points: PointsConfig = toml::from_str(POINTS).unwrap();
    let store = PointStore::new(256);
    sync_points_to_store(&store, &points).unwrap();
    let cancel = CancellationToken::new();
    let server = start_server_instance(&config, &points, store.clone(), cancel.child_token())
        .await
        .expect("start server");
    tokio::time::sleep(Duration::from_millis(150)).await;
    let security = SecuritySettings::from_config(&config).unwrap();
    let client = ClientHandle::connect(&config, &security)
        .await
        .expect("connect client");
    let ns = *server
        .shared()
        .namespaces
        .read()
        .unwrap()
        .get("urn:opcua-lab:subscription-adjust")
        .expect("namespace registered");
    let (tx, mut rx) = mpsc::channel(128);
    let mut subscription = SubscriptionSession::start(
        &client,
        &[
            ("temp".to_owned(), NodeRef::string(ns, "temp")),
            ("temp_range".to_owned(), NodeRef::string(ns, "temp_range")),
        ],
        tx,
        options(Some(10.0), SubscriptionDeadbandType::Percent),
    )
    .await
    .expect("start subscription with percent deadband");
    let initial = collect_for(&mut rx, Duration::from_millis(300)).await;
    for point_id in ["temp", "temp_range"] {
        assert!(
            initial.iter().any(|update| update.point_id == point_id),
            "初始值应包含 {point_id}: {initial:?}"
        );
    }

    // 10% × 100 = 10：temp_range 基线 50，+8 抑制，+13 上报；temp 无 EURange 回退无过滤器。
    store
        .update_with_quality("temp_range", PointValue::Double(58.0), PointQuality::Good)
        .unwrap();
    let suppressed = collect_for(&mut rx, Duration::from_millis(250)).await;
    assert!(
        !suppressed
            .iter()
            .any(|update| update.point_id == "temp_range"),
        "百分比死区应抑制 8/100 的变化: {suppressed:?}"
    );
    store
        .update_with_quality("temp_range", PointValue::Double(63.0), PointQuality::Good)
        .unwrap();
    wait_for_point(&mut rx, "temp_range", |update| {
        update.value.as_deref() == Some("63")
    })
    .await;
    store
        .update_with_quality("temp", PointValue::Double(10.1), PointQuality::Good)
        .unwrap();
    wait_for_point(&mut rx, "temp", |update| {
        update.value.as_deref() == Some("10.1")
    })
    .await;

    // 运行期把百分比死区收紧到 2%：基线 63，+1 抑制，+3 上报。
    subscription
        .modify_deadband(Some(2.0), SubscriptionDeadbandType::Percent)
        .await
        .expect("modify percent deadband to 2");
    assert_suppressed(&mut rx, &store, "temp_range", 64.0).await;
    store
        .update_with_quality("temp_range", PointValue::Double(66.0), PointQuality::Good)
        .unwrap();
    wait_for_point(&mut rx, "temp_range", |update| {
        update.value.as_deref() == Some("66")
    })
    .await;

    // 运行期切换到绝对死区 1：创建时已缓存 EURange，百分比→绝对→百分比均可成功。
    subscription
        .modify_deadband(Some(1.0), SubscriptionDeadbandType::Absolute)
        .await
        .expect("modify absolute deadband after percent");
    assert_suppressed(&mut rx, &store, "temp_range", 66.5).await;
    store
        .update_with_quality("temp_range", PointValue::Double(68.0), PointQuality::Good)
        .unwrap();
    wait_for_point(&mut rx, "temp_range", |update| {
        update.value.as_deref() == Some("68")
    })
    .await;
    assert_suppressed(&mut rx, &store, "temp", 10.5).await;
    store
        .update_with_quality("temp", PointValue::Double(12.0), PointQuality::Good)
        .unwrap();
    wait_for_point(&mut rx, "temp", |update| {
        update.value.as_deref() == Some("12")
    })
    .await;

    // 再切回百分比 10%：基线 68，+8 抑制，+12 上报；temp 无 EURange 仍回退无过滤器。
    subscription
        .modify_deadband(Some(10.0), SubscriptionDeadbandType::Percent)
        .await
        .expect("switch back to percent deadband");
    assert_suppressed(&mut rx, &store, "temp_range", 72.0).await;
    store
        .update_with_quality("temp_range", PointValue::Double(80.0), PointQuality::Good)
        .unwrap();
    wait_for_point(&mut rx, "temp_range", |update| {
        update.value.as_deref() == Some("80")
    })
    .await;
    store
        .update_with_quality("temp", PointValue::Double(12.1), PointQuality::Good)
        .unwrap();
    wait_for_point(&mut rx, "temp", |update| {
        update.value.as_deref() == Some("12.1")
    })
    .await;

    subscription.shutdown().await;
    client.disconnect().await.expect("disconnect");
    server.shutdown().await.expect("server shutdown");
}
