//! 客户端生命周期：连接 → 初始化会话 → 心跳/订阅保活 → 异常退避重连。

use anyhow::{Context, Result};
use comm_config::{OpcuaConfig, OpcuaConnections, PointsConfig};
use open62541::{AsyncClient, ua};
use std::time::Duration;
use tokio::sync::mpsc;
use tokio::task::LocalSet;

use crate::SERVER_STATUS_STATE_NODE_ID;
use crate::client::browse::browse_objects;
use crate::client::connection::{connect_checked, resolve_namespace};
use crate::client::subscription::{PointUpdate, SubscriptionOptions, SubscriptionSession};
use crate::node_mapping::NodeMapper;
use crate::reliability::{ConnectionStateMachine, ReliabilitySettings, RetryPolicy};
use crate::security::{SecurityFileWatcher, SecuritySettings};
use comm_core::PointRegistry;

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

        let outcome = run_connected_session(
            &client,
            opcua,
            points,
            subscription_options,
            settings,
            &security,
        )
        .await;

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
    opcua: &OpcuaConfig,
    points: &PointsConfig,
    options: SubscriptionOptions,
    settings: ReliabilitySettings,
    security: &SecuritySettings,
) -> Result<SessionOutcome> {
    let mut security_watcher = SecurityFileWatcher::new(security);
    let local = LocalSet::new();

    local
        .run_until(async {
            let init = initialize_session(client, opcua, points).await?;
            let SessionInit {
                mapper,
                mapping,
                node_ids,
            } = match init {
                InitOutcome::Ready(init) => init,
                InitOutcome::MissingPoint(id) => {
                    return Ok(SessionOutcome::Fatal(anyhow::anyhow!(
                        "未发现 OPC UA 节点: {id}"
                    )));
                }
            };

            // 断线前记下会话 token；恢复时 token 变了就是服务端新建了会话，旧订阅作废。
            let session_token = client.session_token_fingerprint();

            let (tx, mut rx) = mpsc::unbounded_channel::<PointUpdate>();
            let mut session = SubscriptionSession::start_mapped(
                client, &node_ids, &mapper, &mapping, tx, options,
            )
            .await?;

            // 静默消费订阅事件，保证通道关闭信号正常；展示由上层负责。
            let drain_updates = async move { while rx.recv().await.is_some() {} };
            tokio::pin!(drain_updates);

            let mut heartbeat = tokio::time::interval(settings.heartbeat_interval);
            // interval 首次 tick 立即就绪，跳过这个合成 tick。
            heartbeat.tick().await;
            let mut failures = 0u32;

            // 心跳失败不立刻销毁客户端：open62541 会自己重连并重激活原会话，
            // 订阅与监控项保持不动。只有宽限期内恢复失败才返回 Err 走重建。
            loop {
                tokio::select! {
                    ended = session.join_next() => {
                        anyhow::bail!("监控项任务提前结束: {ended:?}");
                    }
                    _ = &mut drain_updates => {
                        anyhow::bail!("订阅事件通道已关闭");
                    }
                    _ = heartbeat.tick() => {
                        if security_watcher.changed(security) {
                            anyhow::bail!(
                                "客户端安全文件已变更，重连以重新加载证书与信任目录"
                            );
                        }
                        let probe = tokio::time::timeout(
                            settings.heartbeat_timeout,
                            client.read_value(&ua::NodeId::numeric(0, SERVER_STATUS_STATE_NODE_ID)),
                        )
                        .await;
                        if probe.is_ok_and(|result| result.is_ok()) {
                            failures = 0;
                            continue;
                        }

                        failures = failures.saturating_add(1);
                        if failures >= settings.max_heartbeat_failures {
                            if crate::reliability::wait_for_reconnection(
                                client,
                                settings,
                                session_token.as_deref(),
                            )
                            .await
                            {
                                failures = 0;
                                continue;
                            }
                            anyhow::bail!(
                                "心跳连续失败，会话在 {:?} 内未恢复",
                                settings.session_recovery
                            );
                        }
                    }
                    result = tokio::signal::ctrl_c() => {
                        result?;
                        return Ok(SessionOutcome::Stopped);
                    }
                }
            }
        })
        .await
}

/// 一次会话初始化产出的映射状态。
struct SessionInit {
    mapper: NodeMapper,
    mapping: PointRegistry,
    node_ids: Vec<ua::NodeId>,
}

enum InitOutcome {
    Ready(SessionInit),
    /// 配置里的点位在服务端找不到：重连无法修复，按 Fatal 结束会话。
    MissingPoint(String),
}

/// 连接初始化：解析命名空间 → 发现节点 → 建立「本地点位 ↔ 远程节点」映射。
///
/// 映射建立的顺序决定可观测性：配置里的 `point.id` 是 local_id，发现结果的 NodeId 是外部节点，
/// 两者经 [`NodeMapper`] 换成 [`ExternalIdentity`](comm_core::ExternalIdentity) 后入表；
/// 订阅阶段只传 NodeId，由映射表反查回 local_id。
async fn initialize_session(
    client: &AsyncClient,
    opcua: &OpcuaConfig,
    points: &PointsConfig,
) -> Result<InitOutcome> {
    let ns = resolve_namespace(client, &opcua.namespace_uri).await?;
    let discovered_nodes = browse_objects(client, ns).await?;

    let mapper = NodeMapper::new(&opcua.endpoint, &opcua.namespace_uri, ns);
    let mut mapping = PointRegistry::new();
    let mut node_ids = Vec::with_capacity(points.points.len());

    for point in &points.points {
        // 发现结果按层级路径命名；配置点位 ID 即服务端 NodeId 的字符串标识，
        // 找不到路径名时按 NodeId 兜底匹配（兼容分层对象）。
        let node_id = discovered_nodes
            .get(&point.id)
            .or_else(|| {
                discovered_nodes
                    .values()
                    .find(|node_id| node_id.to_string().ends_with(&format!(";s={}", point.id)))
            })
            .cloned();
        let Some(node_id) = node_id else {
            return Ok(InitOutcome::MissingPoint(point.id.clone()));
        };

        mapping.insert(mapper.mapping(&point.id, &node_id)?)?;
        node_ids.push(node_id);
    }

    anyhow::ensure!(!node_ids.is_empty(), "订阅点位为空");

    Ok(InitOutcome::Ready(SessionInit {
        mapper,
        mapping,
        node_ids,
    }))
}
