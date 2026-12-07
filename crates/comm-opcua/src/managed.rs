//! 多连接核心：每个连接独立重连、独立订阅，事件统一带连接标识。
//!
//! 必须在 `LocalSet` 内运行：订阅与监控项依赖 `spawn_local`。

use crate::{
    DiscoveryConfig, SERVER_STATUS_STATE_NODE_ID, SESSION_COUNT_NODE_ID,
    client::{
        NamespaceScope, PointUpdate, SubscriptionOptions, SubscriptionSession,
        browse_objects_scoped, connect_with_discovery, read_typed_value, resolve_namespaces,
        unavailable_updates,
    },
    reliability::{ConnectionStateMachine, ReliabilitySettings, RetryPolicy},
    security::SecuritySettings,
};
use anyhow::Result;
use open62541::{AsyncClient, ua};
use std::{collections::HashMap, time::Duration};
use tokio::{
    sync::mpsc,
    time::{interval, timeout},
};

/// 单个 OPC UA Client 连接的运行参数。
#[derive(Debug, Clone)]
pub struct ManagedConnection {
    /// 配置里的连接 ID，用于区分事件来源。
    pub id: String,
    pub endpoint: String,
    /// 连接声明的命名空间 URI；首项为主命名空间。
    pub namespace_uris: Vec<String>,
    /// URI → 发现键短名；缺省取 URI 末段。
    pub namespace_aliases: HashMap<String, String>,
    pub subscription: SubscriptionOptions,
    pub reliability: ReliabilitySettings,
    pub security: SecuritySettings,
    /// 端点发现；`Some(enabled)` 时连接前先协商端点。
    pub discovery: Option<DiscoveryConfig>,
}

/// 连接生命周期与数据事件。
#[derive(Debug, Clone)]
pub enum ConnectionEvent {
    Connected {
        connection_id: String,
    },
    Disconnected {
        connection_id: String,
        reason: String,
        retry_in: Duration,
    },
    /// 心跳判死但客户端保留，正在原地等待重连与会话重激活。
    Recovering {
        connection_id: String,
    },
    PointUpdate {
        connection_id: String,
        update: PointUpdate,
    },
    /// 仅当服务端暴露 `server_session_count` 节点时产生。
    Sessions {
        connection_id: String,
        count: usize,
    },
}

fn emit(tx: &mpsc::UnboundedSender<ConnectionEvent>, event: ConnectionEvent) -> bool {
    tx.send(event).is_ok()
}

/// 持续运行一个连接：断线后按退避重连，直到事件接收端关闭。
///
/// 连接之间的状态完全独立；某个连接断线不影响其他连接的订阅。
pub async fn run_managed_connection(
    connection: ManagedConnection,
    tx: mpsc::UnboundedSender<ConnectionEvent>,
) {
    let policy = RetryPolicy::default();
    let mut state = ConnectionStateMachine::new();
    let settings = connection.reliability;

    loop {
        state.begin_connect();
        let attempt = timeout(
            settings.connect_timeout,
            connect_with_discovery(
                &connection.endpoint,
                settings.probe_timeout,
                &connection.security,
                connection.discovery.as_ref(),
            ),
        )
        .await;

        let client = match attempt {
            Ok(Ok((client, _discovered))) => {
                state.connected();
                if !emit(
                    &tx,
                    ConnectionEvent::Connected {
                        connection_id: connection.id.clone(),
                    },
                ) {
                    break;
                }
                client
            }
            Ok(Err(error)) => {
                let reason = format!("{error:#}");
                if !retry_after(&mut state, &connection, reason, policy, &tx).await {
                    break;
                }
                continue;
            }
            Err(_) => {
                if !retry_after(
                    &mut state,
                    &connection,
                    "connect timeout".into(),
                    policy,
                    &tx,
                )
                .await
                {
                    break;
                }
                continue;
            }
        };

        let outcome = session(&connection, &client, &mut state, &tx).await;
        // 半开连接下 CloseSession 可能等不到响应，不能让清理阻塞重连。
        let _ = timeout(settings.connect_timeout, client.disconnect()).await;

        match outcome {
            // 只有事件接收端关闭才会正常返回，此时整个连接线程结束。
            Ok(()) => break,
            Err(error) => {
                let reason = format!("{error:#}");
                if !retry_after(&mut state, &connection, reason, policy, &tx).await {
                    break;
                }
            }
        }
    }
}

/// 记录断线事件并退避等待；返回 false 表示接收端已关闭。
async fn retry_after(
    state: &mut ConnectionStateMachine,
    connection: &ManagedConnection,
    reason: String,
    policy: RetryPolicy,
    tx: &mpsc::UnboundedSender<ConnectionEvent>,
) -> bool {
    let delay = state.connection_lost(reason.clone(), policy);
    if !emit(
        tx,
        ConnectionEvent::Disconnected {
            connection_id: connection.id.clone(),
            reason,
            retry_in: delay,
        },
    ) {
        return false;
    }

    tokio::select! {
        _ = tokio::time::sleep(delay) => true,
        _ = tx.closed() => false,
    }
}

/// 链路中断时把已订阅点位统一补发 Bad，避免上层继续使用断线前的 Good 值。
fn emit_unavailable(
    tx: &mpsc::UnboundedSender<ConnectionEvent>,
    connection_id: &str,
    points: &[(String, ua::NodeId)],
) {
    for update in unavailable_updates(points) {
        let _ = tx.send(ConnectionEvent::PointUpdate {
            connection_id: connection_id.to_owned(),
            update,
        });
    }
}

/// 一次已连接会话：发现点位、订阅、心跳，直到断线或接收端关闭。
async fn session(
    connection: &ManagedConnection,
    client: &AsyncClient,
    state: &mut ConnectionStateMachine,
    tx: &mpsc::UnboundedSender<ConnectionEvent>,
) -> Result<()> {
    let settings = connection.reliability;
    // 每次会话/重连都重新解析 NamespaceArray，服务端调换 URI 顺序后映射仍正确。
    let indices = resolve_namespaces(client, &connection.namespace_uris).await?;
    let scope = NamespaceScope::new(
        &connection.namespace_uris,
        &indices,
        &connection.namespace_aliases,
    )?;
    // 断线前记下会话 token；恢复时 token 变了就是服务端新建了会话，旧订阅作废。
    let session_token = client.session_token_fingerprint();
    let discovered = browse_objects_scoped(client, &scope).await?;
    let mut points: Vec<(String, ua::NodeId)> = discovered
        .into_iter()
        .map(|(key, node_id)| {
            // `alias#` 只是多 ns 发现键的展示前缀；下游点位 ID 必须回到原名。
            // 只剥本 scope 已知的别名，避免把节点名里自带的 `#` 误当分隔符。
            let point_id = scope.strip_alias_prefix(&key).to_owned();
            (point_id, node_id)
        })
        .collect();
    points.sort_by(|a, b| a.0.cmp(&b.0));

    let session_node = ua::NodeId::string(scope.primary_index(), SESSION_COUNT_NODE_ID);
    // 没有可读点位时不建订阅，只保留心跳，避免空订阅立即触发通道关闭。
    let (mut subscription, mut updates) = if points.is_empty() {
        (None, None)
    } else {
        let (point_tx, point_rx) = mpsc::unbounded_channel::<PointUpdate>();
        (
            Some(
                SubscriptionSession::start(client, &points, point_tx, connection.subscription)
                    .await?,
            ),
            Some(point_rx),
        )
    };

    let mut heartbeat = interval(settings.heartbeat_interval);
    // interval 首次 tick 立即就绪，跳过这个合成 tick。
    heartbeat.tick().await;
    let mut failures = 0u32;

    emit_session_count(client, &session_node, &connection.id, settings, tx).await;

    loop {
        tokio::select! {
            ended = async {
                match subscription.as_mut() {
                    Some(subscription) => subscription.join_next().await,
                    None => std::future::pending().await,
                }
            } => {
                emit_unavailable(tx, &connection.id, &points);
                return Err(anyhow::anyhow!("监控项任务结束: {ended:?}"));
            }
            update = async {
                match updates.as_mut() {
                    Some(updates) => updates.recv().await,
                    None => std::future::pending().await,
                }
            } => {
                let Some(update) = update else {
                    emit_unavailable(tx, &connection.id, &points);
                    return Err(anyhow::anyhow!("订阅事件通道已关闭"));
                };
                if !emit(
                    tx,
                    ConnectionEvent::PointUpdate {
                        connection_id: connection.id.clone(),
                        update,
                    },
                ) {
                    return Ok(());
                }
            }
            _ = heartbeat.tick() => {
                let probe = timeout(
                    settings.heartbeat_timeout,
                    client.read_value(&ua::NodeId::numeric(0, SERVER_STATUS_STATE_NODE_ID)),
                )
                .await;

                match probe {
                    Ok(Ok(_)) => {
                        failures = 0;
                        state.probe_succeeded();
                    }
                    Ok(Err(error)) => {
                        failures = failures.saturating_add(1);
                        state.probe_failed(format!("heartbeat read failed: {error}"));
                    }
                    Err(_) => {
                        failures = failures.saturating_add(1);
                        state.probe_failed("heartbeat timeout");
                    }
                }

                if failures >= settings.max_heartbeat_failures {
                    // 通道抖动很常见：先不销毁客户端，给 open62541 重连 + 会话重激活
                    // 留一个宽限窗口。成功的话订阅和监控项原样继续，不产生重新订阅空窗。
                    emit_unavailable(tx, &connection.id, &points);
                    // 立即告知上层「不再可信」，但保留客户端等它自己重连；
                    // 恢复成功会补发 Connected，失败则由外层重连再发 Disconnected。
                    if !emit(
                        tx,
                        ConnectionEvent::Recovering {
                            connection_id: connection.id.clone(),
                        },
                    ) {
                        return Ok(());
                    }
                    if crate::reliability::wait_for_reconnection(
                        client,
                        settings,
                        session_token.as_deref(),
                    )
                    .await
                    {
                        failures = 0;
                        state.probe_succeeded();
                        if !emit(
                            tx,
                            ConnectionEvent::Connected {
                                connection_id: connection.id.clone(),
                            },
                        ) {
                            return Ok(());
                        }
                        continue;
                    }
                    return Err(anyhow::anyhow!(
                        "心跳连续失败 {failures} 次，会话在 {:?} 内未恢复",
                        settings.session_recovery
                    ));
                }

                emit_session_count(client, &session_node, &connection.id, settings, tx).await;
            }
        }
    }
}

async fn emit_session_count(
    client: &AsyncClient,
    node: &ua::NodeId,
    connection_id: &str,
    settings: ReliabilitySettings,
    tx: &mpsc::UnboundedSender<ConnectionEvent>,
) {
    let count = timeout(settings.heartbeat_timeout, read_typed_value(client, node))
        .await
        .ok()
        .and_then(|result| result.ok())
        .and_then(|value| value.parse::<usize>().ok());

    if let Some(count) = count {
        emit(
            tx,
            ConnectionEvent::Sessions {
                connection_id: connection_id.to_owned(),
                count,
            },
        );
    }
}
