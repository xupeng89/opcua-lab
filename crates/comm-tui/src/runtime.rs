use crate::{
    input::{Command, handle_key},
    state::{App, ServerMetrics},
    terminal::TerminalGuard,
    tree::flatten,
    view::draw,
};
use anyhow::Result;
use comm_core::PointQuality;
use comm_opcua::{
    EXTERNAL_WRITES_NODE_ID, POINT_COUNT_NODE_ID, SIMULATION_UPDATES_NODE_ID, UPTIME_NODE_ID,
    WRITE_REJECTS_NODE_ID,
    client_api::{
        PointUpdate, SubscriptionOptions, SubscriptionSession, browse_objects, browse_tree,
        connect_checked, read_typed_value, read_values, resolve_namespace, write_typed_value,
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

    let mut heartbeat = tokio::time::interval(settings.heartbeat_interval);
    // interval ticks immediately on its first poll; skip that synthetic first tick.
    heartbeat.tick().await;
    let mut failures = 0u32;

    loop {
        terminal
            .terminal
            .draw(|frame| draw(frame, app, endpoint, role))?;
        tokio::select! {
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
                    None => return Err(anyhow::anyhow!("Subscription event channel closed")),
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
            }
            _ = tokio::time::sleep(Duration::from_millis(500)) => {}
        }
    }
}

// 与 session 相同：参数由调用方直接提供，无中间结构体收益。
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
) -> Result<()> {
    let policy = RetryPolicy::default();
    let mut connection = ConnectionStateMachine::new();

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
        connection.begin_connect();
        let attempt = connection.snapshot().attempt;
        app.attempt = attempt;
        app.connected = false;
        app.client_sessions = None;
        app.server_metrics = None;
        app.status = format!("Connecting (attempt {attempt})");
        terminal
            .terminal
            .draw(|frame| draw(frame, app, endpoint, role))?;
        app.log(format!("Connection attempt {attempt}: {endpoint}"));

        let connected = tokio::time::timeout(
            settings.connect_timeout,
            connect_checked(endpoint, settings.probe_timeout, &security),
        )
        .await;

        let retry_delay = match connected {
            Ok(Ok(client)) => {
                connection.connected();
                app.log("Endpoint probe succeeded");
                // 发现与订阅可能耗时数秒；传输层已连通，先更新连接状态与颜色。
                app.connected = true;
                app.status = "Connected (discovering)".into();
                terminal
                    .terminal
                    .draw(|frame| draw(frame, app, endpoint, role))?;
                let result = session(
                    endpoint,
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
                .draw(|frame| draw(frame, app, endpoint, role))?;
            tokio::select! {
                _ = &mut retry => break,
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
    use super::is_noisy_server_log;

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
