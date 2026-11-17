use crate::{
    input::{Command, handle_key},
    state::{App, Device, LiveValue, ServerMetrics},
    terminal::TerminalGuard,
    tree::flatten,
    view::draw,
};
use anyhow::Result;
use comm_core::PointQuality;
use comm_opcua::{
    DiscoveryConfig, DiscoveryScanConfig, EXTERNAL_WRITES_NODE_ID, POINT_COUNT_NODE_ID,
    SIMULATION_UPDATES_NODE_ID, UPTIME_NODE_ID, WRITE_REJECTS_NODE_ID,
    client_api::{
        PointUpdate, ScanReport, SubscriptionOptions, SubscriptionSession, browse_objects,
        browse_tree, connect_with_discovery, read_typed_value, read_values, resolve_namespace,
        scan_lan, scan_target_cidr, unavailable_updates, write_typed_value,
    },
    reliability::{ConnectionStateMachine, ReliabilitySettings, RetryPolicy},
    security::SecuritySettings,
};
use crossterm::event;
use open62541::{AsyncClient, ua};
use std::time::Duration;
use tokio::sync::mpsc;

/// 每秒一次的模拟更新会刷屏 Events，只保留错误行和写入等有效日志。
pub fn is_noisy_server_log(line: &str) -> bool {
    line.starts_with("[Simulation]") && line.contains(", revision=")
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

/// 链路中断时的统一降级：已订阅点位全部置 Bad，并清空订阅统计。
///
/// 断线后服务端不再推送，不主动降级就会把断线前的 Good 值当实时值继续展示。
fn handle_disconnect(app: &mut App, points: &[(String, ua::NodeId)], reason: impl Into<String>) {
    let reason = reason.into();
    for update in unavailable_updates(points) {
        app.values.insert(
            update.point_id.clone(),
            LiveValue::new(update.value, update.quality),
        );
    }
    app.subscription = None;
    app.log(format!("{reason}；已订阅点位统一置 Bad"));
}

async fn connect(
    namespace: &str,
    client: &AsyncClient,
    app: &mut App,
) -> Result<(Vec<(String, ua::NodeId)>, u16)> {
    let ns = resolve_namespace(client, namespace).await?;
    let discovered = browse_objects(client, ns).await?;
    let tree = browse_tree(client, ua::NodeId::numeric(0, 85), ns, 5).await?;
    let mut entries = Vec::new();
    flatten(&tree, 0, ns, "", &mut entries);
    app.entries = entries;
    // 重连后节点下标可能整体变化，折叠状态不能跨连接保留。
    app.collapsed.clear();
    app.values.clear();
    app.refresh_visible();
    app.log(format!(
        "Discovered {} points, namespace {}",
        discovered.len(),
        ns
    ));
    let mut points: Vec<_> = discovered.into_iter().collect();
    points.sort_by(|a, b| a.0.cmp(&b.0));
    Ok((points, ns))
}

/// 读取本仓库 Server 暴露的诊断指标；外部 Server 缺少任一节点时返回 None。
async fn read_server_metrics(
    client: &AsyncClient,
    ns: u16,
    timeout_duration: Duration,
) -> Option<ServerMetrics> {
    let nodes = [
        UPTIME_NODE_ID,
        POINT_COUNT_NODE_ID,
        SIMULATION_UPDATES_NODE_ID,
        EXTERNAL_WRITES_NODE_ID,
        WRITE_REJECTS_NODE_ID,
    ]
    .map(|id| ua::NodeId::string(ns, id));
    let values = tokio::time::timeout(timeout_duration, read_values(client, &nodes))
        .await
        .ok()?
        .ok()?
        .iter()
        .map(|item| item.value.as_deref()?.parse().ok())
        .collect::<Option<Vec<u64>>>()?;
    let [
        uptime_seconds,
        points,
        simulation_updates,
        external_writes,
        write_rejects,
    ] = <[u64; 5]>::try_from(values).ok()?;

    Some(ServerMetrics {
        uptime_seconds,
        points,
        simulation_updates,
        external_writes,
        write_rejects,
    })
}

/// 读取本仓库 Server 暴露的会话数节点；外部 Server 没有该节点时返回 None。
async fn read_session_count(
    client: &AsyncClient,
    node: &ua::NodeId,
    timeout_duration: Duration,
) -> Option<usize> {
    let value = tokio::time::timeout(timeout_duration, read_typed_value(client, node))
        .await
        .ok()?
        .ok()?;
    value.parse().ok()
}

// 参数虽多，但每个都直接参与单次会话循环（连接描述 / UI 状态 / 输入 / 状态机），
// 只有一个调用点，再拆参数结构体会是无收益的间接层。
#[allow(clippy::too_many_arguments)]
async fn session(
    endpoint: &str,
    namespace: &str,
    role: &str,
    client: &AsyncClient,
    app: &mut App,
    keys: &mut mpsc::UnboundedReceiver<event::KeyEvent>,
    terminal: &mut TerminalGuard,
    connection: &mut ConnectionStateMachine,
    subscription_options: SubscriptionOptions,
    settings: ReliabilitySettings,
    server_logs: &mut Option<&mut mpsc::UnboundedReceiver<String>>,
    quit: &mut mpsc::UnboundedReceiver<()>,
    scan: Option<&DiscoveryScanConfig>,
    scan_tx: &mpsc::UnboundedSender<ScanOutcome>,
    scan_rx: &mut mpsc::UnboundedReceiver<ScanOutcome>,
) -> Result<()> {
    let (points, ns) = connect(namespace, client, app).await?;
    app.connected = true;
    app.status = "Connected".into();

    let session_count_node = ua::NodeId::string(ns, comm_opcua::SESSION_COUNT_NODE_ID);
    app.client_sessions =
        read_session_count(client, &session_count_node, settings.heartbeat_timeout).await;
    if app.server_monitor {
        app.server_metrics = read_server_metrics(client, ns, settings.heartbeat_timeout).await;
    }

    let (tx, mut updates) = mpsc::unbounded_channel::<PointUpdate>();
    // 创建订阅/监控项失败直接返回 Err，由外层按断线处理（退避重连）。
    // Drop 时自动取消全部监控项任务并删除订阅，重连不会遗留旧任务。
    let mut subscription =
        SubscriptionSession::start(client, &points, tx, subscription_options).await?;
    app.subscription = Some(subscription.snapshot());

    let mut heartbeat = tokio::time::interval(settings.heartbeat_interval);
    // interval ticks immediately on its first poll; skip that synthetic first tick.
    heartbeat.tick().await;
    let mut failures = 0u32;

    loop {
        terminal
            .terminal
            .draw(|frame| draw(frame, app, endpoint, role))?;
        tokio::select! {
            scan_result = scan_rx.recv() => apply_scan(app, scan_result),
            _ = quit.recv() => {
                // 窗口关闭/进程被终止：先返回，外层会执行 CloseSession。
                app.quit = true;
                return Ok(());
            }
            key = keys.recv() => {
                let Some(key) = key else {
                    app.quit = true;
                    return Ok(());
                };

                if let Some(command) = handle_key(app, key) {
                    match command {
                        Command::Read(name, id) => {
                            match tokio::time::timeout(settings.heartbeat_timeout, read_typed_value(client, &id)).await {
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
                        Command::Scan => {
                            if app.scan_in_progress {
                                app.log("Discovery scan already running");
                            } else if let Some(config) = scan {
                                start_scan(app, config, scan_tx);
                            } else {
                                app.log("Discovery scan disabled: 配置 discovery.scan.enabled = true 后重试");
                            }
                        }
                        Command::Switch(endpoint) => {
                            app.log(format!("Switch to discovered server: {endpoint}"));
                            // 再次清空发现面板，避免非按键路径（如测试/复用）留下残影。
                            app.scan_report = None;
                            app.scan_error = None;
                            app.devices.clear();
                            app.discovery_focus = false;
                            app.switch_endpoint = Some(endpoint);
                            // 返回外层：断开当前会话，下一轮按新端点重连。
                            return Ok(());
                        }
                        Command::Write(name, id, value) => {
                            match tokio::time::timeout(settings.heartbeat_timeout, write_typed_value(client, &id, &value)).await {
                                Ok(Ok(())) => app.log(format!("Write requested: {name} = {value}")),
                                Ok(Err(error)) => app.log(format!("Write {name} rejected/failed: {error:#}")),
                                Err(_) => app.log(format!("Write {name} timed out; result may be unknown")),
                            }
                        }
                    }
                }
                if app.quit {
                    return Ok(());
                }
            }
            line = next_server_log(&mut *server_logs) => {
                if let Some(line) = line {
                    app.log(format!("[server] {line}"));
                }
            }
            ended = subscription.join_next() => {
                handle_disconnect(app, &points, format!("监控项任务结束: {ended:?}"));
                return Err(anyhow::anyhow!("监控项任务结束: {ended:?}"));
            }
            update = updates.recv() => {
                match update {
                    Some(update) => {
                        let no_value = update.value.is_none();
                        let quality = update.quality;
                        app.values
                            .insert(update.point_id.clone(), crate::state::LiveValue::new(update.value, quality));
                        if no_value {
                            app.log(format!("{point} 无值; quality={quality:?}", point = update.point_id));
                        }
                    }
                    None => {
                        handle_disconnect(app, &points, "订阅事件通道关闭");
                        return Err(anyhow::anyhow!("Subscription event channel closed"));
                    }
                }
            }
            _ = heartbeat.tick() => {
                let probe = tokio::time::timeout(
                    settings.heartbeat_timeout,
                    client.read_value(&ua::NodeId::numeric(0, 2255)),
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
                        format!("心跳连续失败 {failures} 次"),
                    );
                    return Err(anyhow::anyhow!("Heartbeat lost after {failures} consecutive failures"));
                }

                if let Some(count) =
                    read_session_count(client, &session_count_node, settings.heartbeat_timeout)
                        .await
                {
                    app.client_sessions = Some(count);
                }
                if app.server_monitor
                    && let Some(metrics) =
                        read_server_metrics(client, ns, settings.heartbeat_timeout).await
                {
                    app.server_metrics = Some(metrics);
                }
                // 订阅统计随心跳刷新即可；再高的刷新率对排障没有增益。
                app.subscription = Some(subscription.snapshot());
            }
            _ = tokio::time::sleep(Duration::from_millis(500)) => {}
        }
    }
}

// 与 session 相同：参数由调用方直接提供，无中间结构体收益。
#[allow(clippy::too_many_arguments)]
/// 手动添加的设备固定落在这个分组，重扫时不会被覆盖掉。
const MANUAL_GROUP: &str = "手动";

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
                .unwrap_or_else(|| "未知策略".to_owned());
            Device {
                group,
                endpoint: server.endpoint.clone(),
                detail: server.summary(),
            }
        })
        .collect()
}

/// 扫描后台任务回传的结果：失败也带可读原因，直接进日志。
type ScanOutcome = std::result::Result<ScanReport, String>;

/// 把一次扫描结果落到状态与日志；session 与重连等待期共用。
fn apply_scan(app: &mut App, outcome: Option<ScanOutcome>) {
    app.scan_in_progress = false;
    match outcome {
        Some(Ok(report)) => {
            app.scan_error = None;
            app.log(report.summary());
            for server in &report.servers {
                app.log(format!("  {}", server.summary()));
            }
            // 扫描结果按安全策略分组进设备列表；手动添加的设备保留。
            app.devices.retain(|device| device.group == MANUAL_GROUP);
            app.devices.extend(devices_from_report(&report));

            if app.devices.is_empty() {
                app.log("  no OPC UA server found on scanned ports（按 a 可手动添加）");
                app.discovery_focus = false;
            } else {
                // 出结果就把焦点交给设备列表：↑/↓ 选，Enter 连。
                app.discovery_focus = true;
                app.discovery_selected = 0;
                app.log("  ↑/↓ 选择 · Enter 连接 · Esc 返回节点树 · a 手动添加");
            }
            app.scan_report = Some(report);
        }
        Some(Err(error)) => {
            app.scan_error = Some(error.clone());
            app.log(format!("Discovery scan failed: {error}"));
        }
        None => {}
    }
}

#[allow(clippy::too_many_arguments)]
/// 触发一次后台扫描：置进行中、写日志，结果经通道回主循环。
fn start_scan(
    app: &mut App,
    config: &DiscoveryScanConfig,
    tx: &mpsc::UnboundedSender<ScanOutcome>,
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
            app.scan_in_progress = false;
            app.scan_error = Some(format!("{error:#}"));
            app.log(format!("Discovery scan failed: {error:#}"));
            return;
        }
    };

    app.scan_in_progress = true;
    app.scan_error = None;
    app.log(format!("Discovery scanning {target} ..."));
    let config = config.clone();
    let tx = tx.clone();
    tokio::task::spawn_local(async move {
        let result = scan_lan(&config)
            .await
            .map_err(|error| format!("{error:#}"));
        let _ = tx.send(result);
    });
}

#[allow(clippy::too_many_arguments)]
pub async fn run(
    endpoint: &str,
    namespace: &str,
    role: &str,
    app: &mut App,
    keys: &mut mpsc::UnboundedReceiver<event::KeyEvent>,
    terminal: &mut TerminalGuard,
    subscription_options: SubscriptionOptions,
    settings: ReliabilitySettings,
    mut server_logs: Option<&mut mpsc::UnboundedReceiver<String>>,
    security: SecuritySettings,
    discovery: Option<DiscoveryConfig>,
    scan: Option<DiscoveryScanConfig>,
) -> Result<()> {
    // 扫描任务独立于连接生命周期：断线等待期也能收到结果。
    let (scan_tx, mut scan_rx) = mpsc::unbounded_channel::<ScanOutcome>();
    // 端点可变：发现列表里按 Enter 会切换目标，改动只影响后续重连。
    let mut active_endpoint = endpoint.to_owned();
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
            active_endpoint = target;
        }
        connection.begin_connect();
        let attempt = connection.snapshot().attempt;
        app.attempt = attempt;
        app.connected = false;
        app.client_sessions = None;
        app.server_metrics = None;
        app.subscription = None;
        app.status = format!("Connecting (attempt {attempt})");
        terminal
            .terminal
            .draw(|frame| draw(frame, app, &active_endpoint, role))?;
        app.log(format!("Connection attempt {attempt}: {active_endpoint}"));

        let connected = tokio::time::timeout(
            settings.connect_timeout,
            connect_with_discovery(
                endpoint,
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
                terminal
                    .terminal
                    .draw(|frame| draw(frame, app, &active_endpoint, role))?;
                let result = session(
                    &active_endpoint,
                    namespace,
                    role,
                    &client,
                    app,
                    keys,
                    terminal,
                    &mut connection,
                    subscription_options,
                    settings,
                    &mut server_logs,
                    &mut quit,
                    scan.as_ref(),
                    &scan_tx,
                    &mut scan_rx,
                )
                .await;
                client.disconnect().await;
                app.connected = false;
                app.client_sessions = None;
                app.server_metrics = None;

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
            terminal
                .terminal
                .draw(|frame| draw(frame, app, &active_endpoint, role))?;
            tokio::select! {
                _ = &mut retry => break,
                scan_result = scan_rx.recv() => apply_scan(app, scan_result),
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
    use super::{apply_scan, devices_from_report, is_noisy_server_log};
    use crate::state::{App, Device};
    use comm_opcua::client_api::{DiscoveredServer, EndpointInfo, ScanReport};
    use std::net::SocketAddr;
    use std::time::Duration;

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
                            security_policy_uri: display_name(policy),
                            security_mode: "None".into(),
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
            group: "手动".into(),
            endpoint: "opc.tcp://10.0.0.7:8840".into(),
            detail: "手动添加".into(),
        });

        let report = report_with(&[
            ("none", "opc.tcp://192.168.1.10:4840"),
            ("Basic256Sha256", "opc.tcp://192.168.1.11:4840"),
            ("", "opc.tcp://192.168.1.12:4840"),
        ]);
        apply_scan(&mut app, Some(Ok(report)));

        // 手动组保留在最前，其余按策略名分组；未返回端点的落「未知策略」。
        assert_eq!(app.devices.len(), 4);
        let groups: Vec<&str> = app.devices.iter().map(|d| d.group.as_str()).collect();
        assert_eq!(groups, vec!["手动", "None", "Basic256Sha256", "未知策略"]);
        assert!(app.discovery_focus);
        assert_eq!(app.discovery_selected, 0);

        // 二次扫描只替换扫描结果，手动设备不被覆盖。
        apply_scan(
            &mut app,
            Some(Ok(report_with(&[("none", "opc.tcp://192.168.1.20:4840")]))),
        );
        assert_eq!(app.devices.len(), 2);
        assert!(app.devices.iter().any(|d| d.group == "手动"));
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
            "[Simulation] Pressure = 1.234, revision=42"
        ));
        assert!(!is_noisy_server_log(
            "[Simulation] Pressure 更新失败: not writable"
        ));
        assert!(!is_noisy_server_log(
            "[OPC UA Write → PointStore] Temperature = Double(50.0), revision=7"
        ));
    }
}
