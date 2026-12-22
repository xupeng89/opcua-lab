//! 会话内点位分组的真实 Server 端到端测试。
//!
//! 与 TUI 走同一条链路：`App` 分组状态 → `points_for_subscription` 筛选 →
//! `SubscriptionSession::start` 重建真实订阅。覆盖：
//! - 应用分组后只有组内点位收到通知（组外模拟点位持续变化也不推送）；
//! - 组内勾选了服务器缺失的点位时给出缺失清单，其余点位订阅成功；
//! - 重建失败时旧订阅继续交付，范围选择可回滚到上次成功状态。

mod common;

use anyhow::{Context, Result};
use comm_opcua::client::{
    PointUpdate, SubscriptionOptions, SubscriptionSession, browse_objects, resolve_namespace,
};
use comm_tui::{runtime::points_for_subscription, state::App};
use common::{NOTIFICATION_TIMEOUT, TestServer, disconnect, free_port, wait_connectable};
use open62541::ua;
use std::{collections::HashSet, time::Duration};
use tokio::{sync::mpsc, task::LocalSet, time::timeout};

const NAMESPACE_URI: &str = "urn:dtsp:opcua:lab";

/// A/B 持续模拟变化（100ms），C 静态；分组只勾 A 时 B/C 不应再收到通知。
const GROUP_POINTS: &str = r#"[[objects]]
id = "Process"
browse_name = "Process"
display_name = "Group Process"

[[points]]
id = "A"
parent = "Process"
browse_name = "A"
display_name = "A"
data_type = "double"
initial_value = 1.0
access = "read_write"

[points.simulation]
enabled = true
interval_ms = 100
mode = "increment"
step = 0.1
min = 1.0
max = 100.0

[[points]]
id = "B"
parent = "Process"
browse_name = "B"
display_name = "B"
data_type = "double"
initial_value = 2.0
access = "read_write"

[points.simulation]
enabled = true
interval_ms = 100
mode = "increment"
step = 0.2
min = 2.0
max = 100.0

[[points]]
id = "C"
parent = "Process"
browse_name = "C"
display_name = "C"
data_type = "double"
initial_value = 3.0
access = "read_write"
"#;

/// 快速发布间隔，缩短测试等待。
fn fast_options() -> SubscriptionOptions {
    SubscriptionOptions {
        publishing_interval: Duration::from_millis(100),
        ..SubscriptionOptions::default()
    }
}

/// 收集一段时间内的全部更新（超时即认为窗口结束）。
async fn collect_updates(
    rx: &mut mpsc::UnboundedReceiver<PointUpdate>,
    window: Duration,
) -> Vec<PointUpdate> {
    let mut updates = Vec::new();
    let deadline = tokio::time::Instant::now() + window;
    loop {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            return updates;
        }
        match timeout(remaining, rx.recv()).await {
            Ok(Some(update)) => updates.push(update),
            _ => return updates,
        }
    }
}

/// 应用分组范围后：只有组内点位收到通知，监控项数与组内点数一致。
#[tokio::test]
async fn applying_group_scope_delivers_only_group_points() -> Result<()> {
    let port = free_port()?;
    let (endpoint, _server) = TestServer::start(port, GROUP_POINTS)?;
    let client = wait_connectable(&endpoint).await?;
    let ns = resolve_namespace(&client, NAMESPACE_URI).await?;
    let discovered = browse_objects(&client, ns).await?;
    let mut points: Vec<_> = discovered.into_iter().collect();
    points.sort_by(|a, b| a.0.cmp(&b.0));
    assert_eq!(points.len(), 3);

    let local = LocalSet::new();
    local
        .run_until(async {
            // 初始全量订阅（TUI 默认行为）。
            let (tx, mut rx) = mpsc::unbounded_channel();
            let full_subscription =
                SubscriptionSession::start(&client, &points, tx, fast_options()).await?;
            let initial = collect_updates(&mut rx, Duration::from_millis(500)).await;
            let seen: HashSet<&str> = initial.iter().map(|u| u.point_id.as_str()).collect();
            assert!(
                seen.contains("Process.A")
                    && seen.contains("Process.B")
                    && seen.contains("Process.C"),
                "全量订阅应收到三个点位的初始值，实际: {seen:?}"
            );

            // 建组只勾 A，走 TUI 同一条筛选路径。
            let mut app = App::new();
            let group = app.create_group("drive").context("建组失败")?;
            app.groups[group].points.insert("Process.A".into());
            let (target, missing) = points_for_subscription(&app, &points);
            assert!(missing.is_empty());
            assert_eq!(target.len(), 1);

            // 应用：重建订阅并替换通道（与 Command::ApplyGroups 相同顺序）。
            let (new_tx, mut new_rx) = mpsc::unbounded_channel();
            let subscription =
                SubscriptionSession::start(&client, &target, new_tx, fast_options()).await?;
            // 旧全量订阅 Drop 即删除监控项（与 TUI 替换顺序一致）。
            drop(full_subscription);
            drop(rx);
            app.capture_scope();
            assert_eq!(subscription.snapshot().monitored_items, 1);

            // B 每 100ms 都在变化，但组外点位不应再有任何通知。
            let updates = collect_updates(&mut new_rx, Duration::from_millis(1200)).await;
            assert!(!updates.is_empty(), "组内点位 A 应持续收到通知");
            assert!(
                updates.iter().all(|u| u.point_id == "Process.A"),
                "组外点位不应收到通知: {:?}",
                updates.iter().map(|u| &u.point_id).collect::<Vec<_>>()
            );

            drop(subscription);
            Ok::<_, anyhow::Error>(())
        })
        .await?;

    disconnect(client).await;
    Ok(())
}

/// 组内勾选了服务器上不存在的点位：缺失清单必须给出，其余点位订阅成功。
#[tokio::test]
async fn missing_group_points_are_reported_and_rest_subscribes() -> Result<()> {
    let port = free_port()?;
    let (endpoint, _server) = TestServer::start(port, GROUP_POINTS)?;
    let client = wait_connectable(&endpoint).await?;
    let ns = resolve_namespace(&client, NAMESPACE_URI).await?;
    let mut points: Vec<_> = browse_objects(&client, ns).await?.into_iter().collect();
    points.sort_by(|a, b| a.0.cmp(&b.0));

    let local = LocalSet::new();
    local
        .run_until(async {
            let mut app = App::new();
            let group = app.create_group("drive").context("建组失败")?;
            app.groups[group].points.insert("Process.A".into());
            app.groups[group].points.insert("Process.Gone".into());

            let (target, missing) = points_for_subscription(&app, &points);
            assert_eq!(missing, vec!["Process.Gone".to_owned()]);
            assert_eq!(target.len(), 1);

            let (tx, mut rx) = mpsc::unbounded_channel();
            let subscription =
                SubscriptionSession::start(&client, &target, tx, fast_options()).await?;
            let update = timeout(NOTIFICATION_TIMEOUT, rx.recv())
                .await
                .context("等待组内点位通知超时")?
                .context("订阅通道已关闭")?;
            assert_eq!(update.point_id, "Process.A");

            drop(subscription);
            Ok::<_, anyhow::Error>(())
        })
        .await?;

    disconnect(client).await;
    Ok(())
}

/// 重建失败：旧订阅继续交付，范围选择回滚到上次成功状态。
#[tokio::test]
async fn failed_rebuild_keeps_old_subscription_and_rolls_back_scope() -> Result<()> {
    let port = free_port()?;
    let (endpoint, _server) = TestServer::start(port, GROUP_POINTS)?;
    let client = wait_connectable(&endpoint).await?;
    let ns = resolve_namespace(&client, NAMESPACE_URI).await?;
    let mut points: Vec<_> = browse_objects(&client, ns).await?.into_iter().collect();
    points.sort_by(|a, b| a.0.cmp(&b.0));

    let local = LocalSet::new();
    local
        .run_until(async {
            // 成功应用分组 g1（只含 A），记录快照。
            let mut app = App::new();
            let g1 = app.create_group("g1").context("建组失败")?;
            app.groups[g1].points.insert("Process.A".into());
            let (target, _) = points_for_subscription(&app, &points);
            let (tx, mut rx) = mpsc::unbounded_channel();
            let subscription =
                SubscriptionSession::start(&client, &target, tx, fast_options()).await?;
            app.capture_scope();
            assert!(app.groups[g1].enabled);

            // 用户改选：停用 g1、新建 g2；g2 指向不存在的节点 → 重建必须失败。
            app.groups[g1].enabled = false;
            let g2 = app.create_group("g2").context("建组失败")?;
            app.groups[g2].points.insert("Process.Nope".into());
            let bad_target = vec![(
                "Process.Nope".to_owned(),
                ua::NodeId::string(ns, "Process.Nope"),
            )];
            let (bad_tx, _bad_rx) = mpsc::unbounded_channel();
            let rebuild =
                SubscriptionSession::start(&client, &bad_target, bad_tx, fast_options()).await;
            assert!(rebuild.is_err(), "未知节点重建应失败");

            // 回滚：g1 恢复启用、g2 停用，与实际订阅一致。
            app.restore_applied_scope();
            assert!(app.groups[g1].enabled);
            assert!(!app.groups[g2].enabled);
            assert_eq!(
                app.subscription_filter().unwrap(),
                vec!["Process.A".to_owned()]
            );

            // 旧订阅未被破坏：A 的模拟更新继续到达。
            let update = timeout(NOTIFICATION_TIMEOUT, rx.recv())
                .await
                .context("失败重建后旧订阅应继续交付")?
                .context("旧订阅通道已关闭")?;
            assert_eq!(update.point_id, "Process.A");

            drop(subscription);
            Ok::<_, anyhow::Error>(())
        })
        .await?;

    disconnect(client).await;
    Ok(())
}

/// 清空监听：空监控集合也能建立订阅，连接和通道保留，只是没有点位更新。
#[tokio::test]
async fn clearing_watch_keeps_empty_subscription_alive() -> Result<()> {
    let port = free_port()?;
    let (endpoint, _server) = TestServer::start(port, GROUP_POINTS)?;
    let client = wait_connectable(&endpoint).await?;
    let ns = resolve_namespace(&client, NAMESPACE_URI).await?;
    let mut points: Vec<_> = browse_objects(&client, ns).await?.into_iter().collect();
    points.sort_by(|a, b| a.0.cmp(&b.0));

    let local = LocalSet::new();
    local
        .run_until(async {
            let mut app = App::new();
            app.clear_watch();
            assert!(app.watch_empty);
            let (target, missing) = points_for_subscription(&app, &points);
            assert!(target.is_empty());
            assert!(missing.is_empty());

            let (tx, mut rx) = mpsc::unbounded_channel();
            let subscription =
                SubscriptionSession::start(&client, &target, tx, fast_options()).await?;
            assert_eq!(subscription.snapshot().monitored_items, 0);
            let updates = collect_updates(&mut rx, Duration::from_millis(400)).await;
            assert!(updates.is_empty(), "空监控集合不应有点位通知: {updates:?}");

            app.restore_all_points();
            assert!(app.subscription_filter().is_none());
            drop(subscription);
            Ok::<_, anyhow::Error>(())
        })
        .await?;

    disconnect(client).await;
    Ok(())
}
