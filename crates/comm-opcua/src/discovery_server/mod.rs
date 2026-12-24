//! 独立的标准 OPC UA LDS（Local Discovery Server）协议服务。
//!
//! async-opcua 0.20.1 的服务端 controller 不实现 `RegisterServer` /
//! `FindServersOnNetwork`（固定返回 `BadServiceUnsupported`），因此这里基于
//! `opcua::core` / `opcua::types` 的公开消息类型与手工 OPC UA TCP 帧实现一个
//! 最小但标准的 DiscoveryServer：
//!
//! - 传输：`HEL/ACK`、`OPN/CLO`（SecurityPolicy None）、`MSG` 单/多 chunk；
//! - 发现服务：`GetEndpoints`、`FindServers`、`FindServersOnNetwork`、
//!   `RegisterServer`、`RegisterServer2`；
//! - 会话：`CreateSession` / `ActivateSession` / `CloseSession` 与基础 `Read`
//!   （ServerArray / NamespaceArray / ServerStatus.State / CurrentTime）。
//!
//! 仅提供 None/匿名通道：DiscoveryServer 本身只发布目录信息，不承载业务数据。

pub mod framing;
mod registry;
mod service;

pub use registry::RegisteredServerEntry;

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow};
use comm_config::LdsServiceConfig;
use tokio::net::{TcpListener, lookup_host};
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

use crate::discovery_server::service::{SharedState, handle_connection};

/// 已启动的独立 LDS 实例；Drop 前请调用 [`DiscoveryServer::shutdown`]。
pub struct DiscoveryServer {
    endpoint_url: String,
    local_addr: SocketAddr,
    state: Arc<SharedState>,
    cancel: CancellationToken,
    accept_task: JoinHandle<()>,
    cleanup_task: JoinHandle<()>,
}

impl DiscoveryServer {
    /// 按配置解析监听地址并启动 `opcua-lds` 服务。
    pub async fn start(config: LdsServiceConfig) -> Result<Self> {
        config.validate().map_err(|error| anyhow!(error))?;
        let bind_addr = resolve_bind_addr(&config).await?;
        let listener = TcpListener::bind(bind_addr)
            .await
            .with_context(|| format!("监听 LDS 地址 {bind_addr} 失败"))?;
        Self::start_with_listener(config, listener).await
    }

    /// 使用调用方已绑定的 listener 启动（便于测试用 0 端口）。
    pub async fn start_with_listener(
        config: LdsServiceConfig,
        listener: TcpListener,
    ) -> Result<Self> {
        config.validate().map_err(|error| anyhow!(error))?;
        let local_addr = listener.local_addr().context("获取 LDS 监听地址失败")?;
        let state = Arc::new(SharedState::new(config, local_addr));
        let endpoint_url = state.endpoint_url(None);
        let cancel = CancellationToken::new();

        let accept_state = Arc::clone(&state);
        let accept_cancel = cancel.clone();
        let accept_task = tokio::spawn(async move {
            loop {
                tokio::select! {
                    _ = accept_cancel.cancelled() => break,
                    accepted = listener.accept() => match accepted {
                        Ok((stream, peer)) => {
                            let _ = stream.set_nodelay(true);
                            tracing::debug!("LDS 接受连接来自 {peer}");
                            let connection_state = Arc::clone(&accept_state);
                            let connection_cancel = accept_cancel.child_token();
                            tokio::spawn(async move {
                                handle_connection(stream, connection_state, connection_cancel).await;
                            });
                        }
                        Err(error) => {
                            if accept_cancel.is_cancelled() {
                                break;
                            }
                            comm_core::log_err!("[LDS] 接受连接失败: {error}");
                            tokio::time::sleep(Duration::from_millis(50)).await;
                        }
                    }
                }
            }
        });

        let cleanup_state = Arc::clone(&state);
        let cleanup_cancel = cancel.clone();
        let cleanup_task = tokio::spawn(async move {
            let Some(ttl) = cleanup_state.ttl() else {
                cleanup_cancel.cancelled().await;
                return;
            };
            let interval_secs = cleanup_state.config.registry.cleanup_interval_secs.max(1);
            let mut ticker = tokio::time::interval(Duration::from_secs(interval_secs));
            ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            ticker.tick().await;
            loop {
                tokio::select! {
                    _ = cleanup_cancel.cancelled() => break,
                    _ = ticker.tick() => {
                        let removed = cleanup_state
                            .registry
                            .lock()
                            .await
                            .remove_expired(Instant::now(), ttl);
                        if removed > 0 {
                            tracing::debug!("LDS 清理了 {removed} 条过期注册记录");
                        }
                    }
                }
            }
        });

        Ok(Self {
            endpoint_url,
            local_addr,
            state,
            cancel,
            accept_task,
            cleanup_task,
        })
    }

    /// 对外公布的 LDS 端点地址。
    pub fn endpoint_url(&self) -> &str {
        &self.endpoint_url
    }

    /// 实际监听地址（端口设为 0 时这里是系统分配的端口）。
    pub fn local_addr(&self) -> SocketAddr {
        self.local_addr
    }

    /// 当前注册表中在线服务的只读快照（按注册先后排序），供 LDS TUI 展示。
    pub async fn registered_servers(&self) -> Vec<RegisteredServerEntry> {
        self.state.registry.lock().await.snapshot()
    }

    /// 取消监听与清理任务并等待退出。
    pub async fn shutdown(self) {
        self.cancel.cancel();
        let _ = self.accept_task.await;
        let _ = self.cleanup_task.await;
    }
}

async fn resolve_bind_addr(config: &LdsServiceConfig) -> Result<SocketAddr> {
    let host = config.server.host.trim();
    let port = config.server.port;
    if let Ok(ip) = host.parse::<std::net::IpAddr>() {
        return Ok(SocketAddr::new(ip, port));
    }
    let mut addrs = lookup_host((host, port))
        .await
        .with_context(|| format!("解析 LDS 监听主机 {host} 失败"))?;
    addrs
        .next()
        .ok_or_else(|| anyhow!("LDS 监听主机 {host} 没有可用地址"))
}
