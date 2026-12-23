//! 事件订阅公共类型（async-opcua 迁移期受限实现）。
//!
//! 说明：事件订阅依赖 async-opcua 的 EventFilter / MonitoredItem 事件能力；当前版本
//! 先保留类型与调用形状，`EventSession::start` 明确返回 Unsupported，`discover_event_sources`
//! 返回空列表，等待后续按 async-opcua 事件 API 完整实现（见迁移报告 04/08 的未实现清单）。

use crate::client::{ClientHandle, NodeRef};
use anyhow::{Result, bail};
use std::num::NonZeroU32;
use std::time::{Duration, SystemTime};
use tokio::sync::mpsc;

/// 一条已解析的 OPC UA 事件。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EventNotification {
    pub event_id: String,
    pub event_id_bytes: Vec<u8>,
    pub event_type: String,
    pub source_name: String,
    pub severity: u16,
    pub time: Option<SystemTime>,
    pub receive_time: Option<SystemTime>,
    pub message: String,
    pub extra_fields: Vec<(String, String)>,
    pub raw_fields: Vec<String>,
}

impl EventNotification {
    /// Events 面板单行：`[HH:MM:SS] source message (severity)`。
    pub fn summary(&self) -> String {
        let time = self
            .time
            .and_then(|time| time.duration_since(SystemTime::UNIX_EPOCH).ok())
            .map(|elapsed| {
                let secs = elapsed.as_secs() % 86_400;
                format!(
                    "{:02}:{:02}:{:02}",
                    secs / 3_600,
                    (secs % 3_600) / 60,
                    secs % 60
                )
            })
            .unwrap_or_else(|| "--:--:--".into());
        let base = format!(
            "[{time}] {} {} (severity {})",
            self.source_name, self.message, self.severity
        );
        if self.extra_fields.is_empty() {
            base
        } else {
            let extras = self
                .extra_fields
                .iter()
                .map(|(name, value)| format!("{name}={value}"))
                .collect::<Vec<_>>()
                .join(", ");
            format!("{base} | {extras}")
        }
    }
}

/// 事件订阅参数。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EventOptions {
    pub publishing_interval: Duration,
    pub queue_size: u32,
    pub lifetime_count: u32,
    pub max_keep_alive_count: NonZeroU32,
    pub min_severity: u16,
    pub extra_fields: Vec<String>,
}

impl Default for EventOptions {
    fn default() -> Self {
        Self {
            publishing_interval: Duration::from_millis(500),
            queue_size: 100,
            lifetime_count: 10_000,
            max_keep_alive_count: NonZeroU32::new(10).expect("10 非零"),
            min_severity: 0,
            extra_fields: Vec::new(),
        }
    }
}

impl EventOptions {
    #[must_use]
    pub const fn allows(&self, severity: u16) -> bool {
        severity >= self.min_severity
    }
}

/// 发现具有 EventNotifier 的事件源节点（当前版本尚未实现事件能力，返回空列表）。
pub async fn discover_event_sources<N>(_client: &ClientHandle, _candidates: &[N]) -> Vec<NodeRef>
where
    N: Into<NodeRef> + Clone,
{
    Vec::new()
}

/// 事件订阅会话（当前版本受限占位）。
pub struct EventSession {
    _private: (),
}

impl EventSession {
    pub async fn start(
        _client: &ClientHandle,
        _source: &NodeRef,
        _tx: mpsc::UnboundedSender<EventNotification>,
        _options: EventOptions,
    ) -> Result<Self> {
        bail!("async-opcua 迁移版本尚未实现事件订阅（EventFilter / 事件 MonitoredItem）")
    }

    pub async fn shutdown(self) -> Result<()> {
        Ok(())
    }
}
