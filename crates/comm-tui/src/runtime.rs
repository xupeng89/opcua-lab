use crate::{
    input::{Command, handle_key},
    state::{App, BrowseRoot, Device, DeviceSource, Entry, InputMode, LiveValue, PendingCall},
    terminal::TerminalGuard,
    tree::flatten,
    view::draw,
};
use anyhow::Result;
use comm_core::PointQuality;
use comm_opcua::{
    DiscoveryConfig, DiscoveryScanConfig,
    client::{
        ClientHandle, DEFAULT_CALL_TIMEOUT, DiagnosticError, EventOptions, EventSession,
        MAX_BROWSE_DEPTH, MethodCallError, MethodValues, NamespaceScope, NodeRef, PointUpdate,
        PreparedWrite, QueuedWrite, ReplayPolicy, ScanReport, ServerIdentity, StructSchema,
        SubscriptionCapabilities, SubscriptionCleanupReport, SubscriptionCommand,
        SubscriptionDiagnosticsSnapshot, SubscriptionOptions, SubscriptionSession,
        SubscriptionTotals, WriteFailureKind, WriteQueueOutcome, WriteTarget,
        browse_objects_scoped, browse_tree_scoped, call_method, classify_write_error,
        connect_with_discovery, discover_event_sources, flush_one, prepare_struct_field_write,
        prepare_typed_write, read_method_arguments, read_server_metrics, read_typed_value,
        read_typed_value_with_schema, read_values_with_schemas, resolve_namespaces, scan_lan,
        scan_target_cidr, snapshot_clock, unavailable_updates, write_prepared,
    },
    reliability::{ConnectionStateMachine, ReliabilitySettings, RetryPolicy},
    security::{SecurityFileWatcher, SecuritySettings},
};
use crossterm::event;
use std::{
    collections::HashMap,
    time::{Duration, SystemTime},
};
use tokio::sync::mpsc;

/// 会话绘制出口：单连接 TUI 直接画终端，多 Server Workspace 把快照发回主循环。
pub trait SessionUi {
    fn draw(&mut self, app: &App, endpoint: &str, role: &str) -> Result<()>;
}

/// 单连接 TUI 的终端实现。
pub struct TerminalUi<'a> {
    pub terminal: &'a mut TerminalGuard,
}

impl SessionUi for TerminalUi<'_> {
    fn draw(&mut self, app: &App, endpoint: &str, role: &str) -> Result<()> {
        self.terminal
            .terminal
            .draw(|frame| draw(frame, app, endpoint, role))?;
        Ok(())
    }
}

/// 周期性的模拟更新会刷屏 Events，只保留错误行和写入等有效日志。
pub fn is_noisy_server_log(line: &str) -> bool {
    // 数据源（模拟或正式采集）的周期更新会刷屏，只保留错误行和写入日志。
    line.starts_with("[Source:") && line.contains(", revision=")
}

/// 轮询服务端子进程日志；Client TUI 没有日志源时永远挂起。
async fn next_server_log(
    logs: &mut Option<&mut mpsc::UnboundedReceiver<String>>,
) -> Option<String> {
    match logs.as_mut() {
        Some(receiver) => receiver.recv().await,
        None => std::future::pending().await,
    }
}

/// 节点对应的结构 schema（来自 Browse 时读到的点位元数据）。
fn schema_for_node(app: &App, node_id: &NodeRef) -> Option<StructSchema> {
    app.entries
        .iter()
        .find(|entry| &entry.node_id == node_id)
        .and_then(|entry| entry.metadata.struct_schema.clone())
}

/// 订阅目标点位对应的结构 schema 表（键为订阅点位名）。
fn struct_schemas(app: &App, points: &[(String, NodeRef)]) -> HashMap<String, StructSchema> {
    let mut schemas = HashMap::new();
    for (name, node_id) in points {
        if let Some(schema) = schema_for_node(app, node_id) {
            schemas.insert(name.clone(), schema);
        }
    }
    schemas
}

/// 落一条点位更新；没有值的更新只降质量并记日志。
fn apply_point_update(app: &mut App, update: PointUpdate) {
    let no_value = update.value.is_none();
    let quality = update.quality;
    let point = update.point_id.clone();
    app.values.insert(
        update.point_id.clone(),
        crate::state::LiveValue::new(update.value, quality).with_source_time(update.source_time),
    );
    if no_value {
        app.log(format!("{point} has no value; quality={quality:?}"));
    }
}

/// 把本轮已到达的点位更新一次取完再回到绘制：循环每转一圈画一帧，
/// 万级点位下一次发布就是上万帧（多 Server 时每帧还要克隆整份 App）。
fn drain_point_updates(
    updates: &mut mpsc::Receiver<PointUpdate>,
    app: &mut App,
    first: PointUpdate,
) {
    apply_point_update(app, first);
    while let Ok(update) = updates.try_recv() {
        apply_point_update(app, update);
    }
}

/// 链路中断时的统一降级：已订阅点位全部置 Bad，并清空订阅统计。
///
/// 断线后服务端不再推送，不主动降级就会把断线前的 Good 值当实时值继续展示。
/// 把当前订阅诊断快照灌入 App，并同步订阅管理视图（含世代检测与选中行重定位）。
fn refresh_subscription_diagnostics(
    app: &mut App,
    subscription: &SubscriptionSession,
    session_generation: u64,
    server: &ServerIdentity,
) {
    let snapshot = subscription.diagnostics(
        session_generation,
        &server.endpoint,
        server.application_uri.clone(),
    );
    app.subscription = Some(subscription.snapshot());
    app.subscription_diagnostics = Some(snapshot);
    app.subscription_panel
        .sync_snapshot(app.subscription_diagnostics.as_ref());
}

/// 订阅创建失败时的诊断快照：保留 session_errors 供 TUI 订阅管理视图展示原因。
fn failed_subscription_snapshot(
    session_generation: u64,
    server: &ServerIdentity,
    message: String,
) -> SubscriptionDiagnosticsSnapshot {
    let (captured_at_mono_ms, captured_at_wall_rfc3339) = snapshot_clock();
    SubscriptionDiagnosticsSnapshot {
        session_generation,
        server_endpoint: server.endpoint.clone(),
        server_application_uri: server.application_uri.clone(),
        captured_at_mono_ms,
        captured_at_wall_rfc3339,
        capabilities: SubscriptionCapabilities::FULL,
        totals: SubscriptionTotals::default(),
        session_errors: vec![DiagnosticError::new(None, message)],
        subscriptions: Vec::new(),
    }
}

/// 记录一次订阅关闭的本地清理结果（满足 T7 清理不变量验收）。
fn log_subscription_cleanup(app: &mut App, report: SubscriptionCleanupReport) {
    if report.is_clean() {
        app.log(format!(
            "Subscription {} closed cleanly (0 monitored items, 0 active handles)",
            report.subscription_id
        ));
    } else {
        let message = format!(
            "Subscription {} cleanup incomplete: {} monitored item(s), {} active handle(s) remain",
            report.subscription_id,
            report.remaining_monitored_items,
            report.remaining_active_handles
        );
        app.log(message);
    }
}

/// 校验订阅命令的会话世代号；不匹配返回错误文本（调用方丢弃并记诊断日志）。
fn validate_subscription_command_generation(
    command: SubscriptionCommand,
    current_generation: u64,
) -> std::result::Result<SubscriptionCommand, String> {
    let requested = command.session_generation();
    if requested != current_generation {
        Err(format!(
            "Subscription command dropped: stale session generation {requested} (current {current_generation})"
        ))
    } else {
        Ok(command)
    }
}

/// 执行来自订阅管理面板的命令：先做世代/订阅 id 校验，再下发到当前会话。
async fn apply_subscription_command(
    app: &mut App,
    subscription: &mut SubscriptionSession,
    session_generation: u64,
    server: &ServerIdentity,
    command: SubscriptionCommand,
) {
    let command = match validate_subscription_command_generation(command, session_generation) {
        Ok(command) => command,
        Err(message) => {
            app.log(message.clone());
            app.subscription_panel.set_notice(message, true);
            return;
        }
    };
    let snapshot_generation = app
        .subscription_diagnostics
        .as_ref()
        .map(|snapshot| snapshot.session_generation);
    if snapshot_generation.is_some_and(|generation| generation != session_generation) {
        let message = format!(
            "Subscription command dropped: snapshot generation {snapshot_generation:?} != current {session_generation}"
        );
        app.log(message.clone());
        app.subscription_panel.set_notice(message, true);
        return;
    }
    let current_subscription_id = app
        .subscription_diagnostics
        .as_ref()
        .and_then(|snapshot| snapshot.subscriptions.first())
        .map(|subscription| subscription.subscription_id);
    if current_subscription_id != Some(command.subscription_id()) {
        let message = format!(
            "Subscription command dropped: stale subscription id {} (current {:?})",
            command.subscription_id(),
            current_subscription_id
        );
        app.log(message.clone());
        app.subscription_panel.set_notice(message, true);
        return;
    }

    let monitored_item_id = command.monitored_item_id();
    let outcome = match command {
        SubscriptionCommand::PauseItem { .. } => {
            subscription.set_item_paused(monitored_item_id, true).await
        }
        SubscriptionCommand::ResumeItem { .. } => {
            subscription.set_item_paused(monitored_item_id, false).await
        }
        SubscriptionCommand::RemoveItem { .. } => subscription.remove_item(monitored_item_id).await,
    };
    match outcome {
        Ok(()) => {
            let text = match command {
                SubscriptionCommand::PauseItem { .. } => {
                    format!("Monitored item {monitored_item_id} paused")
                }
                SubscriptionCommand::ResumeItem { .. } => {
                    format!("Monitored item {monitored_item_id} resumed")
                }
                SubscriptionCommand::RemoveItem { .. } => {
                    format!("Monitored item {monitored_item_id} removed")
                }
            };
            app.log(text.clone());
            app.subscription_panel.set_notice(text, false);
        }
        Err(error) => {
            let text = format!("Subscription command failed: {error:#}");
            app.log(text.clone());
            app.subscription_panel.set_notice(text, true);
        }
    }
    refresh_subscription_diagnostics(app, subscription, session_generation, server);
}

fn handle_disconnect(app: &mut App, points: &[(String, NodeRef)], reason: impl Into<String>) {
    let reason = reason.into();
    for update in unavailable_updates(points) {
        app.values.insert(
            update.point_id.clone(),
            LiveValue::new(update.value, update.quality).with_source_time(update.source_time),
        );
    }
    app.subscription = None;
    app.subscription_diagnostics = None;
    app.subscription_panel.sync_snapshot(None);
    app.log(format!("{reason}; subscribed points set to Bad"));
}

/// 按浏览根抓一棵树并扁平成展示条目；View 节点与普通对象走同一路径。
async fn browse_entries(
    client: &ClientHandle,
    scope: &NamespaceScope,
    root: &BrowseRoot,
) -> Result<Vec<Entry>> {
    let tree = browse_tree_scoped(
        client,
        root.node_id(scope.primary_index()),
        scope,
        MAX_BROWSE_DEPTH,
    )
    .await?;
    let mut entries = Vec::new();
    flatten(&tree, 0, scope.primary_index(), "", &mut entries);
    Ok(entries)
}

/// 按键触发的换根：超时也算失败，保持原树不动。
async fn browse_into(
    client: &ClientHandle,
    scope: &NamespaceScope,
    root: &BrowseRoot,
    timeout_duration: Duration,
) -> Result<Vec<Entry>> {
    tokio::time::timeout(timeout_duration, browse_entries(client, scope, root))
        .await
        .map_err(|_| anyhow::anyhow!("browse timeout after {timeout_duration:?}"))?
}

async fn connect(
    namespace_uris: &[String],
    namespace_aliases: &HashMap<String, String>,
    client: &ClientHandle,
    app: &mut App,
) -> Result<(Vec<(String, NodeRef)>, NamespaceScope)> {
    // 每次建连/重连都重新解析 NamespaceArray。
    let indices = resolve_namespaces(client, namespace_uris).await?;
    let scope = NamespaceScope::new(namespace_uris, &indices, namespace_aliases)?;
    let discovered = browse_objects_scoped(client, &scope).await?;
    // 起始根可配（默认 Objects，可设 Views 或某个 View 节点），订阅发现仍固定走 Objects。
    // 根节点在目标 Server 上不存在时退回 Objects，避免配置笔误导致会话反复重连。
    let root_entries = match browse_entries(client, &scope, &app.browse_root).await {
        Ok(entries) => entries,
        Err(error) => {
            if app.browse_root == BrowseRoot::Standard(85) {
                return Err(error);
            }
            app.log(format!(
                "Browse root {} failed: {error:#}; falling back to Objects",
                app.browse_root.label()
            ));
            app.browse_root = BrowseRoot::Standard(85);
            app.browse_root_history.clear();
            browse_entries(client, &scope, &app.browse_root).await?
        }
    };
    // Server TUI 的 F2 组 View / F3 单 View 都需要完整 Objects 树，不论起始根是什么。
    let objects_entries = if app.server_monitor && app.browse_root != BrowseRoot::Standard(85) {
        match browse_entries(client, &scope, &BrowseRoot::Standard(85)).await {
            Ok(entries) => entries,
            Err(error) => {
                app.log(format!(
                    "Browse Objects for server Views failed: {error:#}; view tree may be incomplete"
                ));
                root_entries.clone()
            }
        }
    } else {
        root_entries.clone()
    };
    app.values.clear();
    let mut points: Vec<(String, NodeRef)> = discovered.into_iter().collect();
    points.sort_by(|a, b| a.0.cmp(&b.0));
    // 换根后树内路径会变短，实时值要靠 NodeId 反查订阅路径。
    app.point_names = points
        .iter()
        .map(|(name, node_id)| (node_id.clone(), name.clone()))
        .collect();
    if app.server_monitor {
        app.objects_entries = objects_entries;
        app.browse_entries = app.objects_entries.clone();
        app.sync_active_server_view();
        app.rebuild_server_view_tree();
        if app.server_page == crate::state::ServerPage::Views {
            app.prepare_server_views_page();
        }
        app.view_scope_refresh_pending = false;
    } else {
        // 保留 Browse 全量树，分组视图切换/重连时从这里重建。
        app.browse_entries = root_entries.clone();
        app.entries = root_entries;
        app.rebuild_view();
        // 重连后节点下标可能整体变化，折叠状态不能跨连接保留。
        app.collapsed.clear();
        app.refresh_visible();
    }
    // 服务端暴露 StaleAfterMs 的点位按逐点阈值展示陈旧；未暴露的点位回退客户端全局阈值。
    app.refresh_point_freshness();
    app.log(format!(
        "Discovered {} points, namespace {}",
        points.len(),
        scope.primary_index()
    ));

    Ok((points, scope))
}

/// 读取本仓库 Server 暴露的会话数节点；外部 Server 没有该节点时返回 None。
async fn read_session_count(
    client: &ClientHandle,
    node: &NodeRef,
    timeout_duration: Duration,
) -> Option<usize> {
    let value = tokio::time::timeout(timeout_duration, read_typed_value(client, node))
        .await
        .ok()?
        .ok()?;
    value.parse().ok()
}

/// 尝试补发队首的待写项；每个会话周期最多补一条，避免积压时长时间占用心跳循环。
async fn flush_queued_write(
    client: &ClientHandle,
    app: &mut App,
    server: &ServerIdentity,
    scope: &NamespaceScope,
    timeout: Duration,
) {
    if app.write_queue.is_empty() {
        return;
    }
    let Some(outcome) = flush_one(client, &mut app.write_queue, server, scope, timeout).await
    else {
        return;
    };
    match outcome {
        WriteQueueOutcome::Wrote { label } => {
            app.write_queue_blocked = false;
            app.log(format!("Queued write applied: {label}"));
        }
        WriteQueueOutcome::Dropped {
            label,
            state,
            reason,
        } => {
            app.write_queue_blocked = false;
            app.log(format!("Queued write dropped ({state}): {label}: {reason}"));
        }
        WriteQueueOutcome::Blocked {
            label,
            state,
            reason,
        } => {
            if !app.write_queue_blocked {
                app.write_queue_blocked = true;
                app.log(format!("Queued write waiting ({state}): {label}: {reason}"));
            }
        }
    }
    // 补发成功/丢弃/状态变更都可能改变队列快照，立即落盘以支持进程重启恢复。
    app.persist_write_queue();
}

/// 当前会话的 Server 身份与命名空间作用域：用于构造可重解析的队列目标身份。
struct WriteSessionContext<'a> {
    server: &'a ServerIdentity,
    scope: &'a NamespaceScope,
}

/// 写入日志标签与业务点位路径。
struct WriteRequest<'a> {
    point_path: &'a str,
    target: &'a str,
    value: &'a str,
    replay_policy: ReplayPolicy,
}

/// 提交已预检的写入（整值或结构字段）：成功记日志；Retryable 且声明幂等时进重连队列；
/// 非幂等、Unknown、Rejected 均不重放，与整值写入同一失败分类语义。
async fn commit_prepared_write(
    app: &mut App,
    client: &ClientHandle,
    timeout: Duration,
    context: &WriteSessionContext<'_>,
    request: WriteRequest<'_>,
    prepared: PreparedWrite,
) {
    let label = format!("{} = {}", request.target, request.value);
    match tokio::time::timeout(timeout, write_prepared(client, &prepared)).await {
        Ok(Ok(())) => app.log(format!("Write requested: {label}")),
        Ok(Err(error)) => match classify_write_error(&error) {
            WriteFailureKind::Retryable => {
                if !request.replay_policy.allows_replay() {
                    app.log(format!(
                        "Write {} is non-idempotent; not queued for replay: {error:#}",
                        request.target
                    ));
                    return;
                }
                let Some(namespace_uri) =
                    context.scope.uri_of(prepared.node_id().namespace_index())
                else {
                    app.log(format!(
                        "Write {} cannot be queued: namespace index {} is not declared; dropped: {error:#}",
                        request.target,
                        prepared.node_id().namespace_index()
                    ));
                    return;
                };
                let point_path = context.scope.strip_alias_prefix(request.point_path);
                let target = match WriteTarget::from_node_id(
                    prepared.node_id(),
                    namespace_uri,
                    Some(point_path.to_owned()),
                ) {
                    Ok(target) => target,
                    Err(target_error) => {
                        app.log(format!(
                            "Write {} cannot be queued ({target_error:#}); dropped: {error:#}",
                            request.target
                        ));
                        return;
                    }
                };
                let item = QueuedWrite::new(
                    label,
                    prepared,
                    target,
                    context.server.clone(),
                    format!("{error:#}"),
                    SystemTime::now(),
                )
                .with_replay_policy(request.replay_policy);
                if app.write_queue.push(item) {
                    app.log(format!(
                        "Write {} queued for retry after reconnect: {error:#}",
                        request.target
                    ));
                    app.persist_write_queue();
                } else {
                    app.log(format!(
                        "Write {} failed and queue is full ({}); dropped: {error:#}",
                        request.target,
                        app.write_queue.capacity()
                    ));
                }
            }
            WriteFailureKind::Unknown => app.log(format!(
                "Write {} result unknown; not retried: {error:#}",
                request.target
            )),
            WriteFailureKind::Rejected => app.log(format!(
                "Write {} rejected/failed: {error:#}",
                request.target
            )),
        },
        Err(_) => app.log(format!(
            "Write {} timed out; result may be unknown, not retried",
            request.target
        )),
    }
}

// 参数虽多，但每个都直接参与单次会话循环（连接描述 / UI 状态 / 输入 / 状态机），
// 只有一个调用点，再拆参数结构体会是无收益的间接层。
#[allow(clippy::too_many_arguments)]
async fn session<U: SessionUi>(
    endpoint: &str,
    server: &ServerIdentity,
    session_generation: u64,
    namespace_uris: &[String],
    namespace_aliases: &HashMap<String, String>,
    role: &str,
    client: &ClientHandle,
    app: &mut App,
    keys: &mut mpsc::UnboundedReceiver<event::KeyEvent>,
    ui: &mut U,
    connection: &mut ConnectionStateMachine,
    subscription_options: &mut SubscriptionOptions,
    event_options: EventOptions,
    settings: ReliabilitySettings,
    security: &SecuritySettings,
    server_logs: &mut Option<&mut mpsc::UnboundedReceiver<String>>,
    quit: &mut mpsc::UnboundedReceiver<()>,
    scan: Option<&DiscoveryScanConfig>,
    mdns: Option<&comm_opcua::mdns::MdnsConfig>,
    lds: Option<&comm_opcua::lds::LdsConfig>,
    discovery_tx: &mpsc::UnboundedSender<DiscoveryOutcome>,
    discovery_rx: &mut mpsc::UnboundedReceiver<DiscoveryOutcome>,
) -> Result<()> {
    let (points, scope) = connect(namespace_uris, namespace_aliases, client, app).await?;
    let write_context = WriteSessionContext {
        server,
        scope: &scope,
    };
    let ns = scope.primary_index();
    app.connected = true;
    app.status = "Connected".into();
    app.sample_process();

    let mut security_watcher = SecurityFileWatcher::new(security);
    app.write_queue_blocked = false;
    if !app.write_queue.is_empty() {
        app.log(format!(
            "{} queued write(s) pending; will retry after subscription",
            app.write_queue.len()
        ));
    }
    let session_count_node = NodeRef::string(ns, comm_opcua::SESSION_COUNT_NODE_ID);
    app.client_sessions =
        read_session_count(client, &session_count_node, settings.heartbeat_timeout).await;
    if app.server_monitor {
        app.server_metrics = read_server_metrics(client, ns, settings.heartbeat_timeout).await;
    }

    let (tx, mut updates) = mpsc::channel::<PointUpdate>(comm_opcua::POINT_UPDATE_CHANNEL_CAPACITY);
    // 创建订阅/监控项失败直接返回 Err，由外层按断线处理（退避重连）。
    // Drop 时自动取消全部监控项任务并删除订阅，重连不会遗留旧任务。
    // 分组选择在会话内保留：重连后仍按当前范围重建订阅。
    let (subscribed_points, missing) = points_for_subscription(app, &points);
    log_missing_points(app, &missing);
    let mut subscription = match SubscriptionSession::start_with_schemas(
        client,
        &subscribed_points,
        tx,
        *subscription_options,
        struct_schemas(app, &subscribed_points),
    )
    .await
    {
        Ok(subscription) => subscription,
        Err(error) => {
            let message = format!("Subscription creation failed: {error:#}");
            app.subscription_diagnostics = Some(failed_subscription_snapshot(
                session_generation,
                server,
                message.clone(),
            ));
            app.subscription_panel
                .sync_snapshot(app.subscription_diagnostics.as_ref());
            app.log(message);
            return Err(error);
        }
    };
    refresh_subscription_diagnostics(app, &subscription, session_generation, server);
    app.scope_actual = (!app.subscribe_all).then_some(subscribed_points.len());
    app.capture_scope();
    app.applied_view = app.active_view.clone();

    // 事件源从当前 Browse 树的对象节点里按 EventNotifier 发现；外部 Server 不提供
    // 可订阅事件时保持空列表，事件通道继续存在，界面显示等待状态而不是反复重连。
    let event_candidates: Vec<_> = app
        .browse_entries
        .iter()
        .filter(|entry| entry.data_type == "Object")
        .map(|entry| entry.node_id.clone())
        .take(256)
        .collect();
    let event_sources = tokio::time::timeout(
        settings.heartbeat_timeout,
        discover_event_sources(client, &event_candidates),
    )
    .await
    .unwrap_or_default();
    app.log(format!(
        "Event source discovery: {} candidate(s), {} subscribed source(s)",
        event_candidates.len(),
        event_sources.len()
    ));
    let (event_tx, mut events) = mpsc::unbounded_channel();
    let mut event_sessions = Vec::new();
    for source in &event_sources {
        match EventSession::start(client, source, event_tx.clone(), event_options.clone()).await {
            Ok(session) => event_sessions.push(session),
            Err(error) => app.log(format!(
                "Event subscription for {source:?} failed: {error:#}"
            )),
        }
    }
    if event_sessions.is_empty() {
        app.log("No event source available; Events panel waits for EventNotifier nodes");
    } else {
        app.log(format!(
            "Event subscription active on {} source(s)",
            event_sessions.len()
        ));
    }

    let mut heartbeat = tokio::time::interval(settings.heartbeat_interval);
    // 固定节拍补发队列；用 interval 而不是每轮新建 sleep，避免高频订阅刷新饿死补发。
    let mut write_flush = tokio::time::interval(Duration::from_secs(1));
    write_flush.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut process_sample = tokio::time::interval(Duration::from_secs(1));
    process_sample.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    // interval ticks immediately on its first poll; skip that synthetic first tick.
    heartbeat.tick().await;

    // 项目文件里没有已保存服务器时自动探测一次，避免每次启动都要手按 `d`；
    // 已恢复列表则交给用户按需刷新，避免对局域网反复发扫描流量。
    if app.devices.is_empty()
        && let Some(config) = scan
    {
        start_scan(app, config, discovery_tx);
    }
    let mut failures = 0u32;

    let outcome: Result<()> = 'session: loop {
        app.refresh_points_config_if_changed();
        if app.server_monitor && app.view_scope_refresh_pending {
            app.view_scope_refresh_pending = false;
            apply_server_view_scope(
                client,
                app,
                &points,
                &mut subscription,
                &mut updates,
                *subscription_options,
                session_generation,
                server,
            )
            .await;
        }
        ui.draw(app, endpoint, role)?;
        tokio::select! {
            discovery = discovery_rx.recv() => apply_discovery(app, discovery),
            _ = quit.recv() => {
                // 窗口关闭/进程被终止：先返回，外层会执行 CloseSession。
                app.quit = true;
                break 'session Ok(());
            }
            key = keys.recv() => {
                let Some(key) = key else {
                    app.quit = true;
                    break 'session Ok(());
                };

                if let Some(command) = handle_key(app, key) {
                    match command {
                        Command::Read(name, id) => {
                            let schema = schema_for_node(app, &id);
                            match tokio::time::timeout(
                                settings.heartbeat_timeout,
                                read_typed_value_with_schema(client, &id, schema.as_ref()),
                            )
                            .await
                            {
                                Ok(Ok(value)) => {
                                    app.values.insert(
                                        name.clone(),
                                        crate::state::LiveValue::new(
                                            Some(value.clone()),
                                            PointQuality::Good,
                                        ),
                                    );
                                    app.log(format!("Read {name} = {value}"));
                                }
                                Ok(Err(error)) => app.log(format!("Read {name} failed: {error:#}")),
                                Err(_) => app.log(format!("Read {name} timed out")),
                            }
                        }
                        Command::ReadVisible(points) => {
                            let ids = points.iter().map(|(_, id)| id.clone()).collect::<Vec<_>>();
                            let schemas = ids
                                .iter()
                                .map(|id| schema_for_node(app, id))
                                .collect::<Vec<_>>();
                            match tokio::time::timeout(
                                settings.heartbeat_timeout,
                                read_values_with_schemas(client, &ids, &schemas),
                            )
                            .await
                            {
                                Ok(Ok(items)) => {
                                    let mut good = 0;
                                    let mut bad = 0;
                                    for item in items {
                                        for (name, id) in &points {
                                            if id != &item.node_id {
                                                continue;
                                            }
                                            app.values.insert(
                                                name.clone(),
                                                crate::state::LiveValue::new(item.value.clone(), item.quality),
                                            );
                                            if item.quality == PointQuality::Good {
                                                good += 1;
                                            } else {
                                                bad += 1;
                                            }
                                        }
                                    }
                                    app.log(format!(
                                        "Batch read {} points: {good} good, {bad} bad",
                                        points.len()
                                    ));
                                }
                                Ok(Err(error)) => app.log(format!("Batch read failed: {error:#}")),
                                Err(_) => app.log("Batch read timed out"),
                            }
                        }
                        Command::CyclePublishInterval => {
                            let previous = *subscription_options;
                            let next = next_publish_interval(previous.publishing_interval);
                            let (target, missing) = points_for_subscription(app, &points);
                            log_missing_points(app, &missing);
                            if target.is_empty() {
                                app.log("Publishing interval unchanged: no points in current scope");
                            } else {
                                subscription_options.publishing_interval = next;
                                let (new_tx, new_rx) = mpsc::channel::<PointUpdate>(comm_opcua::POINT_UPDATE_CHANNEL_CAPACITY);
                                match SubscriptionSession::start_with_schemas(
                                    client,
                                    &target,
                                    new_tx,
                                    *subscription_options,
                                    struct_schemas(app, &target),
                                )
                                .await
                                {
                                    Ok(new_subscription) => {
                                        let old = std::mem::replace(&mut subscription, new_subscription);
                                        let cleanup = old.shutdown().await;
                                        log_subscription_cleanup(app, cleanup);
                                        updates = new_rx;
                                        refresh_subscription_diagnostics(
                                            app,
                                            &subscription,
                                            session_generation,
                                            server,
                                        );
                                        app.log(format!(
                                            "Publishing interval: {}ms (subscription rebuilt)",
                                            next.as_millis()
                                        ));
                                    }
                                    Err(error) => {
                                        *subscription_options = previous;
                                        app.log(format!(
                                            "Publishing interval change failed: {error:#}; kept {}ms",
                                            previous.publishing_interval.as_millis()
                                        ));
                                    }
                                }
                            }
                        }
                        Command::Scan => {
                            if app.scan_running {
                                app.log("LAN scan already running");
                            } else if let Some(config) = scan {
                                start_scan(app, config, discovery_tx);
                            } else {
                                app.log("Discovery scan disabled: set discovery.scan.enabled = true");
                            }
                        }
                        Command::Mdns => {
                            if app.mdns_running {
                                app.log("mDNS browse already running");
                            } else if let Some(config) = mdns {
                                start_mdns(app, config, settings.heartbeat_timeout, discovery_tx);
                            } else {
                                app.log("mDNS disabled: set discovery.mdns.enabled = true");
                            }
                        }
                        Command::Lds => {
                            if app.lds_running {
                                app.log("LDS query already running");
                            } else if let Some(config) = lds {
                                start_lds(app, config, settings.heartbeat_timeout, discovery_tx);
                            } else {
                                app.log("LDS disabled: set discovery.lds.enabled = true");
                            }
                        }
                        Command::ApplyGroups => {
                            let (target, missing) = points_for_subscription(app, &points);
                            log_missing_points(app, &missing);
                            let (new_tx, new_rx) = mpsc::channel::<PointUpdate>(comm_opcua::POINT_UPDATE_CHANNEL_CAPACITY);
                            match SubscriptionSession::start_with_schemas(
                                client,
                                &target,
                                new_tx,
                                *subscription_options,
                                struct_schemas(app, &target),
                            )
                            .await
                            {
                                Ok(new_subscription) => {
                                    // 旧订阅显式标记 Closing/Closed 并删除监控项；随后替换事件通道。
                                    let old = std::mem::replace(&mut subscription, new_subscription);
                                    let cleanup = old.shutdown().await;
                                    log_subscription_cleanup(app, cleanup);
                                    updates = new_rx;
                                    refresh_subscription_diagnostics(
                                        app,
                                        &subscription,
                                        session_generation,
                                        server,
                                    );
                                    let subscribed: std::collections::HashSet<&str> =
                                        target.iter().map(|(name, _)| name.as_str()).collect();
                                    app.values.retain(|name, _| subscribed.contains(name.as_str()));
                                    app.scope_actual = (!app.subscribe_all).then_some(target.len());
                                    app.capture_scope();
                                    // 订阅重建成功后再切节点树，失败时保持原视图。
                                    app.show_scope_view();
                                    app.log(format!(
                                        "Subscription applied: {} point(s) [{}]",
                                        target.len(),
                                        app.group_summary()
                                    ));
                                }
                                Err(error) => {
                                    // 回滚范围选择，保持界面显示与实际订阅一致。
                                    app.restore_applied_scope();
                                    app.log(format!(
                                        "Subscription rebuild failed: {error:#}; scope reverted to last applied [{}]",
                                        app.group_summary()
                                    ));
                                }
                            }
                        }
                        Command::ApplyServerViewScope => {
                            apply_server_view_scope(
                                client,
                                app,
                                &points,
                                &mut subscription,
                                &mut updates,
                                *subscription_options,
                                session_generation,
                                server,
                            )
                            .await;
                        }
                        Command::Subscription(command) => {
                            apply_subscription_command(
                                app,
                                &mut subscription,
                                session_generation,
                                server,
                                command,
                            )
                            .await;
                        }
                        Command::Switch(endpoint) => {
                            app.log(format!("Switch to discovered server: {endpoint}"));
                            // 再次收起面板（设备列表保留），避免非按键路径留下残影。
                            app.discovery_summary = None;
                            app.scan_error = None;
                            app.discovery_dismissed = true;
                            app.discovery_focus = false;
                            app.switch_endpoint = Some(endpoint);
                            // 返回外层：断开当前会话，下一轮按新端点重连。
                            break 'session Ok(());
                        }
                        Command::PrepareCall { name, object_id, method_id } => {
                            match read_method_arguments(client, &method_id).await {
                                Ok(arguments) => {
                                    let signature = arguments
                                        .iter()
                                        .map(|argument| {
                                            format!(
                                                "{}:{}",
                                                argument.name,
                                                argument.data_type.data_type_name()
                                            )
                                        })
                                        .collect::<Vec<_>>()
                                        .join(", ");
                                    let has_arguments = !arguments.is_empty();
                                    app.pending_call = Some(PendingCall {
                                        name: name.clone(),
                                        object_id,
                                        method_id,
                                        arguments,
                                        values: MethodValues::default(),
                                    });
                                    if has_arguments {
                                        app.input = Some(InputMode::MethodArgs(String::new()));
                                        app.log(format!(
                                            "Method {name} inputs [{signature}]: type comma-separated values, Enter to continue"
                                        ));
                                    } else {
                                        app.log(format!("Method {name} has no inputs; press y to call"));
                                    }
                                }
                                Err(error) => app.log(format!(
                                    "Read method {name} signature failed: {error:#}"
                                )),
                            }
                        }
                        Command::Call { name, object_id, method_id, arguments } => {
                            let rendered = arguments.text();
                            match call_method(
                                client,
                                &object_id,
                                &method_id,
                                &arguments,
                                DEFAULT_CALL_TIMEOUT,
                            )
                            .await
                            {
                                Ok(outputs) => {
                                    if outputs.is_empty() {
                                        app.log(format!("Method {name}({rendered}) accepted"));
                                    } else {
                                        app.log(format!(
                                            "Method {name}({rendered}) accepted -> {}",
                                            outputs.text()
                                        ));
                                    }
                                }
                                Err(MethodCallError::Timeout { timeout }) => app.log(format!(
                                    "Method {name} timed out after {timeout:?}; result may be unknown (not retried)"
                                )),
                                Err(MethodCallError::Rejected {
                                    status_code,
                                    status_name,
                                    failure,
                                }) => app.log(format!(
                                    "Method {name} rejected: {failure:?} ({status_name} / 0x{status_code:08X})"
                                )),
                                Err(MethodCallError::Protocol { message }) => {
                                    app.log(format!("Method {name} protocol error: {message}"))
                                }
                            }
                        }
                        Command::Write(name, id, value) => {
                            // 先解析并预检；解析失败说明节点/类型/权限有问题，不能进重连队列。
                            let prepared = match tokio::time::timeout(
                                settings.heartbeat_timeout,
                                prepare_typed_write(client, &id, &value),
                            )
                            .await
                            {
                                Ok(Ok(prepared)) => Some(prepared),
                                Ok(Err(error)) => {
                                    app.log(format!("Write {name} rejected/failed: {error:#}"));
                                    None
                                }
                                Err(_) => {
                                    app.log(format!(
                                        "Write {name} preparation timed out; not queued"
                                    ));
                                    None
                                }
                            };

                            let Some(prepared) = prepared else {
                                continue;
                            };
                            commit_prepared_write(
                                app,
                                client,
                                settings.heartbeat_timeout,
                                &write_context,
                                WriteRequest {
                                    point_path: &name,
                                    target: &name,
                                    value: &value,
                                    replay_policy: ReplayPolicy::Idempotent,
                                },
                                prepared,
                            )
                            .await;
                        }
                        Command::WriteStructField(name, id, field, value) => {
                            // 结构点位按字段写：预检阶段读整值并合并单字段（读-改-写）。
                            let target = format!("{name}.{field}");
                            let prepared = match tokio::time::timeout(
                                settings.heartbeat_timeout,
                                prepare_struct_field_write(client, &id, &field, &value),
                            )
                            .await
                            {
                                Ok(Ok(prepared)) => Some(prepared),
                                Ok(Err(error)) => {
                                    app.log(format!("Write {target} rejected/failed: {error:#}"));
                                    None
                                }
                                Err(_) => {
                                    app.log(format!(
                                        "Write {target} preparation timed out; not queued"
                                    ));
                                    None
                                }
                            };

                            let Some(prepared) = prepared else {
                                continue;
                            };
                            commit_prepared_write(
                                app,
                                client,
                                settings.heartbeat_timeout,
                                &write_context,
                                WriteRequest {
                                    point_path: &name,
                                    target: &target,
                                    value: &value,
                                    // 结构字段写入是先读整值再合并的读-改-写，重放可能覆盖并发修改。
                                    replay_policy: ReplayPolicy::NonIdempotent,
                                },
                                prepared,
                            )
                            .await;
                        }
                        Command::BrowseRoot(root) => {
                            let label = root.label();
                            match browse_into(client, &scope, &root, settings.heartbeat_timeout).await {
                                Ok(entries) => {
                                    let count = entries.len();
                                    app.push_browse_root(root, entries);
                                    app.log(format!("Browse root: {label} ({count} node(s))"));
                                }
                                Err(error) => app.log(format!(
                                    "Browse root {label} failed: {error:#}; staying on {}",
                                    app.browse_root.label()
                                )),
                            }
                        }
                        Command::BrowseRootBack => {
                            // 先取栈顶再浏览：失败时保留历史，避免回退路径被吃掉。
                            match app.browse_root_history.last().cloned() {
                                Some(previous) => {
                                    let label = previous.label();
                                    match browse_into(client, &scope, &previous, settings.heartbeat_timeout).await {
                                        Ok(entries) => {
                                            app.browse_root_history.pop();
                                            let count = entries.len();
                                            app.replace_browse_root(previous, entries);
                                            app.log(format!("Browse root back: {label} ({count} node(s))"));
                                        }
                                        Err(error) => app.log(format!(
                                            "Browse root back to {label} failed: {error:#}; staying on {}",
                                            app.browse_root.label()
                                        )),
                                    }
                                }
                                None => app.log("No previous browse root"),
                            }
                        }
                    }
                }
                if app.quit {
                    break 'session Ok(());
                }
            }
            line = next_server_log(&mut *server_logs) => {
                if let Some(line) = line {
                    app.log(format!("[server] {line}"));
                }
            }
            ended = async {
                // 空订阅（没有监控项）时 JoinSet 立即返回 None，不能当成断线；
                // 挂起等待后续重新选择分组。
                if subscription.snapshot().monitored_items == 0 {
                    std::future::pending::<()>().await;
                    unreachable!()
                }
                subscription.join_next().await
            } => {
                handle_disconnect(app, &points, format!("monitor task ended: {ended:?}"));
                break 'session Err(anyhow::anyhow!("monitor task ended: {ended:?}"));
            }
            update = updates.recv() => {
                match update {
                    Some(update) => drain_point_updates(&mut updates, app, update),
                    None => {
                        handle_disconnect(app, &points, "subscription event channel closed");
                        break 'session Err(anyhow::anyhow!("Subscription event channel closed"));
                    }
                }
            }
            event = events.recv() => {
                if let Some(event) = event {
                    app.push_event(event);
                    // 同一轮发布里的事件一次取完，避免事件风暴下"一条事件画一帧"。
                    while let Ok(event) = events.try_recv() {
                        app.push_event(event);
                    }
                }
            }
            _ = heartbeat.tick() => {
                let probe = tokio::time::timeout(
                    settings.heartbeat_timeout,
                    client.probe_server_state(),
                ).await;

                match probe {
                    Ok(Ok(_)) => {
                        if failures > 0 {
                            connection.probe_succeeded();
                            app.status = "Connected (recovered)".into();
                            app.log("Heartbeat recovered");
                        }
                        failures = 0;
                    }
                    Ok(Err(error)) => {
                        failures = failures.saturating_add(1);
                        connection.probe_failed(format!("heartbeat read failed: {error}"));
                        app.status = format!("Degraded ({failures}/{})", settings.max_heartbeat_failures);
                        app.log(format!("Heartbeat read failed ({failures}/{}): {error}", settings.max_heartbeat_failures));
                    }
                    Err(_) => {
                        failures = failures.saturating_add(1);
                        connection.probe_failed("heartbeat timeout");
                        app.status = format!("Degraded ({failures}/{})", settings.max_heartbeat_failures);
                        app.log(format!("Heartbeat timeout ({failures}/{})", settings.max_heartbeat_failures));
                    }
                }

                if failures >= settings.max_heartbeat_failures {
                    handle_disconnect(
                        app,
                        &points,
                        format!("heartbeat failed {failures} times in a row"),
                    );
                    break 'session Err(anyhow::anyhow!(
                        "Heartbeat lost after {failures} consecutive failures"
                    ));
                }

                if let Some(count) =
                    read_session_count(client, &session_count_node, settings.heartbeat_timeout)
                        .await
                {
                    // 计数含本端监控连接：变化时写一行日志，否则 server TUI 里除头部
                    // 一个数字外看不出有外部客户端接入。
                    if app.client_sessions != Some(count) {
                        app.log(format!(
                            "Sessions: {count} total, {} other client(s)",
                            count.saturating_sub(1)
                        ));
                    }
                    app.client_sessions = Some(count);
                }
                if app.server_monitor
                    && let Some(metrics) =
                        read_server_metrics(client, ns, settings.heartbeat_timeout).await
                {
                    app.server_metrics = Some(metrics);
                }
                // 订阅统计随心跳刷新即可；再高的刷新率对排障没有增益。
                refresh_subscription_diagnostics(app, &subscription, session_generation, server);
            }
            _ = tokio::time::sleep(Duration::from_millis(500)) => {
                if security_watcher.changed(security) {
                    app.log("Security files changed; reconnecting");
                    break 'session Err(anyhow::anyhow!(
                        "客户端安全文件已变更，重连以重新加载证书与信任目录"
                    ));
                }
            }
            _ = write_flush.tick() => {
                flush_queued_write(client, app, server, &scope, settings.heartbeat_timeout).await;
            }
            _ = process_sample.tick() => {
                app.sample_process();
            }
        }
    };

    // 先删除事件订阅与数据订阅，再标记 Closing/Closed 并校验监控项与活跃句柄归零。
    for event_session in event_sessions {
        if let Err(error) = event_session.shutdown().await {
            app.log(format!("Event subscription cleanup failed: {error:#}"));
        }
    }
    let cleanup = subscription.shutdown().await;
    log_subscription_cleanup(app, cleanup);
    app.subscription = None;
    app.subscription_diagnostics = None;
    app.subscription_panel.sync_snapshot(None);
    outcome
}

// 与 session 相同：参数由调用方直接提供，无中间结构体收益。
#[allow(clippy::too_many_arguments)]
/// 扫描结果转成设备条目：分组用首选端点的安全策略名，作为「设备类型」。
fn devices_from_report(report: &ScanReport) -> Vec<Device> {
    report
        .servers
        .iter()
        .map(|server| {
            let group = server
                .endpoints
                .first()
                .map(|endpoint| endpoint.policy_label())
                .unwrap_or_else(|| "Unknown".to_owned());
            Device {
                group,
                endpoint: server.endpoint.clone(),
                detail: server.summary(),
                source: DeviceSource::Scan,
            }
        })
        .collect()
}

/// mDNS 结果转设备条目：按安全策略分组，已存在的端点跳过（避免与 LAN 扫描重复）。
fn devices_from_mdns(report: &comm_opcua::mdns::MdnsReport) -> Vec<Device> {
    report
        .devices
        .iter()
        .map(|device| Device {
            group: device.policy_label(),
            endpoint: device.endpoint.clone(),
            detail: format!("mDNS · {}", device.instance),
            source: DeviceSource::Mdns,
        })
        .collect()
}

/// LDS 结果转设备条目：按安全策略分组，端点重复由合并层跳过。
fn devices_from_lds(report: &comm_opcua::lds::LdsReport) -> Vec<Device> {
    report
        .devices
        .iter()
        .map(|device| Device {
            group: device.policy_label(),
            endpoint: device.endpoint.clone(),
            detail: device.summary(),
            source: DeviceSource::Lds,
        })
        .collect()
}

/// 扫描后台任务回传的结果：失败也带可读原因，直接进日志。
/// 发现结果：局域网探测或 mDNS 浏览，共用一条通道回主循环。
enum DiscoveryOutcome {
    Lan(std::result::Result<ScanReport, String>),
    Mdns(std::result::Result<comm_opcua::mdns::MdnsReport, String>),
    Lds(std::result::Result<comm_opcua::lds::LdsReport, String>),
}

/// 把一次扫描结果落到状态与日志；session 与重连等待期共用。
fn apply_discovery(app: &mut App, outcome: Option<DiscoveryOutcome>) {
    // 两种发现任务并行时各清各的进行中标志，不能互相踩掉。
    match &outcome {
        Some(DiscoveryOutcome::Lan(_)) => app.scan_running = false,
        Some(DiscoveryOutcome::Mdns(_)) => app.mdns_running = false,
        Some(DiscoveryOutcome::Lds(_)) => app.lds_running = false,
        None => {}
    }
    match outcome {
        Some(DiscoveryOutcome::Lan(Ok(report))) => {
            app.scan_error = None;
            app.log(report.summary());
            for server in &report.servers {
                app.log(format!("  {}", server.summary()));
            }
            // 只替换上一次扫描条目：手动添加与 mDNS/LDS 发现的结果保留。
            // 新扫描结果也按端点去重，否则同一台设备会以 Scan/mDNS 两个标签各出现一次。
            app.devices
                .retain(|device| device.source != DeviceSource::Scan);
            for device in devices_from_report(&report) {
                if !app
                    .devices
                    .iter()
                    .any(|existing| existing.endpoint == device.endpoint)
                {
                    app.devices.push(device);
                }
            }
            app.discovery_summary = Some(report.summary());
            finish_discovery(app);
        }
        Some(DiscoveryOutcome::Mdns(Ok(report))) => {
            app.scan_error = None;
            app.log(report.summary());
            for device in &report.devices {
                app.log(format!("  [mDNS] {}", device.summary()));
            }
            // mDNS 重扫只替换上一轮 mDNS 条目；同端点已有 LAN/手动条目时跳过。
            app.devices
                .retain(|device| device.source != DeviceSource::Mdns);
            for device in devices_from_mdns(&report) {
                if !app
                    .devices
                    .iter()
                    .any(|existing| existing.endpoint == device.endpoint)
                {
                    app.devices.push(device);
                }
            }
            app.discovery_summary = Some(report.summary());
            finish_discovery(app);
        }
        Some(DiscoveryOutcome::Lds(Ok(report))) => {
            app.scan_error = None;
            app.log(report.summary());
            for device in &report.devices {
                app.log(format!("  [LDS] {}", device.summary()));
            }
            // LDS 重查只替换上一轮 LDS 条目；同端点已有其他来源条目时跳过。
            app.devices
                .retain(|device| device.source != DeviceSource::Lds);
            for device in devices_from_lds(&report) {
                if !app
                    .devices
                    .iter()
                    .any(|existing| existing.endpoint == device.endpoint)
                {
                    app.devices.push(device);
                }
            }
            app.discovery_summary = Some(report.summary());
            finish_discovery(app);
        }
        Some(DiscoveryOutcome::Lds(Err(error))) => {
            app.scan_error = Some(format!("LDS query failed: {error}"));
            app.log(format!("LDS query failed: {error}"));
        }
        Some(DiscoveryOutcome::Lan(Err(error))) => {
            app.scan_error = Some(format!("LAN scan failed: {error}"));
            app.log(format!("Discovery scan failed: {error}"));
        }
        Some(DiscoveryOutcome::Mdns(Err(error))) => {
            app.scan_error = Some(format!("mDNS browse failed: {error}"));
            app.log(format!("mDNS browse failed: {error}"));
        }
        None => {}
    }
}

/// 发现结果合并后统一处理：空则提示，非空则把焦点交给设备列表。
fn finish_discovery(app: &mut App) {
    app.discovery_dismissed = false;
    if app.devices.is_empty() {
        app.log("  no OPC UA server found (press a to add one, or check discovery config)");
        app.discovery_focus = false;
    } else {
        app.discovery_focus = true;
        app.discovery_selected = 0;
        app.log("  ↑/↓ select · Enter connect · Esc back to tree · a add device");
    }
}

#[allow(clippy::too_many_arguments)]
/// 触发一次后台扫描：置进行中、写日志，结果经通道回主循环。
fn start_scan(
    app: &mut App,
    config: &DiscoveryScanConfig,
    tx: &mpsc::UnboundedSender<DiscoveryOutcome>,
) {
    // 先同步解析网段：推导失败要在界面上讲清原因，而不是只留一行异步错误。
    let target = match scan_target_cidr(config) {
        Ok((cidr, hosts)) => {
            let ports = config
                .ports()
                .iter()
                .map(u16::to_string)
                .collect::<Vec<_>>()
                .join("/");
            format!("{cidr}:{ports} ({} hosts)", hosts.len())
        }
        Err(error) => {
            app.scan_running = false;
            app.scan_error = Some(format!("{error:#}"));
            app.log(format!("Discovery scan failed: {error:#}"));
            return;
        }
    };

    app.scan_running = true;
    app.scan_error = None;
    app.discovery_summary = None;
    app.discovery_dismissed = false;
    app.log(format!("Discovery scanning {target} ..."));
    let config = config.clone();
    let tx = tx.clone();
    tokio::task::spawn_local(async move {
        let result = scan_lan(&config)
            .await
            .map_err(|error| format!("{error:#}"));
        let _ = tx.send(DiscoveryOutcome::Lan(result));
    });
}

/// 触发一次 mDNS 浏览：结果同样并入设备列表（按安全策略分组）。
fn start_mdns(
    app: &mut App,
    config: &comm_opcua::mdns::MdnsConfig,
    endpoint_timeout: std::time::Duration,
    tx: &mpsc::UnboundedSender<DiscoveryOutcome>,
) {
    let service_type = config.service_type();
    app.mdns_running = true;
    app.scan_error = None;
    app.discovery_summary = None;
    app.discovery_dismissed = false;
    app.log(format!(
        "mDNS browsing {service_type} ({}ms) ...",
        config.timeout().as_millis()
    ));

    let config = config.clone();
    let tx = tx.clone();
    tokio::task::spawn_local(async move {
        let result = comm_opcua::mdns::browse_mdns(&config, endpoint_timeout)
            .await
            .map_err(|error| format!("{error:#}"));
        let _ = tx.send(DiscoveryOutcome::Mdns(result));
    });
}

/// 触发一次 LDS 查询：FindServers 走 spawn_blocking，结果经通道回主循环。
fn start_lds(
    app: &mut App,
    config: &comm_opcua::lds::LdsConfig,
    endpoint_timeout: std::time::Duration,
    tx: &mpsc::UnboundedSender<DiscoveryOutcome>,
) {
    app.lds_running = true;
    app.scan_error = None;
    app.discovery_summary = None;
    app.discovery_dismissed = false;
    app.log(format!(
        "LDS querying {} ({}ms) ...",
        config.url(),
        config.timeout().as_millis()
    ));

    let config = config.clone();
    let tx = tx.clone();
    tokio::task::spawn_local(async move {
        let result = comm_opcua::lds::query_lds(&config, endpoint_timeout)
            .await
            .map_err(|error| format!("{error:#}"));
        let _ = tx.send(DiscoveryOutcome::Lds(result));
    });
}

/// 按当前分组范围筛选订阅点位：全量时原样返回，否则只保留启用分组里的点位。
///
/// 第二个返回值是分组里勾选了、但当前服务器上不存在的点位（如切换 Server 后
/// 路径对不上）；调用方必须打日志，不允许静默丢弃。
pub fn points_for_subscription<T: Clone>(
    app: &App,
    points: &[(String, T)],
) -> (Vec<(String, T)>, Vec<String>) {
    let Some(selected) = app.subscription_filter() else {
        return (points.to_vec(), Vec::new());
    };
    let available: std::collections::HashSet<&str> =
        points.iter().map(|(name, _)| name.as_str()).collect();
    let missing: Vec<String> = selected
        .iter()
        .filter(|name| !available.contains(name.as_str()))
        .cloned()
        .collect();
    let selected: std::collections::HashSet<&str> = selected.iter().map(String::as_str).collect();
    let target = points
        .iter()
        .filter(|(name, _)| selected.contains(name.as_str()))
        .cloned()
        .collect();
    (target, missing)
}

/// `p` 键循环的发布间隔档位（毫秒）。
const PUBLISH_INTERVAL_STEPS_MS: [u64; 6] = [100, 250, 500, 1_000, 2_000, 5_000];

/// 取下一个发布间隔档位；超过最大档位时回到最小档位。
fn next_publish_interval(current: Duration) -> Duration {
    let current_ms = u64::try_from(current.as_millis()).unwrap_or(u64::MAX);
    let next = PUBLISH_INTERVAL_STEPS_MS
        .iter()
        .copied()
        .find(|step| *step > current_ms)
        .unwrap_or(PUBLISH_INTERVAL_STEPS_MS[0]);
    Duration::from_millis(next)
}

/// 缺失点位统一日志：截断到前 5 个，避免大分组刷屏。
fn log_missing_points(app: &mut App, missing: &[String]) {
    if missing.is_empty() {
        return;
    }
    let shown = missing
        .iter()
        .take(5)
        .cloned()
        .collect::<Vec<_>>()
        .join(", ");
    let more = missing.len().saturating_sub(5);
    app.log(format!(
        "Subscription points not on this server (skipped): {shown}{}",
        if more > 0 {
            format!(" (+{more} more)")
        } else {
            String::new()
        }
    ));
}

/// 按 F3 当前服务端 View 重建订阅；成功更新 applied_view，失败回滚到上次成功范围。
#[allow(clippy::too_many_arguments)]
async fn apply_server_view_scope(
    client: &ClientHandle,
    app: &mut App,
    points: &[(String, NodeRef)],
    subscription: &mut SubscriptionSession,
    updates: &mut mpsc::Receiver<PointUpdate>,
    subscription_options: SubscriptionOptions,
    session_generation: u64,
    server: &ServerIdentity,
) {
    let (target, missing) = points_for_subscription(app, points);
    log_missing_points(app, &missing);
    let (new_tx, new_rx) = mpsc::channel::<PointUpdate>(comm_opcua::POINT_UPDATE_CHANNEL_CAPACITY);
    match SubscriptionSession::start_with_schemas(
        client,
        &target,
        new_tx,
        subscription_options,
        struct_schemas(app, &target),
    )
    .await
    {
        Ok(new_subscription) => {
            let old = std::mem::replace(subscription, new_subscription);
            let cleanup = old.shutdown().await;
            log_subscription_cleanup(app, cleanup);
            *updates = new_rx;
            refresh_subscription_diagnostics(app, subscription, session_generation, server);
            let subscribed: std::collections::HashSet<&str> =
                target.iter().map(|(name, _)| name.as_str()).collect();
            app.values
                .retain(|name, _| subscribed.contains(name.as_str()));
            app.applied_view = app.active_view.clone();
            app.scope_actual = app.view_scope_names.as_ref().map(|_| target.len());
            let label = app
                .active_server_view()
                .map(|view| format!("View '{}'", view.id))
                .unwrap_or_else(|| "All points (no View configured)".into());
            app.log(format!(
                "View subscription applied: {} point(s) [{label}]",
                target.len()
            ));
        }
        Err(error) => {
            app.active_view = app.applied_view.clone();
            if app.server_page == crate::state::ServerPage::ViewData {
                app.rebuild_server_view_tree();
            } else {
                app.refresh_server_view_scope();
            }
            app.log(format!(
                "View subscription rebuild failed: {error:#}; reverted to {}",
                app.active_view.as_deref().unwrap_or("All points")
            ));
        }
    }
}

#[allow(clippy::too_many_arguments)]
pub async fn run<U: SessionUi>(
    endpoint: &str,
    namespace_uris: &[String],
    namespace_aliases: &HashMap<String, String>,
    role: &str,
    app: &mut App,
    keys: &mut mpsc::UnboundedReceiver<event::KeyEvent>,
    ui: &mut U,
    mut subscription_options: SubscriptionOptions,
    event_options: EventOptions,
    settings: ReliabilitySettings,
    mut server_logs: Option<&mut mpsc::UnboundedReceiver<String>>,
    security: SecuritySettings,
    discovery: Option<DiscoveryConfig>,
    scan: Option<DiscoveryScanConfig>,
    mdns: Option<comm_opcua::mdns::MdnsConfig>,
    lds: Option<comm_opcua::lds::LdsConfig>,
) -> Result<()> {
    // 扫描任务独立于连接生命周期：断线等待期也能收到结果。
    let (discovery_tx, mut discovery_rx) = mpsc::unbounded_channel::<DiscoveryOutcome>();
    // 端点可变：发现列表里按 Enter 会切换目标，改动只影响后续重连。
    let mut active_endpoint = endpoint.to_owned();
    // 会话/连接世代号：每次连接尝试（含切换 Endpoint、断线重连）递增，
    // 用于丢弃旧会话残留的 UI 状态与订阅命令。
    let mut session_generation: u64 = 0;
    let policy = RetryPolicy::default();
    let mut connection = ConnectionStateMachine::new();
    // 陈旧阈值来自配置的 reliability.stale_after_ms，展示与降级用同一份策略。
    app.freshness = settings.stale_after;

    // 关闭终端窗口会给进程发 SIGHUP，默认动作是直接终止，来不及 CloseSession。
    // 这里接管信号，走正常退出流程，避免服务端留下长达 20 分钟的幽灵会话。
    let (quit_tx, mut quit) = mpsc::unbounded_channel();
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};

        let mut hangup = signal(SignalKind::hangup())?;
        let mut terminate = signal(SignalKind::terminate())?;
        let mut interrupt = signal(SignalKind::interrupt())?;
        tokio::task::spawn_local(async move {
            tokio::select! {
                _ = hangup.recv() => {}
                _ = terminate.recv() => {}
                _ = interrupt.recv() => {}
            }
            let _ = quit_tx.send(());
        });
    }
    #[cfg(not(unix))]
    tokio::task::spawn_local(async move {
        let _ = tokio::signal::ctrl_c().await;
        let _ = quit_tx.send(());
    });

    while !app.quit {
        if let Some(target) = app.switch_endpoint.take() {
            app.log(format!("Switch endpoint: {active_endpoint} → {target}"));
            if !app.write_queue.is_empty() {
                app.log(format!(
                    "Dropping {} queued write(s): target endpoint changed",
                    app.write_queue.len()
                ));
                app.write_queue.clear();
                app.persist_write_queue();
            }
            active_endpoint = target;
        }
        connection.begin_connect();
        session_generation = session_generation.saturating_add(1);
        let attempt = connection.snapshot().attempt;
        app.attempt = attempt;
        app.connected = false;
        app.client_sessions = None;
        app.server_metrics = None;
        app.subscription = None;
        app.subscription_diagnostics = None;
        app.subscription_panel.sync_snapshot(None);
        app.status = format!("Connecting (attempt {attempt})");
        ui.draw(app, &active_endpoint, role)?;
        app.log(format!("Connection attempt {attempt}: {active_endpoint}"));

        let connected = tokio::time::timeout(
            settings.connect_timeout,
            // 必须用 active_endpoint：切换发现服务器后若继续用初始 endpoint，
            // 界面会显示新地址、实际却仍连着旧服务端（会话计数落在旧实例上）。
            connect_with_discovery(
                &active_endpoint,
                settings.probe_timeout,
                &security,
                discovery.as_ref(),
            ),
        )
        .await;

        let retry_delay = match connected {
            Ok(Ok((client, discovered))) => {
                connection.connected();
                if let Some(info) = &discovered {
                    app.log(format!(
                        "Endpoint selected: {} / {} / {}",
                        info.endpoint_url,
                        info.policy_name(),
                        info.security_mode
                    ));
                }
                app.log("Endpoint probe succeeded");
                // 发现与订阅可能耗时数秒；传输层已连通，先更新连接状态与颜色。
                app.connected = true;
                app.status = "Connected (discovering)".into();
                ui.draw(app, &active_endpoint, role)?;
                let server_identity = ServerIdentity::new(
                    active_endpoint.clone(),
                    discovered
                        .as_ref()
                        .map(|info| info.server_application_uri.clone()),
                )
                .with_server_certificate(
                    discovered
                        .as_ref()
                        .map(|info| info.server_certificate.clone()),
                );
                let result = session(
                    &active_endpoint,
                    &server_identity,
                    session_generation,
                    namespace_uris,
                    namespace_aliases,
                    role,
                    &client,
                    app,
                    keys,
                    ui,
                    &mut connection,
                    &mut subscription_options,
                    event_options.clone(),
                    settings,
                    &security,
                    &mut server_logs,
                    &mut quit,
                    scan.as_ref(),
                    mdns.as_ref(),
                    lds.as_ref(),
                    &discovery_tx,
                    &mut discovery_rx,
                )
                .await;
                let _ = client.disconnect().await;
                app.connected = false;
                app.client_sessions = None;
                app.server_metrics = None;
                app.subscription_diagnostics = None;
                app.subscription_panel.sync_snapshot(None);

                if app.quit {
                    connection.stop();
                    break;
                }

                match result {
                    Ok(()) => {
                        connection.mark_disconnected(None);
                        policy.delay_for(1)
                    }
                    Err(error) => {
                        let message = format!("{error:#}");
                        app.log(format!("Session ended: {message}"));
                        connection.connection_lost(message, policy)
                    }
                }
            }
            Ok(Err(error)) => {
                let message = format!("connect/probe failed: {error:#}");
                app.log(message.clone());
                connection.connection_lost(message, policy)
            }
            Err(_) => {
                let message = format!(
                    "connect timeout after {}ms",
                    settings.connect_timeout.as_millis()
                );
                app.log(message.clone());
                connection.connection_lost(message, policy)
            }
        };

        if app.quit {
            connection.stop();
            break;
        }

        let snapshot = connection.snapshot();
        app.status = format!("Reconnecting in {}s", retry_delay.as_secs());
        app.log(format!(
            "Retry scheduled: phase={:?}, consecutive_failures={}, delay={}s",
            snapshot.phase,
            snapshot.consecutive_failures,
            retry_delay.as_secs(),
        ));

        let retry = tokio::time::sleep(retry_delay);
        tokio::pin!(retry);
        loop {
            ui.draw(app, &active_endpoint, role)?;
            tokio::select! {
                _ = &mut retry => break,
                discovery = discovery_rx.recv() => apply_discovery(app, discovery),
            _ = quit.recv() => { app.quit = true; break; }
                line = next_server_log(&mut server_logs) => {
                    if let Some(line) = line {
                        app.log(format!("[server] {line}"));
                    }
                }
                key = keys.recv() => {
                    match key {
                        Some(key) => {
                            handle_key(app, key);
                            if app.quit { break; }
                        }
                        None => { app.quit = true; break; }
                    }
                }
            }
        }
    }

    connection.stop();
    app.connected = false;
    app.status = "Stopped".into();
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{
        DiscoveryOutcome, apply_discovery, devices_from_report, drain_point_updates,
        is_noisy_server_log, next_publish_interval, points_for_subscription,
        validate_subscription_command_generation,
    };
    use crate::state::{App, Device, DeviceSource};
    use comm_core::PointQuality;
    use comm_opcua::client::{
        DiscoveredServer, EndpointInfo, PointUpdate, ScanReport, SubscriptionCommand,
    };
    use std::net::SocketAddr;
    use std::time::Duration;

    #[test]
    fn queued_updates_are_applied_in_one_round() {
        let (tx, mut updates) =
            tokio::sync::mpsc::channel::<PointUpdate>(comm_opcua::POINT_UPDATE_CHANNEL_CAPACITY);
        for index in 0..500 {
            tx.try_send(PointUpdate {
                point_id: format!("Point.{index}"),
                value: Some(index.to_string()),
                quality: PointQuality::Good,
                source_time: None,
            })
            .unwrap();
        }
        let mut app = App::new();
        let first = updates.blocking_recv().unwrap();
        drain_point_updates(&mut updates, &mut app, first);
        // 一次发布里的 500 条更新全部落库，通道清空：循环只需为这一轮画一帧。
        assert_eq!(app.values.len(), 500);
        assert_eq!(app.values["Point.499"].value.as_deref(), Some("499"));
        assert!(updates.try_recv().is_err());
    }

    /// 造一条扫描结果：按安全策略名分组，策略为空表示对端未返回端点清单。
    fn report_with(endpoints: &[(&str, &str)]) -> ScanReport {
        let display_name = |policy: &str| match policy {
            "none" => "None".to_owned(),
            other => other.to_owned(),
        };
        ScanReport {
            cidr: "192.168.1.0/24".into(),
            ports: vec![4840],
            hosts_scanned: 254,
            elapsed: Duration::from_millis(900),
            servers: endpoints
                .iter()
                .map(|(policy, endpoint)| DiscoveredServer {
                    endpoint: (*endpoint).into(),
                    address: "192.168.1.10:4840".parse::<SocketAddr>().unwrap(),
                    rtt: Duration::from_millis(3),
                    endpoints: if policy.is_empty() {
                        Vec::new()
                    } else {
                        vec![EndpointInfo {
                            endpoint_url: (*endpoint).into(),
                            server_application_uri: "urn:test:server".into(),
                            security_policy_uri: display_name(policy),
                            security_mode: "None".into(),
                            server_certificate: Vec::new(),
                        }]
                    },
                })
                .collect(),
        }
    }

    #[test]
    fn scan_results_are_grouped_and_manual_devices_survive_rescan() {
        let mut app = App::new();
        app.devices.push(Device {
            group: "Manual".into(),
            endpoint: "opc.tcp://10.0.0.7:8840".into(),
            detail: "manual add".into(),
            source: DeviceSource::Manual,
        });

        let report = report_with(&[
            ("none", "opc.tcp://192.168.1.10:4840"),
            ("Basic256Sha256", "opc.tcp://192.168.1.11:4840"),
            ("", "opc.tcp://192.168.1.12:4840"),
        ]);
        apply_discovery(&mut app, Some(DiscoveryOutcome::Lan(Ok(report))));

        // 手动组保留在最前，其余按策略名分组；未返回端点的落「未知策略」。
        assert_eq!(app.devices.len(), 4);
        let groups: Vec<&str> = app.devices.iter().map(|d| d.group.as_str()).collect();
        assert_eq!(groups, vec!["Manual", "None", "Basic256Sha256", "Unknown"]);
        assert!(app.discovery_focus);
        assert_eq!(app.discovery_selected, 0);

        // mDNS 设备与扫描同端点会去重；不同端点的 mDNS 结果必须在 d 重扫后保留。
        app.devices.push(Device {
            group: "None".into(),
            endpoint: "opc.tcp://192.168.1.99:4840".into(),
            detail: "mDNS · other".into(),
            source: DeviceSource::Mdns,
        });

        // 二次扫描只替换扫描结果，手动/mDNS 设备都不被覆盖。
        apply_discovery(
            &mut app,
            Some(DiscoveryOutcome::Lan(Ok(report_with(&[(
                "none",
                "opc.tcp://192.168.1.20:4840",
            )])))),
        );
        assert_eq!(app.devices.len(), 3);
        assert!(app.devices.iter().any(|d| d.group == "Manual"));
        assert!(
            app.devices
                .iter()
                .any(|d| d.source == DeviceSource::Mdns && d.endpoint.contains("192.168.1.99")),
            "LAN 重扫不能清掉 mDNS 发现的结果"
        );
    }

    #[test]
    fn mdns_results_merge_by_policy_and_skip_duplicate_endpoints() {
        use comm_opcua::mdns::{MdnsDevice, MdnsReport};

        let mut app = App::new();
        app.devices.push(Device {
            group: "Manual".into(),
            endpoint: "opc.tcp://10.0.0.7:8840".into(),
            detail: "manual add".into(),
            source: DeviceSource::Manual,
        });

        let report = MdnsReport {
            service_type: "_opcua-tcp._tcp.local.".into(),
            first_match: Some(Duration::from_millis(12)),
            window: Duration::from_millis(1_200),
            devices: vec![
                MdnsDevice {
                    instance: "dtsp-a".into(),
                    endpoint: "opc.tcp://192.168.1.10:8840".into(),
                    host: "dtsp-a.local.".into(),
                    port: 8840,
                    endpoints: vec![EndpointInfo {
                        endpoint_url: "opc.tcp://192.168.1.10:8840".into(),
                        server_application_uri: "urn:lab:a".into(),
                        security_policy_uri:
                            "http://opcfoundation.org/UA/SecurityPolicy#Basic256Sha256".into(),
                        security_mode: "SignAndEncrypt".into(),
                        server_certificate: Vec::new(),
                    }],
                },
                // 与手动设备同端点：应被去重，不重复展示。
                MdnsDevice {
                    instance: "manual-copy".into(),
                    endpoint: "opc.tcp://10.0.0.7:8840".into(),
                    host: "manual-copy.local.".into(),
                    port: 8840,
                    endpoints: Vec::new(),
                },
            ],
        };

        apply_discovery(&mut app, Some(DiscoveryOutcome::Mdns(Ok(report))));

        assert_eq!(app.devices.len(), 2, "重复端点应被跳过");
        assert!(app.devices.iter().any(|d| d.group == "Basic256Sha256"));
        assert!(
            app.devices
                .iter()
                .any(|d| d.detail.contains("mDNS") && d.endpoint.contains("192.168.1.10"))
        );
        assert_eq!(
            app.discovery_summary.as_deref(),
            Some("mDNS _opcua-tcp._tcp.local. → 2 device(s), first 12ms / window 1.2s")
        );
        assert!(app.discovery_focus);
        assert!(!app.scan_running && !app.mdns_running);
    }

    #[test]
    fn lds_results_merge_by_policy_and_skip_duplicate_endpoints() {
        use comm_opcua::lds::{LdsDevice, LdsReport};

        let mut app = App::new();
        app.devices.push(Device {
            group: "Manual".into(),
            endpoint: "opc.tcp://10.0.0.7:8840".into(),
            detail: "manual add".into(),
            source: DeviceSource::Manual,
        });
        app.lds_running = true;

        let report = LdsReport {
            lds_url: "opc.tcp://10.0.0.1:4840".into(),
            elapsed: Duration::from_millis(8),
            devices: vec![
                LdsDevice {
                    server_uri: "urn:lab:a".into(),
                    name: "lab-a".into(),
                    endpoint: "opc.tcp://192.168.1.10:8840".into(),
                    endpoints: vec![EndpointInfo {
                        endpoint_url: "opc.tcp://192.168.1.10:8840".into(),
                        server_application_uri: "urn:lab:a".into(),
                        security_policy_uri:
                            "http://opcfoundation.org/UA/SecurityPolicy#Basic256Sha256".into(),
                        security_mode: "SignAndEncrypt".into(),
                        server_certificate: Vec::new(),
                    }],
                },
                // 与手动设备同端点：应被去重。
                LdsDevice {
                    server_uri: "urn:lab:manual-copy".into(),
                    name: "manual-copy".into(),
                    endpoint: "opc.tcp://10.0.0.7:8840".into(),
                    endpoints: Vec::new(),
                },
            ],
        };
        apply_discovery(&mut app, Some(DiscoveryOutcome::Lds(Ok(report))));

        assert_eq!(app.devices.len(), 2, "重复端点应被跳过");
        assert!(app.devices.iter().any(|d| d.group == "Basic256Sha256"));
        assert!(
            app.devices
                .iter()
                .any(|d| d.source == DeviceSource::Lds && d.detail.contains("LDS"))
        );
        assert!(!app.lds_running);
        assert!(app.discovery_focus);

        // LDS 重查只替换 LDS 条目，手动设备保留。
        let empty = LdsReport {
            lds_url: "opc.tcp://10.0.0.1:4840".into(),
            elapsed: Duration::from_millis(5),
            devices: vec![],
        };
        apply_discovery(&mut app, Some(DiscoveryOutcome::Lds(Ok(empty))));
        assert_eq!(app.devices.len(), 1);
        assert_eq!(app.devices[0].source, DeviceSource::Manual);
    }

    #[test]
    fn concurrent_discovery_tasks_do_not_clear_each_other() {
        // d 与 m 可并行：mDNS 结束只清自己的标志，LAN 扫描仍在跑。
        let mut app = App::new();
        app.scan_running = true;
        app.mdns_running = true;
        app.lds_running = true;
        apply_discovery(&mut app, Some(DiscoveryOutcome::Mdns(Err("test".into()))));
        assert!(!app.mdns_running);
        assert!(app.scan_running, "mDNS 结束不能把 LAN 扫描标志清掉");
        assert!(app.lds_running, "mDNS 结束不能把 LDS 查询标志清掉");
        assert!(app.scan_error.is_some());
        apply_discovery(&mut app, Some(DiscoveryOutcome::Lds(Err("test".into()))));
        assert!(!app.lds_running);
        assert!(app.scan_running);
    }

    #[test]
    fn scan_report_maps_to_typed_groups() {
        let devices = devices_from_report(&report_with(&[
            ("none", "opc.tcp://192.168.1.10:4840"),
            ("Aes256_Sha256_RsaPss", "opc.tcp://192.168.1.11:4840"),
        ]));
        assert_eq!(devices[0].group, "None");
        assert_eq!(devices[1].group, "Aes256_Sha256_RsaPss");
    }

    #[test]
    fn simulation_updates_are_filtered_but_errors_are_kept() {
        assert!(is_noisy_server_log(
            "[Source:Simulation] Pressure = 1.234, revision=42"
        ));
        assert!(is_noisy_server_log(
            "[Source:Plc] Pressure = 1.234, revision=42"
        ));
        assert!(!is_noisy_server_log(
            "[Source:Simulation] Pressure 更新失败: not writable"
        ));
        assert!(!is_noisy_server_log(
            "[OPC UA Write → PointStore] Temperature = Double(50.0), revision=7"
        ));
    }

    #[test]
    fn publish_interval_cycles_through_presets() {
        assert_eq!(
            next_publish_interval(Duration::from_millis(500)),
            Duration::from_millis(1_000)
        );
        assert_eq!(
            next_publish_interval(Duration::from_millis(750)),
            Duration::from_millis(1_000)
        );
        assert_eq!(
            next_publish_interval(Duration::from_millis(5_000)),
            Duration::from_millis(100)
        );
        assert_eq!(
            next_publish_interval(Duration::from_millis(50)),
            Duration::from_millis(100)
        );
    }

    #[test]
    fn subscription_scope_reports_missing_points_instead_of_dropping_silently() {
        use crate::state::App;
        use comm_opcua::client::NodeRef;
        let mut app = App::new();
        let group = app.create_group("drive").unwrap();
        app.groups[group].points.insert("Process.A".into());
        app.groups[group].points.insert("Process.Gone".into());

        // 切换后的服务器只有 Process.A：Gone 必须出现在缺失清单里。
        let points = vec![("Process.A".to_owned(), NodeRef::string(2, "Process.A"))];
        let (target, missing) = points_for_subscription(&app, &points);
        assert_eq!(target.len(), 1);
        assert_eq!(missing, vec!["Process.Gone".to_owned()]);

        // 全量订阅不产生缺失清单。
        app.subscribe_all = true;
        let (target, missing) = points_for_subscription(&app, &points);
        assert_eq!(target.len(), 1);
        assert!(missing.is_empty());
    }

    #[test]
    fn stale_generation_subscription_command_is_dropped() {
        let command = SubscriptionCommand::PauseItem {
            session_generation: 3,
            subscription_id: 7,
            monitored_item_id: 9,
        };
        assert!(validate_subscription_command_generation(command, 4).is_err());
        assert_eq!(
            validate_subscription_command_generation(command, 3).unwrap(),
            command
        );
    }

    #[test]
    fn server_view_scope_narrows_subscription_and_ignores_watch_groups() {
        use comm_opcua::client::NodeRef;
        let mut app = App::new();
        app.server_monitor = true;
        app.watch_empty = true;
        app.view_scope_names = Some(vec!["Process.Pressure".into()]);
        let points = vec![
            (
                "Process.Temperature".to_owned(),
                NodeRef::string(1, "Temperature"),
            ),
            (
                "Process.Pressure".to_owned(),
                NodeRef::string(1, "Pressure"),
            ),
        ];
        let (target, missing) = points_for_subscription(&app, &points);
        assert_eq!(target.len(), 1);
        assert_eq!(target[0].0, "Process.Pressure");
        assert!(missing.is_empty());

        // 没有服务端 View 配置时 view_scope_names=None，回退全量订阅。
        app.view_scope_names = None;
        let (target, missing) = points_for_subscription(&app, &points);
        assert_eq!(target.len(), 2);
        assert!(missing.is_empty());
    }
}
