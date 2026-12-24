//! 客户端订阅绝对死区端到端测试：仅在数值标量监控项挂载 DataChangeFilter，
//! 小于死区的数值变化被抑制，质量变化与非数值点位仍正常上报，修改采样间隔后过滤器保持。

use std::{collections::HashMap, time::Duration};

use comm_config::{OpcuaConfig, SubscriptionDeadbandType};
use comm_core::{PointQuality, PointStore, PointValue};
use comm_opcua::{
    client::{
        ClientHandle, NodeRef, PointUpdate, SubscriptionOptions, SubscriptionSession,
        read_point_metadata,
    },
    security::SecuritySettings,
    server::{start_server_instance, sync_points_to_store},
};
use comm_points::{EngineeringRange, PointsConfig};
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
id = "valve"
parent = "plant"
browse_name = "Valve"
display_name = "Valve"
data_type = "boolean"
initial_value = false
access = "read_write"

[[points]]
id = "label"
parent = "plant"
browse_name = "Label"
display_name = "Label"
data_type = "string"
initial_value = "init"
access = "read_write"

[[points]]
id = "curve"
parent = "plant"
browse_name = "Curve"
display_name = "Curve"
data_type = "double_array"
initial_value = [1.0, 2.0]
access = "read_write"

[[points]]
id = "temp_range"
parent = "plant"
browse_name = "TemperatureRange"
display_name = "TemperatureRange"
data_type = "double"
initial_value = 50.0
access = "read_write"
engineering_unit = "°C"
engineering_unit_id = 4408652
engineering_range = { low = 0.0, high = 100.0 }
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
        application_uri: "urn:opcua-lab:subscription-deadband-test".to_owned(),
        namespace_uris: vec!["urn:opcua-lab:subscription-deadband".to_owned()],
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
            .expect("wait for subscription update timeout")
            .expect("subscription channel closed");
        if update.point_id == point_id && predicate(&update) {
            return update;
        }
    }
}

#[tokio::test]
async fn subscription_deadband_filters_numeric_scalars_only() {
    let port = free_port();
    let config = test_config(port);
    let points: PointsConfig = toml::from_str(POINTS).unwrap();
    let store = PointStore::new(256);
    sync_points_to_store(&store, &points).unwrap();
    let cancel = CancellationToken::new();
    let server = start_server_instance(&config, &points, store.clone(), cancel.child_token())
        .await
        .expect("start server");
    tokio::time::sleep(Duration::from_millis(200)).await;

    let security = SecuritySettings::from_config(&config).unwrap();
    let client = ClientHandle::connect(&config, &security)
        .await
        .expect("connect client");
    let ns = *server
        .shared()
        .namespaces
        .read()
        .unwrap()
        .get("urn:opcua-lab:subscription-deadband")
        .expect("primary namespace registered");

    let (tx, mut rx) = mpsc::channel(64);
    let options = SubscriptionOptions {
        publishing_interval: Duration::from_millis(100),
        sampling_interval: Some(Duration::from_millis(50)),
        queue_size: 1,
        deadband: Some(1.0),
        ..SubscriptionOptions::default()
    };
    let mut subscription = SubscriptionSession::start(
        &client,
        &[
            ("temp".to_owned(), NodeRef::string(ns, "temp")),
            ("valve".to_owned(), NodeRef::string(ns, "valve")),
            ("label".to_owned(), NodeRef::string(ns, "label")),
            ("curve".to_owned(), NodeRef::string(ns, "curve")),
        ],
        tx,
        options,
    )
    .await
    .expect("start subscription with deadband");

    // 初始值：所有点位均能正常创建监控项并收到首个值（非数值点位未挂过滤器）。
    let initial = collect_for(&mut rx, Duration::from_millis(350)).await;
    for point_id in ["temp", "valve", "label", "curve"] {
        assert!(
            initial.iter().any(|update| update.point_id == point_id),
            "初始值应包含 {point_id}: {initial:?}"
        );
    }

    // 小于绝对死区的变化被抑制。
    store
        .update_with_quality("temp", PointValue::Double(10.4), PointQuality::Good)
        .unwrap();
    let suppressed = collect_for(&mut rx, Duration::from_millis(350)).await;
    assert!(
        !suppressed.iter().any(|update| update.point_id == "temp"),
        "小于死区的数值变化不应上报: {suppressed:?}"
    );

    // 超过死区的变化正常上报。
    store
        .update_with_quality("temp", PointValue::Double(12.0), PointQuality::Good)
        .unwrap();
    let updated = wait_for_point(&mut rx, "temp", |update| {
        update.value.as_deref() == Some("12")
    })
    .await;
    assert_eq!(updated.quality, PointQuality::Good);

    // 再次小于死区，继续抑制。
    store
        .update_with_quality("temp", PointValue::Double(12.4), PointQuality::Good)
        .unwrap();
    let suppressed = collect_for(&mut rx, Duration::from_millis(350)).await;
    assert!(
        !suppressed.iter().any(|update| update.point_id == "temp"),
        "小于死区的数值变化不应上报: {suppressed:?}"
    );

    // 质量变化不受死区抑制。
    store
        .update_with_quality("temp", PointValue::Double(12.4), PointQuality::Bad)
        .unwrap();
    let bad = wait_for_point(&mut rx, "temp", |update| {
        update.quality == PointQuality::Bad
    })
    .await;
    assert_eq!(bad.value.as_deref(), Some("12.4"));

    // Boolean / String / 数组点位跳过过滤器，仍正常上报变化。
    store
        .update_with_quality("valve", PointValue::Boolean(true), PointQuality::Good)
        .unwrap();
    store
        .update_with_quality(
            "label",
            PointValue::String("changed".to_owned()),
            PointQuality::Good,
        )
        .unwrap();
    store
        .update_with_quality(
            "curve",
            PointValue::DoubleArray(vec![3.0, 4.0]),
            PointQuality::Good,
        )
        .unwrap();
    let valve = wait_for_point(&mut rx, "valve", |_| true).await;
    assert_eq!(valve.value.as_deref(), Some("true"));
    let label = wait_for_point(&mut rx, "label", |_| true).await;
    assert_eq!(label.value.as_deref(), Some("changed"));
    let curve = wait_for_point(&mut rx, "curve", |_| true).await;
    assert!(
        curve
            .value
            .as_deref()
            .is_some_and(|value| value.contains('3') && value.contains('4')),
        "数组变化应上报: {curve:?}"
    );

    // 恢复质量并修改采样间隔：ModifyMonitoredItems 保留原死区过滤器。
    store
        .update_with_quality("temp", PointValue::Double(12.4), PointQuality::Good)
        .unwrap();
    wait_for_point(&mut rx, "temp", |update| {
        update.quality == PointQuality::Good
    })
    .await;
    subscription
        .modify_intervals(100, Some(50))
        .await
        .expect("modify intervals");
    let _ = collect_for(&mut rx, Duration::from_millis(150)).await;
    store
        .update_with_quality("temp", PointValue::Double(12.8), PointQuality::Good)
        .unwrap();
    let suppressed = collect_for(&mut rx, Duration::from_millis(350)).await;
    assert!(
        !suppressed.iter().any(|update| update.point_id == "temp"),
        "修改采样间隔后死区仍应生效: {suppressed:?}"
    );
    store
        .update_with_quality("temp", PointValue::Double(14.0), PointQuality::Good)
        .unwrap();
    wait_for_point(&mut rx, "temp", |update| {
        update.value.as_deref() == Some("14")
    })
    .await;

    subscription.shutdown().await;
    client.disconnect().await.expect("disconnect");
    server.shutdown().await.expect("server shutdown");
}

#[tokio::test]
async fn subscription_percent_deadband_uses_eurange_and_falls_back_without_range() {
    let port = free_port();
    let config = test_config(port);
    let points: PointsConfig = toml::from_str(POINTS).unwrap();
    let store = PointStore::new(256);
    sync_points_to_store(&store, &points).unwrap();
    let cancel = CancellationToken::new();
    let server = start_server_instance(&config, &points, store.clone(), cancel.child_token())
        .await
        .expect("start server");
    tokio::time::sleep(Duration::from_millis(200)).await;

    let security = SecuritySettings::from_config(&config).unwrap();
    let client = ClientHandle::connect(&config, &security)
        .await
        .expect("connect client");
    let ns = *server
        .shared()
        .namespaces
        .read()
        .unwrap()
        .get("urn:opcua-lab:subscription-deadband")
        .expect("primary namespace registered");

    // 标准 EUInformation 与 EURange 属性可被客户端解析。
    let metadata = read_point_metadata(&client, NodeRef::string(ns, "temp_range"))
        .await
        .expect("read point metadata");
    assert_eq!(metadata.engineering_unit.as_deref(), Some("°C"));
    assert_eq!(metadata.engineering_unit_id, Some(4_408_652));
    assert_eq!(
        metadata.engineering_range,
        Some(EngineeringRange::new(0.0, 100.0))
    );

    let (tx, mut rx) = mpsc::channel(64);
    let options = SubscriptionOptions {
        publishing_interval: Duration::from_millis(100),
        sampling_interval: Some(Duration::from_millis(50)),
        queue_size: 1,
        deadband: Some(10.0),
        deadband_type: SubscriptionDeadbandType::Percent,
        ..SubscriptionOptions::default()
    };
    let subscription = SubscriptionSession::start(
        &client,
        &[
            ("temp_range".to_owned(), NodeRef::string(ns, "temp_range")),
            ("temp".to_owned(), NodeRef::string(ns, "temp")),
        ],
        tx,
        options,
    )
    .await
    .expect("start subscription with percent deadband");

    let initial = collect_for(&mut rx, Duration::from_millis(350)).await;
    for point_id in ["temp_range", "temp"] {
        assert!(
            initial.iter().any(|update| update.point_id == point_id),
            "初始值应包含 {point_id}: {initial:?}"
        );
    }

    // 10% × (100 - 0) = 10，变化 8 被抑制。
    store
        .update_with_quality("temp_range", PointValue::Double(58.0), PointQuality::Good)
        .unwrap();
    let suppressed = collect_for(&mut rx, Duration::from_millis(350)).await;
    assert!(
        !suppressed
            .iter()
            .any(|update| update.point_id == "temp_range"),
        "小于百分比死区的变化不应上报: {suppressed:?}"
    );

    // 缺少 EURange 的数值点位自动回退为无过滤器，变化仍正常上报。
    store
        .update_with_quality("temp", PointValue::Double(25.0), PointQuality::Good)
        .unwrap();
    let updated = wait_for_point(&mut rx, "temp", |update| {
        update.value.as_deref() == Some("25")
    })
    .await;
    assert_eq!(updated.quality, PointQuality::Good);

    // 变化 12 超过阈值，正常上报。
    store
        .update_with_quality("temp_range", PointValue::Double(62.0), PointQuality::Good)
        .unwrap();
    let updated = wait_for_point(&mut rx, "temp_range", |update| {
        update.value.as_deref() == Some("62")
    })
    .await;
    assert_eq!(updated.quality, PointQuality::Good);

    // 相对最近上报值 62，变化 3 继续被抑制，13 才上报。
    store
        .update_with_quality("temp_range", PointValue::Double(65.0), PointQuality::Good)
        .unwrap();
    let suppressed = collect_for(&mut rx, Duration::from_millis(350)).await;
    assert!(
        !suppressed
            .iter()
            .any(|update| update.point_id == "temp_range"),
        "小于百分比死区的变化不应上报: {suppressed:?}"
    );
    store
        .update_with_quality("temp_range", PointValue::Double(75.0), PointQuality::Good)
        .unwrap();
    let updated = wait_for_point(&mut rx, "temp_range", |update| {
        update.value.as_deref() == Some("75")
    })
    .await;
    assert_eq!(updated.quality, PointQuality::Good);

    subscription.shutdown().await;
    client.disconnect().await.expect("disconnect client");
    server.shutdown().await.expect("shutdown server");
}
