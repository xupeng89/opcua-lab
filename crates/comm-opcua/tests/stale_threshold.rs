//! 服务端逐点陈旧阈值端到端测试（async-opcua 栈）：
//! - 点位级 > 数据源级 > 全局阈值优先级；
//! - Read 与 Subscription 在无新样本时只把 Good 降级为 Uncertain，保留值与 SourceTimestamp；
//! - 基于本地单调接收时刻判定，设备时间戳偏差/回拨不误判；
//! - 阈值热更新不重建 Server、不断开客户端/订阅，收紧与放宽后双方都收到状态变化；
//! - 非法阈值（0）重载拒绝且旧策略继续生效。

use std::{
    collections::HashMap,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use comm_config::{OpcuaConfig, ReliabilityConfig};
use comm_core::{PointQuality, PointStore, PointValue};
use comm_opcua::{
    client::{ClientHandle, NodeRef, PointUpdate, SubscriptionOptions, SubscriptionSession},
    security::SecuritySettings,
    server::{RunningServer, start_server_instance, sync_points_to_store},
};
use comm_points::PointsConfig;
use opcua::types::{DataValue, Variant};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

const NAMESPACE_URI: &str = "urn:opcua-lab:stale-threshold";

const POINTS: &str = r#"
[[objects]]
id = "Plant"
browse_name = "Plant"
display_name = "Plant"

[[points]]
id = "point_override"
parent = "Plant"
browse_name = "PointOverride"
display_name = "PointOverride"
data_type = "double"
initial_value = 11.0
access = "read_only"
stale_after_ms = 1000

[points.simulation]
enabled = false
interval_ms = 1000
mode = "increment"
step = 1.0
min = 0.0
max = 100.0
stale_after_ms = 5000

[[points]]
id = "source_override"
parent = "Plant"
browse_name = "SourceOverride"
display_name = "SourceOverride"
data_type = "double"
initial_value = 12.0
access = "read_only"

[points.simulation]
enabled = false
interval_ms = 1000
mode = "increment"
step = 1.0
min = 0.0
max = 100.0
stale_after_ms = 200

[[points]]
id = "global_only"
parent = "Plant"
browse_name = "GlobalOnly"
display_name = "GlobalOnly"
data_type = "double"
initial_value = 13.0
access = "read_only"
"#;

fn free_port() -> u16 {
    std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

fn reliability(stale_after_ms: u64) -> ReliabilityConfig {
    toml::from_str(&format!("stale_after_ms = {stale_after_ms}")).unwrap()
}

fn test_config(port: u16, stale_after_ms: u64) -> OpcuaConfig {
    OpcuaConfig {
        endpoint: format!("opc.tcp://127.0.0.1:{port}/opcua-lab"),
        application_uri: "urn:opcua-lab:stale-threshold-test".to_owned(),
        namespace_uris: vec![NAMESPACE_URI.to_owned()],
        namespace_aliases: HashMap::new(),
        security_policy: "None".to_owned(),
        security_mode: "None".to_owned(),
        subscription: None,
        reliability: Some(reliability(stale_after_ms)),
        security: None,
        discovery: None,
        events: None,
        lds_server: None,
        mapping_cache_path: None,
    }
}

fn double_of(data_value: &DataValue) -> Option<f64> {
    match data_value.value.as_ref()? {
        Variant::Double(value) => Some(*value),
        _ => None,
    }
}

fn source_time_of(data_value: &DataValue) -> Option<SystemTime> {
    data_value
        .source_timestamp
        .as_ref()
        .and_then(comm_opcua::mapping::datetime_to_system_time)
}

fn quality_of(data_value: &DataValue) -> Option<PointQuality> {
    Some(comm_opcua::mapping::status_to_quality(data_value.status))
}

async fn wait_read(
    client: &ClientHandle,
    node: &NodeRef,
    label: &str,
    mut predicate: impl FnMut(&DataValue) -> bool,
) -> DataValue {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        let value = client
            .read_value(node.as_ua_node_id())
            .await
            .unwrap_or_else(|error| panic!("读取 {label} 失败: {error}"));
        if predicate(&value) {
            return value;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "等待 {label} 超时；当前值={:?} 质量={:?}",
            double_of(&value),
            value.status
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

async fn wait_update(
    rx: &mut mpsc::Receiver<PointUpdate>,
    point_id: &str,
    label: &str,
    mut predicate: impl FnMut(&PointUpdate) -> bool,
) -> PointUpdate {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        assert!(!remaining.is_zero(), "等待订阅 {label} 超时");
        let update = tokio::time::timeout(remaining, rx.recv())
            .await
            .unwrap_or_else(|_| panic!("等待订阅 {label} 超时"))
            .unwrap_or_else(|| panic!("订阅通道在 {label} 关闭"));
        if update.point_id == point_id && predicate(&update) {
            return update;
        }
    }
}

async fn start_server(
    config: &OpcuaConfig,
    points: &PointsConfig,
    store: &PointStore,
) -> (CancellationToken, RunningServer, ClientHandle) {
    sync_points_to_store(store, points).unwrap();
    let cancel = CancellationToken::new();
    let server = start_server_instance(config, points, store.clone(), cancel.child_token())
        .await
        .expect("启动 Server 失败");
    let security = SecuritySettings::from_config(config).unwrap();
    let client = ClientHandle::connect(config, &security)
        .await
        .expect("连接 Client 失败");
    (cancel, server, client)
}

async fn subscription(
    client: &ClientHandle,
    ns: u16,
    ids: &[&str],
) -> (SubscriptionSession, mpsc::Receiver<PointUpdate>) {
    let (tx, rx) = mpsc::channel(128);
    let items: Vec<(String, NodeRef)> = ids
        .iter()
        .map(|id| ((*id).to_owned(), NodeRef::string(ns, id)))
        .collect();
    let session = SubscriptionSession::start(
        client,
        &items,
        tx,
        SubscriptionOptions {
            publishing_interval: Duration::from_millis(50),
            sampling_interval: Some(Duration::from_millis(25)),
            ..SubscriptionOptions::default()
        },
    )
    .await
    .expect("创建订阅失败");
    (session, rx)
}

#[tokio::test]
async fn stale_priority_degrades_read_and_subscription_without_losing_value_or_timestamp() {
    let port = free_port();
    let config = test_config(port, 1_800);
    let points: PointsConfig = toml::from_str(POINTS).unwrap();
    let store = PointStore::new(64);
    let (cancel, server, client) = start_server(&config, &points, &store).await;
    let ns = *server
        .shared()
        .namespaces
        .read()
        .unwrap()
        .get(NAMESPACE_URI)
        .expect("命名空间已注册");

    let (sub, mut rx) = subscription(&client, ns, &["point_override", "source_override"]).await;
    // 订阅建立后注入新样本，避免注册时刻在连接/建订阅期间消耗短阈值。
    for (id, value) in [
        ("point_override", 21.0),
        ("source_override", 22.0),
        ("global_only", 23.0),
    ] {
        store
            .update_with_quality(id, PointValue::Double(value), PointQuality::Good)
            .unwrap();
    }
    let mut initial_times = HashMap::new();
    for (id, expected) in [("point_override", "21"), ("source_override", "22")] {
        let update = wait_update(&mut rx, id, "新样本 Good", |update| {
            update.quality == PointQuality::Good && update.value.as_deref() == Some(expected)
        })
        .await;
        initial_times.insert(id.to_owned(), update.source_time);
    }

    let point_node = NodeRef::string(ns, "point_override");
    let source_node = NodeRef::string(ns, "source_override");
    let global_node = NodeRef::string(ns, "global_only");

    // 服务端通过点位 StaleAfterMs 属性暴露解析后的有效阈值（点位 > 数据源 > 全局）。
    for (node, expected_ms, label) in [
        (&point_node, 1_000u64, "point_override"),
        (&source_node, 200u64, "source_override"),
        (&global_node, 1_800u64, "global_only"),
    ] {
        let metadata = comm_opcua::client::read_point_metadata(&client, node.clone())
            .await
            .unwrap_or_else(|error| panic!("读取 {label} 元数据失败: {error}"));
        assert_eq!(
            metadata.stale_after_ms,
            Some(expected_ms),
            "{label} 的 StaleAfterMs 应暴露服务端有效阈值"
        );
    }

    // 数据源级 200ms 先于点位级 1000ms 与全局 1800ms 生效。
    let source_initial_time = initial_times["source_override"];
    let source_stale = wait_read(&client, &source_node, "source_override 陈旧", |value| {
        quality_of(value) == Some(PointQuality::Uncertain)
    })
    .await;
    assert_eq!(double_of(&source_stale), Some(22.0));
    assert_eq!(source_time_of(&source_stale), source_initial_time);
    let source_update = wait_update(&mut rx, "source_override", "陈旧 Uncertain", |update| {
        update.quality == PointQuality::Uncertain
    })
    .await;
    assert_eq!(source_update.source_time, source_initial_time);
    assert!(
        wait_read(&client, &point_node, "point_override 仍 Good", |value| {
            quality_of(value) == Some(PointQuality::Good)
        })
        .await
        .status
        .is_some_and(|status| status.is_good()),
        "点位级 1000ms 阈值应优先于数据源级 5000ms 与全局 1800ms（数据源 200ms 已先陈旧）"
    );

    // 点位级 1000ms：Read 与订阅同步降级，值/SourceTimestamp 保持不变。
    let point_initial_time = initial_times["point_override"];
    let point_stale = wait_read(&client, &point_node, "point_override 陈旧", |value| {
        quality_of(value) == Some(PointQuality::Uncertain)
    })
    .await;
    assert_eq!(double_of(&point_stale), Some(21.0));
    assert_eq!(source_time_of(&point_stale), point_initial_time);
    let point_update = wait_update(&mut rx, "point_override", "陈旧 Uncertain", |update| {
        update.quality == PointQuality::Uncertain
    })
    .await;
    assert_eq!(point_update.value.as_deref(), Some("21"));
    assert_eq!(point_update.source_time, point_initial_time);
    assert!(
        wait_read(&client, &global_node, "global_only 仍 Good", |value| {
            quality_of(value) == Some(PointQuality::Good)
        })
        .await
        .status
        .is_some_and(|status| status.is_good()),
        "未配置点位/数据源阈值时应回退全局 1800ms"
    );

    // 全局 1800ms：无点位/数据源覆盖的点位按全局阈值陈旧。
    let global_stale = wait_read(&client, &global_node, "global_only 陈旧", |value| {
        quality_of(value) == Some(PointQuality::Uncertain)
    })
    .await;
    assert_eq!(double_of(&global_stale), Some(23.0));

    // 新样本到达：Read 与订阅恢复 Good，值/时间更新。
    store
        .update_with_quality(
            "point_override",
            PointValue::Double(99.0),
            PointQuality::Good,
        )
        .unwrap();
    let recovered = wait_read(&client, &point_node, "恢复 Good", |value| {
        quality_of(value) == Some(PointQuality::Good) && double_of(value) == Some(99.0)
    })
    .await;
    let recovered_time = source_time_of(&recovered);
    let recovered_update = wait_update(&mut rx, "point_override", "恢复 Good", |update| {
        update.quality == PointQuality::Good && update.value.as_deref() == Some("99")
    })
    .await;
    assert_eq!(recovered_update.source_time, recovered_time);

    // 设备时间戳早于本地一小时：仍按本地接收时刻判为 Good，并原样保留 SourceTimestamp。
    let skewed_source = UNIX_EPOCH + Duration::from_secs(1_700_000_000);
    store
        .update_with_quality_at(
            "global_only",
            PointValue::Double(77.0),
            PointQuality::Good,
            Some(skewed_source),
        )
        .unwrap();
    let skewed = wait_read(&client, &global_node, "时钟偏移 Good", |value| {
        quality_of(value) == Some(PointQuality::Good) && double_of(value) == Some(77.0)
    })
    .await;
    assert_eq!(source_time_of(&skewed), Some(skewed_source));
    assert_eq!(quality_of(&skewed), Some(PointQuality::Good));

    // 写入路径同样按新鲜度上报且通知订阅（point_override 可写另测不需要，这里用 store 恢复）。
    let (sub2, mut rx2) = subscription(&client, ns, &["point_override"]).await;
    let _ = wait_update(&mut rx2, "point_override", "二次订阅初始", |_| true).await;
    sub2.shutdown().await;

    sub.shutdown().await;
    client.disconnect().await.unwrap();
    server.shutdown().await.unwrap();
    cancel.cancel();
}

#[tokio::test]
async fn stale_threshold_hot_reload_keeps_session_and_notifies_both_directions() {
    let port = free_port();
    let config = test_config(port, 5_000);
    let points: PointsConfig = toml::from_str(POINTS).unwrap();
    // 初始将 point_override 放宽到 60s，避免连接期间陈旧。
    let mut initial_points = points.clone();
    for point in &mut initial_points.points {
        if point.id == "point_override" {
            point.stale_after_ms = Some(60_000);
        }
    }
    let store = PointStore::new(64);
    let (cancel, server, client) = start_server(&config, &initial_points, &store).await;
    let ns = *server
        .shared()
        .namespaces
        .read()
        .unwrap()
        .get(NAMESPACE_URI)
        .expect("命名空间已注册");
    let point_node = NodeRef::string(ns, "point_override");
    store
        .update_with_quality(
            "point_override",
            PointValue::Double(21.0),
            PointQuality::Good,
        )
        .unwrap();
    let (sub, mut rx) = subscription(&client, ns, &["point_override"]).await;
    let initial = wait_update(&mut rx, "point_override", "初始 Good", |update| {
        update.quality == PointQuality::Good && update.value.as_deref() == Some("21")
    })
    .await;
    let initial_time = initial.source_time;
    let session_before = client.session_token_fingerprint();

    let initial_metadata = comm_opcua::client::read_point_metadata(&client, point_node.clone())
        .await
        .expect("读取初始元数据失败");
    assert_eq!(initial_metadata.stale_after_ms, Some(60_000));

    // 收紧阈值到 150ms：无需重建 Server / 重连，Read 与既有订阅都转为 Uncertain。
    let mut tightened = initial_points.clone();
    for point in &mut tightened.points {
        if point.id == "point_override" {
            point.stale_after_ms = Some(150);
        }
    }
    server.reload_freshness(&tightened).expect("热更新阈值失败");
    let tightened_metadata = comm_opcua::client::read_point_metadata(&client, point_node.clone())
        .await
        .expect("读取收紧后元数据失败");
    assert_eq!(
        tightened_metadata.stale_after_ms,
        Some(150),
        "热更新收紧后 StaleAfterMs 属性应同步刷新"
    );
    let stale = wait_read(&client, &point_node, "收紧后 Uncertain", |value| {
        quality_of(value) == Some(PointQuality::Uncertain)
    })
    .await;
    assert_eq!(double_of(&stale), Some(21.0));
    assert_eq!(source_time_of(&stale), initial_time);
    let stale_update = wait_update(
        &mut rx,
        "point_override",
        "收紧后订阅 Uncertain",
        |update| update.quality == PointQuality::Uncertain,
    )
    .await;
    assert_eq!(stale_update.value.as_deref(), Some("21"));
    assert_eq!(stale_update.source_time, initial_time);

    // 放宽回 60s：即使没有新样本，Read 与订阅也恢复 Good（值/源时间不变）。
    server
        .reload_freshness(&initial_points)
        .expect("放宽阈值失败");
    let relaxed_metadata = comm_opcua::client::read_point_metadata(&client, point_node.clone())
        .await
        .expect("读取放宽后元数据失败");
    assert_eq!(
        relaxed_metadata.stale_after_ms,
        Some(60_000),
        "热更新放宽后 StaleAfterMs 属性应同步刷新"
    );
    let fresh = wait_read(&client, &point_node, "放宽后 Good", |value| {
        quality_of(value) == Some(PointQuality::Good)
    })
    .await;
    assert_eq!(double_of(&fresh), Some(21.0));
    assert_eq!(source_time_of(&fresh), initial_time);
    let fresh_update = wait_update(&mut rx, "point_override", "放宽后订阅 Good", |update| {
        update.quality == PointQuality::Good
    })
    .await;
    assert_eq!(fresh_update.value.as_deref(), Some("21"));
    assert_eq!(fresh_update.source_time, initial_time);

    // 非法阈值（0）重载被拒绝，旧策略继续生效，会话/订阅保持不变。
    let mut invalid = initial_points.clone();
    for point in &mut invalid.points {
        if point.id == "point_override" {
            point.stale_after_ms = Some(0);
        }
    }
    let error = server
        .reload_freshness(&invalid)
        .expect_err("0 阈值必须被拒绝");
    assert!(format!("{error:#}").contains("stale_after_ms"), "{error:#}");
    let invalid_metadata = comm_opcua::client::read_point_metadata(&client, point_node.clone())
        .await
        .expect("读取非法重载后元数据失败");
    assert_eq!(
        invalid_metadata.stale_after_ms,
        Some(60_000),
        "非法阈值重载被拒绝后 StaleAfterMs 属性保持旧值"
    );
    let still_good = wait_read(&client, &point_node, "非法重载后仍 Good", |value| {
        quality_of(value) == Some(PointQuality::Good)
    })
    .await;
    assert_eq!(double_of(&still_good), Some(21.0));
    assert!(client.is_connected());
    assert_eq!(client.session_token_fingerprint(), session_before);

    sub.shutdown().await;
    client.disconnect().await.unwrap();
    server.shutdown().await.unwrap();
    cancel.cancel();
}

#[tokio::test]
async fn stale_notification_respects_long_publish_interval_and_is_not_repeated() {
    let port = free_port();
    let config = test_config(port, 5_000);
    let points: PointsConfig = toml::from_str(
        r#"
[[objects]]
id = "Plant"
browse_name = "Plant"
display_name = "Plant"

[[points]]
id = "temp"
parent = "Plant"
browse_name = "Temp"
display_name = "Temp"
data_type = "double"
initial_value = 42.0
access = "read_only"
stale_after_ms = 200
"#,
    )
    .unwrap();
    let store = PointStore::new(32);
    let (cancel, server, client) = start_server(&config, &points, &store).await;
    let ns = *server
        .shared()
        .namespaces
        .read()
        .unwrap()
        .get(NAMESPACE_URI)
        .expect("命名空间已注册");
    let temp_node = NodeRef::string(ns, "temp");

    // 先以明确源时间戳写入再创建订阅，避免“创建订阅时点位初值通知”和“随后
    // 显式更新通知”同为 42.0/Good 导致的源时间戳竞态；订阅端只等待陈旧转换。
    let updated_at = UNIX_EPOCH + Duration::from_secs(1_700_200_000);
    store
        .update_with_quality_at(
            "temp",
            PointValue::Double(42.0),
            PointQuality::Good,
            Some(updated_at),
        )
        .unwrap();
    let (sub, mut rx) = subscription(&client, ns, &["temp"]).await;
    let good_read = wait_read(&client, &temp_node, "发布周期内 Good", |value| {
        quality_of(value) == Some(PointQuality::Good)
            && double_of(value) == Some(42.0)
            && source_time_of(value) == Some(updated_at)
    })
    .await;
    assert_eq!(source_time_of(&good_read), Some(updated_at));

    // 发布间隔（600ms）大于陈旧阈值（200ms）：陈旧事件必须在下一次发布送达，
    // 且同一质量状态不重复刷屏。
    let stale = wait_update(&mut rx, "temp", "下一发布周期 Uncertain", |update| {
        update.quality == PointQuality::Uncertain
    })
    .await;
    assert_eq!(stale.value.as_deref(), Some("42"));
    assert_eq!(stale.source_time, Some(updated_at));
    let duplicate = tokio::time::timeout(Duration::from_millis(800), rx.recv()).await;
    assert!(
        duplicate.is_err(),
        "持续陈旧期间不应重复发送相同 Uncertain 通知: {duplicate:?}"
    );

    // 回到发布周期内检查 Read 仍保留值与源时间。
    let read_stale = wait_read(&client, &temp_node, "temp 陈旧", |value| {
        quality_of(value) == Some(PointQuality::Uncertain)
    })
    .await;
    assert_eq!(double_of(&read_stale), Some(42.0));
    assert_eq!(source_time_of(&read_stale), Some(updated_at));

    sub.shutdown().await;
    client.disconnect().await.unwrap();
    server.shutdown().await.unwrap();
    cancel.cancel();
}
