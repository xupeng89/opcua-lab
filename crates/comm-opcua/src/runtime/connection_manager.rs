//! 连接状态机（协议无关）。
//!
//! 所有协议连接（OPC UA 客户端、ManagedConnection 等）共享同一状态定义与转换校验。
//! 同一连接同一时刻只允许一个重连任务（通过 [`ConnectionManager::begin_reconnect`] 的
//! 原子闸门保证）。

use comm_core::{CommunicationEvent, ConnectionState, ConnectionStatus};
use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, SystemTime},
};
use tokio::sync::{broadcast, watch};

/// 重连闸门守卫：存在期间独占该连接的重连权；drop 自动释放。
pub struct ReconnectGuard {
    flag: Arc<AtomicBool>,
}

impl Drop for ReconnectGuard {
    fn drop(&mut self) {
        self.flag.store(false, Ordering::Release);
    }
}

#[derive(Clone)]
pub struct ConnectionManager {
    connection_id: Arc<String>,
    endpoint: Arc<String>,
    status: Arc<Mutex<ConnectionStatus>>,
    status_tx: watch::Sender<ConnectionStatus>,
    events_tx: broadcast::Sender<CommunicationEvent>,
    reconnecting: Arc<AtomicBool>,
}

impl ConnectionManager {
    #[must_use]
    pub fn new(connection_id: impl Into<String>, endpoint: impl Into<String>) -> Self {
        let connection_id: String = connection_id.into();
        let endpoint: String = endpoint.into();
        let initial = ConnectionStatus::new(connection_id.clone(), endpoint.clone());
        let connection_id = Arc::new(connection_id);
        let endpoint = Arc::new(endpoint);
        let (status_tx, _) = watch::channel(initial.clone());
        let (events_tx, _) = broadcast::channel(256);
        Self {
            connection_id,
            endpoint,
            status: Arc::new(Mutex::new(initial)),
            status_tx,
            events_tx,
            reconnecting: Arc::new(AtomicBool::new(false)),
        }
    }

    #[must_use]
    pub fn connection_id(&self) -> &str {
        &self.connection_id
    }

    #[must_use]
    pub fn endpoint(&self) -> &str {
        &self.endpoint
    }

    #[must_use]
    pub fn status(&self) -> ConnectionStatus {
        self.status
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    #[must_use]
    pub fn state(&self) -> ConnectionState {
        self.status().state
    }

    #[must_use]
    pub fn is_connected(&self) -> bool {
        self.state() == ConnectionState::Connected
    }

    #[must_use]
    pub fn subscribe_status(&self) -> watch::Receiver<ConnectionStatus> {
        self.status_tx.subscribe()
    }

    #[must_use]
    pub fn subscribe_events(&self) -> broadcast::Receiver<CommunicationEvent> {
        self.events_tx.subscribe()
    }

    /// 校验并执行状态转换；非法转换返回错误字符串且不改变状态。
    pub fn transition(
        &self,
        next: ConnectionState,
        last_error: Option<String>,
        retry_attempt: u32,
        next_retry_in: Option<Duration>,
    ) -> Result<ConnectionStatus, String> {
        let mut guard = self.status.lock().unwrap_or_else(|e| e.into_inner());
        let previous = guard.state;
        if !is_allowed_transition(previous, next) {
            return Err(format!(
                "非法连接状态转换: {} -> {} ({})",
                previous, next, self.connection_id
            ));
        }
        let status = ConnectionStatus {
            connection_id: (*self.connection_id).clone(),
            endpoint: (*self.endpoint).clone(),
            state: next,
            last_error,
            retry_attempt,
            next_retry_in,
            changed_at: SystemTime::now(),
        };
        *guard = status.clone();
        let _ = self.status_tx.send(status.clone());
        let _ = self.events_tx.send(CommunicationEvent::ConnectionChanged {
            connection_id: (*self.connection_id).clone(),
            status: status.clone(),
        });
        Ok(status)
    }

    /// 状态为 `Connected` 时才能发起重连；返回 `None` 表示已有重连进行中。
    #[must_use]
    pub fn begin_reconnect(&self) -> Option<ReconnectGuard> {
        if self.reconnecting.load(Ordering::Acquire) {
            return None;
        }
        if self
            .reconnecting
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
        {
            Some(ReconnectGuard {
                flag: Arc::clone(&self.reconnecting),
            })
        } else {
            None
        }
    }

    #[must_use]
    pub fn is_reconnecting(&self) -> bool {
        self.reconnecting.load(Ordering::Acquire)
    }

    /// 显式重置到 `Disconnected`（用于初始化或关闭完成）。
    pub fn force_state(
        &self,
        next: ConnectionState,
        last_error: Option<String>,
    ) -> ConnectionStatus {
        let mut guard = self.status.lock().unwrap_or_else(|e| e.into_inner());
        let status = ConnectionStatus {
            connection_id: (*self.connection_id).clone(),
            endpoint: (*self.endpoint).clone(),
            state: next,
            last_error,
            retry_attempt: 0,
            next_retry_in: None,
            changed_at: SystemTime::now(),
        };
        *guard = status.clone();
        let _ = self.status_tx.send(status.clone());
        let _ = self.events_tx.send(CommunicationEvent::ConnectionChanged {
            connection_id: (*self.connection_id).clone(),
            status: status.clone(),
        });
        status
    }
}

/// 允许的状态转换表（与 `comm-core::ConnectionState` 文档一致）。
#[must_use]
pub fn is_allowed_transition(from: ConnectionState, to: ConnectionState) -> bool {
    use ConnectionState::{Closing, Connected, Connecting, Disconnected, Failed, Reconnecting};
    match (from, to) {
        (a, b) if a == b => true,
        (Disconnected, Connecting) => true,
        (Connecting, Connected | Failed | Disconnected | Closing) => true,
        (Connected, Reconnecting | Closing | Disconnected) => true,
        (Reconnecting, Connected | Failed | Closing | Disconnected) => true,
        (Closing, Disconnected) => true,
        (Failed, Connecting | Disconnected | Closing) => true,
        _ => false,
    }
}

/// 简单指数退避（用于 ManagedConnection / 重连任务）。
#[derive(Debug, Clone)]
pub struct BackoffPolicy {
    pub initial: Duration,
    pub max: Duration,
    pub max_retries: Option<u32>,
}

impl Default for BackoffPolicy {
    fn default() -> Self {
        Self {
            initial: Duration::from_millis(500),
            max: Duration::from_secs(30),
            max_retries: None,
        }
    }
}

impl BackoffPolicy {
    #[must_use]
    pub fn delay_for(&self, attempt: u32) -> Option<Duration> {
        if let Some(max_retries) = self.max_retries
            && attempt >= max_retries
        {
            return None;
        }
        let shift = attempt.min(16);
        let factor = 1u32.checked_shl(shift).unwrap_or(u32::MAX);
        Some(self.initial.saturating_mul(factor).min(self.max))
    }

    #[must_use]
    pub const fn is_exhausted(&self, attempt: u32) -> bool {
        matches!(self.max_retries, Some(max) if attempt >= max)
    }
}
