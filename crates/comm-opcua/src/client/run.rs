//! 客户端生命周期：连接 → 初始化会话 → 心跳/订阅保活 → 异常退避重连。

use anyhow::{Context, Result};
use comm_config::{OpcuaConnections, PointsConfig};
use open62541::{AsyncClient, ua};
use std::collections::HashMap;
use std::time::Duration;
use tokio::sync::mpsc;
use tokio::task::LocalSet;

use crate::client::browse::browse_objects;
use crate::client::connection::{connect_checked, resolve_namespace};
use crate::client::subscription::{PointUpdate, SubscriptionOptions, SubscriptionSession};
use crate::reliability::{ConnectionStateMachine, ReliabilitySettings, RetryPolicy};
use crate::security::SecuritySettings;

const TARGET_NAMESPACE_URI: &str = "urn:dtsp:opcua:lab";

/// CLI 客户端生命周期：连接 → 初始化会话 → 心跳/订阅保活 → 异常退避重连。
///
/// 本函数不向标准输出打印任何内容：连接状态由 [`ConnectionStateMachine`] 维护，
/// 数据事件通过订阅通道交付，展示由调用方（CLI / TUI）负责。
pub async fn run_client(connections: &OpcuaConnections, points: &PointsConfig) -> Result<()> {
    let opcua = &connections
        .first()
        .context("未找到启用的 OPC UA Client 配置")?
        .opcua;

    let endpoint = opcua.endpoint.clone();
    let subscription_options = SubscriptionOptions::from_config(opcua.subscription.as_ref())?;
    let settings = ReliabilitySettings::from_config(opcua.reliability.as_ref())?;
    let security = SecuritySettings::from_config(opcua)?;
    let policy = RetryPolicy::default();
    let mut connection = ConnectionStateMachine::new();

    loop {
        connection.begin_connect();

        let client = match tokio::time::timeout(
            settings.connect_timeout,
            connect_checked(&endpoint, settings.probe_timeout, &security),
        )
        .await
        {
            Ok(Ok(client)) => {
                connection.connected();
                client
            }
            Ok(Err(error)) => {
                let delay = connection.connection_lost(format!("{error:#}"), policy);
                if wait_for_retry(delay).await? {
                    break;
                }
                continue;
            }
            Err(_) => {
                let delay = connection.connection_lost("connect timeout", policy);
                if wait_for_retry(delay).await? {
                    break;
                }
                continue;
            }
        };

        let outcome = run_connected_session(&client, points, subscription_options, settings).await;

        // 会话内的订阅/监控项在此之前已随 run_connected_session 返回而 drop。
        client.disconnect().await;

        match outcome {
            Ok(SessionOutcome::Stopped) => {
                connection.stop();
                break;
            }
            // 配置类永久性错误：重连无法修复，直接退出并把错误交给调用方。
            Ok(SessionOutcome::Fatal(error)) => {
                connection.stop();
                return Err(error);
            }
            Err(error) => {
                let delay = connection.connection_lost(format!("{error:#}"), policy);
                if wait_for_retry(delay).await? {
                    break;
                }
            }
        }
    }

    Ok(())
}

// 退避等待期间允许 Ctrl-C 退出；返回 true 表示用户要求停止。
async fn wait_for_retry(delay: Duration) -> Result<bool> {
    tokio::select! {
        _ = tokio::time::sleep(delay) => Ok(false),
        result = tokio::signal::ctrl_c() => {
            result?;
            Ok(true)
        }
    }
}

enum SessionOutcome {
    Stopped,
    Fatal(anyhow::Error),
}

/// 连接建立后的完整会话：发现点位、创建订阅并保活，直到用户退出或连接丢失。
///
/// - `Ok(Stopped)`：用户 Ctrl-C；
/// - `Ok(Fatal)`：点位配置与服务端节点不匹配，重连无意义；
/// - `Err(_)`：初始化、订阅或心跳失败，调用方应退避重连。
async fn run_connected_session(
    client: &AsyncClient,
    points: &PointsConfig,
    options: SubscriptionOptions,
    settings: ReliabilitySettings,
) -> Result<SessionOutcome> {
    let local = LocalSet::new();

    local
        .run_until(async {
            let discovered_nodes = initialize_session(client).await?;

            let mut subscriptions: Vec<(String, ua::NodeId)> = Vec::new();
            for point in &points.points {
                // 发现结果按层级路径命名；配置点位 ID 即服务端 NodeId 的字符串标识，
                // 找不到路径名时按 NodeId 兜底匹配（兼容分层对象）。
                let node_id = discovered_nodes
                    .get(&point.id)
                    .or_else(|| {
                        discovered_nodes.values().find(|node_id| {
                            node_id.to_string().ends_with(&format!(";s={}", point.id))
                        })
                    })
                    .cloned();
                let Some(node_id) = node_id else {
                    return Ok(SessionOutcome::Fatal(anyhow::anyhow!(
                        "未发现 OPC UA 节点: {}",
                        point.id
                    )));
                };
                subscriptions.push((point.id.clone(), node_id));
            }
            anyhow::ensure!(!subscriptions.is_empty(), "订阅点位为空");

            let (tx, mut rx) = mpsc::unbounded_channel::<PointUpdate>();
            let mut session =
                SubscriptionSession::start(client, &subscriptions, tx, options).await?;

            // 静默消费订阅事件，保证通道关闭信号正常；展示由上层负责。
            let drain_updates = async move { while rx.recv().await.is_some() {} };
            tokio::pin!(drain_updates);

            let heartbeat = heartbeat_loop(client, settings);
            tokio::pin!(heartbeat);

            // select 的每个分支都是会话终态，无需循环：
            // 监控项异常结束、通道关闭、心跳失败 → 返回 Err 触发重连；Ctrl-C → 停止。
            tokio::select! {
                ended = session.join_next() => {
                    anyhow::bail!("监控项任务提前结束: {ended:?}");
                }
                _ = &mut drain_updates => {
                    anyhow::bail!("订阅事件通道已关闭");
                }
                _ = &mut heartbeat => {
                    anyhow::bail!("心跳连续失败，会话结束");
                }
                result = tokio::signal::ctrl_c() => {
                    result?;
                    Ok(SessionOutcome::Stopped)
                }
            }
        })
        .await
}

/// 连接初始化的全部步骤；任一失败都由调用方统一断开重连，不允许错误逃逸到主循环外。
async fn initialize_session(client: &AsyncClient) -> Result<HashMap<String, ua::NodeId>> {
    let ns = resolve_namespace(client, TARGET_NAMESPACE_URI).await?;
    browse_objects(client, ns).await
}

/// 周期读取 Server 标准节点 NamespaceArray（ns=0;i=2255）探测连接。
/// 连续失败达到阈值后返回，由调用方判定会话丢失。
async fn heartbeat_loop(client: &AsyncClient, settings: ReliabilitySettings) {
    let heartbeat_node = ua::NodeId::numeric(0, 2255);
    let mut interval = tokio::time::interval(settings.heartbeat_interval);
    // interval 首次 tick 立即就绪，跳过这个合成 tick。
    interval.tick().await;

    let mut failures = 0u32;

    loop {
        interval.tick().await;

        let probe = tokio::time::timeout(
            settings.heartbeat_timeout,
            client.read_value(&heartbeat_node),
        )
        .await;

        if probe.is_ok_and(|result| result.is_ok()) {
            failures = 0;
        } else {
            failures = failures.saturating_add(1);
            if failures >= settings.max_heartbeat_failures {
                return;
            }
        }
    }
}
