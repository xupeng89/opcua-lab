//! 订阅生命周期、断线检测与自动重连后订阅恢复的集成测试。
//!
//! 全部走真实 OPC UA TCP：真实 opcua-server 二进制、真实 Subscription/MonitoredItem。
//! 半开连接与黑洞端点的故障代理测试已在 fault.rs 覆盖，本文件不重复。
//!
//! 覆盖：
//! - 单点/多点订阅的初始值与外部写入变化通知、point_id 映射；
//! - 取消订阅后通道关闭且不再收到通知；
//! - Server 停机后 ManagedConnection 的 Connected → Disconnected 转换与任务干净退出；
//! - Server 重启后自动重连，并通过重连后的真实写入证明 MonitoredItem 已重建；
//! - TransferSubscriptions：同一用户的新会话可接管订阅并拿到可重发序号，换用户被拒。

mod common;

use anyhow::{Context, Result};
use comm_core::PointQuality;
use comm_opcua::{
    client::{
        SubscriptionOptions, SubscriptionSession, browse_objects, connect_sync, resolve_namespace,
        transfer_subscriptions, write_typed_value,
    },
    managed::{ConnectionEvent, ManagedConnection, run_managed_connection},
    reliability::ReliabilitySettings,
    security::SecuritySettings,
};
use common::{
    BASIC_POINTS, TestServer, disconnect, free_port, prepare_secure_config, wait_connectable,
    wait_connectable_with,
};
use open62541::SubscriptionBuilder;
use std::time::Duration;
use tokio::{
    sync::mpsc,
    task::{LocalSet, spawn_local},
    time::timeout,
};

const NAMESPACE_URI: &str = "urn:dtsp:opcua:lab";

/// 快速故障检测参数：心跳 200ms、单次超时 100ms、连续 2 次失败即断开，
/// 让停机/重启场景在秒级内完成，不依赖固定 sleep 判定成功。
const FAST_RELIABILITY: ReliabilitySettings = ReliabilitySettings {
    connect_timeout: Duration::from_secs(1),
    probe_timeout: Duration::from_secs(1),
    heartbeat_interval: Duration::from_millis(200),
    heartbeat_timeout: Duration::from_millis(100),
    max_heartbeat_failures: 2,
    stale_after: comm_core::FreshnessPolicy::DEFAULT,
    session_recovery: std::time::Duration::from_secs(5),
};

fn managed_connection(port: u16) -> ManagedConnection {
    ManagedConnection {
        id: "sub-test".into(),
        endpoint: format!("opc.tcp://127.0.0.1:{port}"),
        namespace_uris: vec![NAMESPACE_URI.into()],
        namespace_aliases: Default::default(),
        subscription: SubscriptionOptions::default(),
        reliability: FAST_RELIABILITY,
        security: SecuritySettings::default(),
        discovery: None,
    }
}

/// 等待第一个满足条件的连接事件，非匹配事件被消费丢弃。
async fn wait_event(
    rx: &mut mpsc::UnboundedReceiver<ConnectionEvent>,
    mut matches: impl FnMut(&ConnectionEvent) -> bool,
    what: &str,
) -> Result<ConnectionEvent> {
    timeout(Duration::from_secs(15), async {
        while let Some(event) = rx.recv().await {
            if matches(&event) {
                return Some(event);
            }
        }
        None
    })
    .await
    .with_context(|| format!("等待 {what} 超时"))?
    .with_context(|| format!("等待 {what} 时事件通道已关闭"))
}

/// 三-1/3：单点订阅建立后立即收到初始值，值、质量、数据源时间戳齐全。
#[tokio::test]
async fn single_point_subscription_delivers_initial_value() -> Result<()> {
    let port = free_port()?;
    let (endpoint, _server) = TestServer::start(port, BASIC_POINTS)?;
    let client = wait_connectable(&endpoint).await?;
    let ns = resolve_namespace(&client, NAMESPACE_URI).await?;
    let node = browse_objects(&client, ns)
        .await?
        .remove("Process.Temperature")
        .context("未发现 Process.Temperature")?;

    let local = LocalSet::new();
    local
        .run_until(async {
            let (tx, mut rx) = mpsc::unbounded_channel();
            let subscription = SubscriptionSession::start(
                &client,
                &[("Process.Temperature".into(), node)],
                tx,
                SubscriptionOptions::default(),
            )
            .await?;

            let update = timeout(Duration::from_secs(10), rx.recv())
                .await
                .context("等待订阅初始值超时")?
                .context("订阅通道已关闭")?;
            assert_eq!(update.point_id, "Process.Temperature");
            assert_eq!(update.value.as_deref(), Some("25.000"));
            assert_eq!(update.quality, PointQuality::Good);
            assert!(update.source_time.is_some(), "初始值应带数据源时间戳");

            drop(subscription);
            Ok::<_, anyhow::Error>(())
        })
        .await?;

    disconnect(client).await;
    Ok(())
}

/// P0-2：Absolute 死区抑制小幅抖动，超过死区后正常上报。
#[tokio::test]
async fn subscription_deadband_suppresses_small_changes() -> Result<()> {
    let port = free_port()?;
    let (endpoint, _server) = TestServer::start(port, BASIC_POINTS)?;
    let client = wait_connectable(&endpoint).await?;
    let ns = resolve_namespace(&client, NAMESPACE_URI).await?;
    let node = browse_objects(&client, ns)
        .await?
        .remove("Process.Temperature")
        .context("未发现 Process.Temperature")?;

    let local = LocalSet::new();
    local
        .run_until(async {
            let (tx, mut rx) = mpsc::unbounded_channel();
            let options = SubscriptionOptions {
                publishing_interval: Duration::from_millis(100),
                deadband: Some(1.0),
                ..SubscriptionOptions::default()
            };
            let subscription = SubscriptionSession::start(
                &client,
                &[("Process.Temperature".into(), node.clone())],
                tx,
                options,
            )
            .await?;

            let initial = timeout(Duration::from_secs(10), rx.recv())
                .await
                .context("等待初始值超时")?
                .context("订阅通道已关闭")?;
            assert_eq!(initial.value.as_deref(), Some("25.000"));

            // 变化 0.5，小于死区 1.0：不应产生通知。
            write_typed_value(&client, &node, "25.5").await?;
            assert!(
                timeout(Duration::from_millis(800), rx.recv())
                    .await
                    .is_err(),
                "死区内的变化不应上报"
            );

            // 变化 1.5，超过死区：应上报新值。
            write_typed_value(&client, &node, "27.0").await?;
            let update = timeout(Duration::from_secs(5), rx.recv())
                .await
                .context("等待超过死区的更新超时")?
                .context("订阅通道已关闭")?;
            assert_eq!(update.value.as_deref(), Some("27.000"));

            drop(subscription);
            Ok::<_, anyhow::Error>(())
        })
        .await?;

    disconnect(client).await;
    Ok(())
}

/// 三-2/4/5：多点位订阅，外部客户端分别写入后通知按 point_id 正确映射。
#[tokio::test]
async fn multi_point_subscription_maps_change_notifications() -> Result<()> {
    let port = free_port()?;
    let (endpoint, _server) = TestServer::start(port, BASIC_POINTS)?;
    let subscriber = wait_connectable(&endpoint).await?;
    let writer = wait_connectable(&endpoint).await?;
    let ns = resolve_namespace(&subscriber, NAMESPACE_URI).await?;
    let discovered = browse_objects(&subscriber, ns).await?;
    let points = [
        (
            "Process.Temperature".to_owned(),
            discovered
                .get("Process.Temperature")
                .context("缺少 Temperature")?
                .clone(),
        ),
        (
            "Process.Pressure".to_owned(),
            discovered
                .get("Process.Pressure")
                .context("缺少 Pressure")?
                .clone(),
        ),
    ];

    let local = LocalSet::new();
    local
        .run_until(async {
            let (tx, mut rx) = mpsc::unbounded_channel();
            let subscription = SubscriptionSession::start(
                &subscriber,
                &points,
                tx,
                SubscriptionOptions::default(),
            )
            .await?;

            // 先收齐两个点位的初始值。
            let mut initial = std::collections::HashMap::new();
            while initial.len() < 2 {
                let update = timeout(Duration::from_secs(10), rx.recv())
                    .await?
                    .context("订阅通道已关闭")?;
                if let Some(value) = update.value {
                    initial.insert(update.point_id, value);
                }
            }
            assert_eq!(initial["Process.Temperature"], "25.000");
            assert_eq!(initial["Process.Pressure"], "1.200");

            // 第二个客户端通过真实 Write 触发变化。
            let writer_ns = resolve_namespace(&writer, NAMESPACE_URI).await?;
            write_typed_value(
                &writer,
                &open62541::ua::NodeId::string(writer_ns, "Temperature"),
                "35",
            )
            .await?;
            write_typed_value(
                &writer,
                &open62541::ua::NodeId::string(writer_ns, "Pressure"),
                "2.4",
            )
            .await?;

            // 等待两个目标值各自到达，证明通知与点位一一对应。
            let mut changed = std::collections::HashMap::new();
            while changed.get("Process.Temperature") != Some(&"35.000".to_owned())
                || changed.get("Process.Pressure") != Some(&"2.400".to_owned())
            {
                let update = timeout(Duration::from_secs(10), rx.recv())
                    .await
                    .context("等待变化通知超时")?
                    .context("订阅通道已关闭")?;
                if let Some(value) = update.value {
                    changed.insert(update.point_id, value);
                }
            }

            drop(subscription);
            Ok::<_, anyhow::Error>(())
        })
        .await?;

    disconnect(writer).await;
    disconnect(subscriber).await;
    Ok(())
}

/// 三-6：取消订阅后监控项任务结束、通道关闭，之后的写入不再产生通知。
#[tokio::test]
async fn unsubscribing_stops_further_notifications() -> Result<()> {
    let port = free_port()?;
    let (endpoint, _server) = TestServer::start(port, BASIC_POINTS)?;
    let subscriber = wait_connectable(&endpoint).await?;
    let writer = wait_connectable(&endpoint).await?;
    let ns = resolve_namespace(&subscriber, NAMESPACE_URI).await?;
    let node = browse_objects(&subscriber, ns)
        .await?
        .remove("Process.Temperature")
        .context("未发现 Process.Temperature")?;

    let local = LocalSet::new();
    local
        .run_until(async {
            let (tx, mut rx) = mpsc::unbounded_channel();
            let subscription = SubscriptionSession::start(
                &subscriber,
                &[("Process.Temperature".into(), node)],
                tx,
                SubscriptionOptions::default(),
            )
            .await?;

            let first = timeout(Duration::from_secs(10), rx.recv())
                .await?
                .context("订阅通道已关闭")?;
            assert_eq!(first.value.as_deref(), Some("25.000"));

            // Drop 触发 JoinSet 取消与 DeleteSubscriptions，根 sender 已在创建时丢弃，
            // 任务结束后接收端应收到 None。
            drop(subscription);
            let closed = timeout(Duration::from_secs(5), rx.recv())
                .await
                .context("取消订阅后通道未在 5s 内关闭")?;
            assert!(closed.is_none(), "取消订阅后通道应关闭");

            let writer_ns = resolve_namespace(&writer, NAMESPACE_URI).await?;
            write_typed_value(
                &writer,
                &open62541::ua::NodeId::string(writer_ns, "Temperature"),
                "35",
            )
            .await?;

            // 通道已关闭，写入后再等三个发布间隔：recv 只能立即得到 None，
            // 任何数据通知都意味着监控项任务未被正确取消。
            let after_write = timeout(Duration::from_millis(1500), rx.recv())
                .await
                .context("已关闭的通道不应挂起等待")?;
            assert!(after_write.is_none(), "取消订阅后不应再收到数据通知");

            Ok::<_, anyhow::Error>(())
        })
        .await?;

    disconnect(writer).await;
    disconnect(subscriber).await;
    Ok(())
}

/// 四：Server 停机（不恢复）后 ManagedConnection 产生 Connected → Disconnected，
/// 持续退避重试且不会误报 Connected；接收端关闭时任务干净退出，无任务泄漏。
#[tokio::test]
async fn server_stop_emits_disconnected_and_managed_task_exits() -> Result<()> {
    let port = free_port()?;
    let (_endpoint, mut server) = TestServer::start(port, BASIC_POINTS)?;

    let local = LocalSet::new();
    local
        .run_until(async {
            let (tx, mut rx) = mpsc::unbounded_channel();
            let handle = spawn_local(run_managed_connection(managed_connection(port), tx));

            wait_event(
                &mut rx,
                |event| matches!(event, ConnectionEvent::Connected { .. }),
                "首次 Connected",
            )
            .await?;
            wait_event(
                &mut rx,
                |event| matches!(event, ConnectionEvent::PointUpdate { .. }),
                "订阅初始数据",
            )
            .await?;

            server.stop()?;

            let event = wait_event(
                &mut rx,
                |event| matches!(event, ConnectionEvent::Disconnected { .. }),
                "停机后的 Disconnected",
            )
            .await?;
            let ConnectionEvent::Disconnected { retry_in, .. } = event else {
                unreachable!()
            };
            assert!(retry_in > Duration::ZERO, "断线事件应携带退避时长");

            // 不重启 Server：2s 窗口内只允许重试，不允许出现 Connected。
            let reconnected = timeout(
                Duration::from_secs(2),
                wait_event(
                    &mut rx,
                    |event| matches!(event, ConnectionEvent::Connected { .. }),
                    "误报的 Connected",
                ),
            )
            .await;
            assert!(
                reconnected.is_err(),
                "Server 未恢复时不应产生 Connected: {reconnected:?}"
            );

            // 接收端关闭后，退避 select 感知 tx.closed()，连接任务必须自行结束。
            drop(rx);
            timeout(Duration::from_secs(5), handle)
                .await
                .context("接收端关闭后 managed 任务未退出，存在任务泄漏")?
                .context("managed 任务 JoinError")?;

            Ok::<_, anyhow::Error>(())
        })
        .await?;

    Ok(())
}

/// 五/六（核心验收）：Server 重启后自动重连，Session/Subscription/MonitoredItem
/// 全部重建——以重连后对静态点位的真实写入能再次收到变化通知作为证据。
#[tokio::test]
async fn reconnect_rebuilds_subscription_and_delivers_new_changes() -> Result<()> {
    let port = free_port()?;
    let (endpoint, mut server) = TestServer::start(port, BASIC_POINTS)?;

    let local = LocalSet::new();
    local
        .run_until(async {
            let (tx, mut rx) = mpsc::unbounded_channel();
            let handle = spawn_local(run_managed_connection(managed_connection(port), tx));

            // 1. 首次连接 + 订阅建立，收到静态点位初始值。
            wait_event(
                &mut rx,
                |event| matches!(event, ConnectionEvent::Connected { .. }),
                "首次 Connected",
            )
            .await?;
            let initial = wait_event(
                &mut rx,
                |event| {
                    matches!(event, ConnectionEvent::PointUpdate { update, .. }
                        if update.point_id == "Process.Temperature")
                },
                "Temperature 初始通知",
            )
            .await?;
            if let ConnectionEvent::PointUpdate { update, .. } = initial {
                assert_eq!(update.value.as_deref(), Some("25.000"));
            }

            // 2. 杀掉 Server 再于原端口重启：真实 TCP 链路中断，不靠改状态变量。
            server.restart()?;

            wait_event(
                &mut rx,
                |event| matches!(event, ConnectionEvent::Disconnected { .. }),
                "断线 Disconnected",
            )
            .await?;
            wait_event(
                &mut rx,
                |event| matches!(event, ConnectionEvent::Connected { .. }),
                "重连 Connected",
            )
            .await?;

            // 等待重连后订阅重新上报的初始值（新进程 PointStore 已重置为 25.000）。
            // 这同时证明新 Session 上的 MonitoredItem 已重建；期间若出现额外
            // Connected 即属于重复连接。用事件等待而非固定 sleep。
            let mut extra_connected = 0u32;
            timeout(Duration::from_secs(15), async {
                loop {
                    let event = rx.recv().await?;
                    match event {
                        ConnectionEvent::Connected { .. } => extra_connected += 1,
                        ConnectionEvent::PointUpdate { update, .. }
                            if update.point_id == "Process.Temperature"
                                && update.value.as_deref() == Some("25.000") =>
                        {
                            return Some(());
                        }
                        _ => {}
                    }
                }
            })
            .await
            .context("等待重连后的订阅初始值超时")?
            .context("事件通道已关闭")?;
            assert_eq!(extra_connected, 0, "重连后不应出现重复 Connected");

            // 3. 重连完成后由第二个真实客户端写入静态点位（无仿真干扰）。
            let writer = wait_connectable(&endpoint).await?;
            let writer_ns = resolve_namespace(&writer, NAMESPACE_URI).await?;
            write_typed_value(
                &writer,
                &open62541::ua::NodeId::string(writer_ns, "Temperature"),
                "35",
            )
            .await?;

            // 4. 关键断言：managed 连接在新 Session 的新 MonitoredItem 上收到 35.000。
            //    重连成功本身不算数，必须收到重连后的真实变化通知。
            let recovered = wait_event(
                &mut rx,
                |event| {
                    matches!(event, ConnectionEvent::PointUpdate { update, .. }
                        if update.point_id == "Process.Temperature"
                            && update.value.as_deref() == Some("35.000"))
                },
                "重连后 Temperature=35.000 的变化通知",
            )
            .await?;
            assert!(
                matches!(recovered, ConnectionEvent::PointUpdate { .. }),
                "恢复证据必须是数据通知: {recovered:?}"
            );

            // 清理：停机并关闭接收端，确认 managed 任务退出，无资源泄漏。
            disconnect(writer).await;
            server.stop()?;
            drop(rx);
            timeout(Duration::from_secs(5), handle)
                .await
                .context("结束后 managed 任务未退出")?
                .context("managed 任务 JoinError")?;

            Ok::<_, anyhow::Error>(())
        })
        .await?;

    Ok(())
}

/// TransferSubscriptions 的授权边界：同一登录用户的新会话可以接管订阅，
/// 换成另一个用户必须被拒（否则能接管别人的订阅读到无权限数据）。
#[tokio::test]
async fn transfer_subscriptions_requires_same_user() -> Result<()> {
    let port = free_port()?;
    let (config, settings) = prepare_secure_config(
        port,
        &[
            ("operator", "secret", "operator"),
            ("viewer", "secret", "viewer"),
        ],
        BASIC_POINTS,
    )?;
    let (endpoint, _server) = TestServer::start_from_config(port, config)?;

    // 旧会话：operator 建一个真实订阅，保持连接不关闭。
    let old_client = wait_connectable_with(&endpoint, &settings[0]).await?;
    let (_client, subscription) = SubscriptionBuilder::default()
        .requested_publishing_interval(Some(Duration::from_millis(200)))
        .create(&old_client)
        .await?;
    // SubscriptionId 只公开 Display，测试里按十进制取回数值。
    let subscription_id: u32 = subscription
        .subscription_id()
        .to_string()
        .parse()
        .context("订阅 id 应为数值")?;
    assert_ne!(subscription_id, 0, "订阅 id 应由服务端分配");

    // 先验证拒绝路径：viewer 与订阅所属的 operator 不是同一用户。
    // 必须放在成功转移之前——成功后断开会话会连带删掉订阅，拒绝理由就变成 id 无效了。
    let endpoint_other = endpoint.clone();
    let other_user = settings[1].clone();
    let denied = tokio::task::spawn_blocking(move || -> Result<_> {
        let mut client = connect_sync(&endpoint_other, &other_user)?;
        let results = transfer_subscriptions(
            &mut client,
            &[subscription_id],
            false,
            Duration::from_secs(5),
        )?;
        client.disconnect();
        Ok(results)
    })
    .await
    .context("TransferSubscriptions 任务异常退出")??;
    assert_eq!(denied.len(), 1);
    assert_eq!(
        denied[0].status_name, "BadUserAccessDenied",
        "不同用户不应接管订阅"
    );

    // 再验证放行路径：同一用户 operator 的新会话可以接管。
    let endpoint_sync = endpoint.clone();
    let same_user = settings[0].clone();
    let transferred = tokio::task::spawn_blocking(move || -> Result<_> {
        let mut client = connect_sync(&endpoint_sync, &same_user)?;
        let results = transfer_subscriptions(
            &mut client,
            &[subscription_id],
            false,
            Duration::from_secs(5),
        )?;
        client.disconnect();
        Ok(results)
    })
    .await
    .context("TransferSubscriptions 任务异常退出")??;
    assert_eq!(transferred.len(), 1);
    assert!(
        transferred[0].is_good(),
        "同一用户应允许转移: {}",
        transferred[0].status_name
    );
    assert_eq!(transferred[0].subscription_id, subscription_id);

    drop(subscription);
    disconnect(old_client).await;
    Ok(())
}
