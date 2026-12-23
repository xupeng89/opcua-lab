//! Connection reliability primitives shared by the OPC UA client and TUI layers.
//!
//! This module intentionally does not own an AsyncClient. It models observable
//! connection state and retry policy so transport code can drive it explicitly.

use anyhow::{Context, Result};
use comm_config::ReliabilityConfig;
use comm_core::FreshnessPolicy;
use std::time::{Duration, Instant};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConnectionPhase {
    Stopped,
    Disconnected,
    Connecting,
    Connected,
    Degraded,
    Reconnecting,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConnectionSnapshot {
    pub phase: ConnectionPhase,
    pub attempt: u64,
    pub consecutive_failures: u32,
    pub last_error: Option<String>,
    pub connected_for: Option<Duration>,
    pub retry_in: Option<Duration>,
}

#[derive(Debug, Clone, Copy)]
pub struct RetryPolicy {
    pub initial_delay: Duration,
    pub max_delay: Duration,
    /// Exponential multiplier. Values below 2 are normalized to 2.
    pub multiplier: u32,
}

impl Default for RetryPolicy {
    fn default() -> Self {
        Self {
            initial_delay: Duration::from_secs(1),
            max_delay: Duration::from_secs(30),
            multiplier: 2,
        }
    }
}

impl RetryPolicy {
    /// Calculate a capped exponential delay. `failed_attempt` starts at 1.
    pub fn delay_for(&self, failed_attempt: u64) -> Duration {
        let multiplier = self.multiplier.max(2);
        let mut delay = self.initial_delay;
        for _ in 1..failed_attempt.max(1) {
            delay = delay
                .checked_mul(multiplier)
                .unwrap_or(self.max_delay)
                .min(self.max_delay);
            if delay >= self.max_delay {
                break;
            }
        }
        delay.min(self.max_delay)
    }
}

/// 连接与心跳的时间参数，来自 `[connections.opcua.reliability]` 或内置默认值。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReliabilitySettings {
    pub connect_timeout: Duration,
    pub probe_timeout: Duration,
    pub heartbeat_interval: Duration,
    pub heartbeat_timeout: Duration,
    pub max_heartbeat_failures: u32,
    /// 陈旧判定时效；上层展示与降级共用同一份策略，避免两处阈值不同步。
    pub stale_after: FreshnessPolicy,
    /// 心跳判定断线后等待底层自动重连 + 会话重激活的宽限。
    pub session_recovery: Duration,
}

impl Default for ReliabilitySettings {
    fn default() -> Self {
        Self {
            connect_timeout: Duration::from_secs(5),
            probe_timeout: Duration::from_secs(4),
            heartbeat_interval: Duration::from_secs(3),
            heartbeat_timeout: Duration::from_secs(2),
            max_heartbeat_failures: 2,
            stale_after: FreshnessPolicy::DEFAULT,
            session_recovery: Duration::from_secs(5),
        }
    }
}

impl ReliabilitySettings {
    /// 从配置构建；缺省段沿用默认值，零值或非法组合直接报错。
    pub fn from_config(config: Option<&ReliabilityConfig>) -> Result<Self> {
        let Some(config) = config else {
            return Ok(Self::default());
        };

        anyhow::ensure!(
            config.connect_timeout_ms > 0,
            "reliability.connect_timeout_ms 必须大于 0"
        );
        anyhow::ensure!(
            config.probe_timeout_ms > 0,
            "reliability.probe_timeout_ms 必须大于 0"
        );
        anyhow::ensure!(
            config.heartbeat_interval_ms > 0,
            "reliability.heartbeat_interval_ms 必须大于 0"
        );
        anyhow::ensure!(
            config.heartbeat_timeout_ms > 0,
            "reliability.heartbeat_timeout_ms 必须大于 0"
        );
        anyhow::ensure!(
            config.max_heartbeat_failures >= 1,
            "reliability.max_heartbeat_failures 必须至少为 1"
        );
        let stale_after = FreshnessPolicy::from_millis(config.stale_after_ms)
            .context("reliability.stale_after_ms 必须大于 0")?;
        anyhow::ensure!(
            config.session_recovery_ms > 0,
            "reliability.session_recovery_ms 必须大于 0"
        );

        Ok(Self {
            connect_timeout: Duration::from_millis(config.connect_timeout_ms),
            probe_timeout: Duration::from_millis(config.probe_timeout_ms),
            heartbeat_interval: Duration::from_millis(config.heartbeat_interval_ms),
            heartbeat_timeout: Duration::from_millis(config.heartbeat_timeout_ms),
            max_heartbeat_failures: config.max_heartbeat_failures,
            stale_after,
            session_recovery: Duration::from_millis(config.session_recovery_ms),
        })
    }
}

#[derive(Debug)]
pub struct ConnectionStateMachine {
    phase: ConnectionPhase,
    attempt: u64,
    consecutive_failures: u32,
    last_error: Option<String>,
    connected_at: Option<Instant>,
    retry_at: Option<Instant>,
}

impl Default for ConnectionStateMachine {
    fn default() -> Self {
        Self::new()
    }
}

impl ConnectionStateMachine {
    pub fn new() -> Self {
        Self {
            phase: ConnectionPhase::Disconnected,
            attempt: 0,
            consecutive_failures: 0,
            last_error: None,
            connected_at: None,
            retry_at: None,
        }
    }

    /// Call immediately before each new connection attempt.
    pub fn begin_connect(&mut self) {
        self.attempt = self.attempt.saturating_add(1);
        self.phase = ConnectionPhase::Connecting;
        self.connected_at = None;
        self.retry_at = None;
    }

    /// A successful endpoint probe / session establishment clears failure state.
    pub fn connected(&mut self) {
        self.phase = ConnectionPhase::Connected;
        self.consecutive_failures = 0;
        self.last_error = None;
        self.connected_at = Some(Instant::now());
        self.retry_at = None;
    }

    /// A successful heartbeat restores a degraded connection.
    pub fn probe_succeeded(&mut self) {
        if matches!(
            self.phase,
            ConnectionPhase::Connected | ConnectionPhase::Degraded
        ) {
            self.phase = ConnectionPhase::Connected;
            self.consecutive_failures = 0;
            self.last_error = None;
        }
    }

    /// Record a failed heartbeat. The connection becomes degraded until the
    /// configured threshold is reached; caller then decides to tear it down.
    pub fn probe_failed(&mut self, error: impl Into<String>) {
        self.consecutive_failures = self.consecutive_failures.saturating_add(1);
        self.last_error = Some(error.into());
        self.phase = ConnectionPhase::Degraded;
    }

    /// Mark the current session lost and schedule the next retry.
    pub fn connection_lost(&mut self, error: impl Into<String>, policy: RetryPolicy) -> Duration {
        // A heartbeat failure may already have incremented the counter. Do not
        // count the same outage twice when the caller finally tears the session down.
        if self.phase != ConnectionPhase::Degraded {
            self.consecutive_failures = self.consecutive_failures.saturating_add(1);
        }
        self.last_error = Some(error.into());
        self.phase = ConnectionPhase::Reconnecting;
        self.connected_at = None;
        let delay = policy.delay_for(u64::from(self.consecutive_failures.max(1)));
        self.retry_at = Some(Instant::now() + delay);
        delay
    }

    pub fn mark_disconnected(&mut self, error: Option<String>) {
        self.phase = ConnectionPhase::Disconnected;
        self.last_error = error;
        self.connected_at = None;
        self.retry_at = None;
    }

    pub fn stop(&mut self) {
        self.phase = ConnectionPhase::Stopped;
        self.connected_at = None;
        self.retry_at = None;
    }

    pub fn snapshot(&self) -> ConnectionSnapshot {
        let now = Instant::now();
        ConnectionSnapshot {
            phase: self.phase,
            attempt: self.attempt,
            consecutive_failures: self.consecutive_failures,
            last_error: self.last_error.clone(),
            connected_for: self
                .connected_at
                .map(|at| now.saturating_duration_since(at)),
            retry_in: self.retry_at.map(|at| at.saturating_duration_since(now)),
        }
    }
}

/// 心跳判定断线后，等 open62541 自己重连并重激活会话。
///
/// 成立的前提是客户端对象不销毁：通道断开时 open62541 把会话状态退回
/// `CREATED`，重连后发 `ActivateSession` 复用原会话，服务端订阅与本地监控项
/// 都不需要重建。服务端重启则会话无法重激活，调用方会在订阅任务结束时重建。
///
/// `expected_token` 是断线前的会话认证 token：服务端重启会新建会话、token 变化，
/// 此时立即返回 `false` 让调用方重建订阅，而不是把旧订阅挂在死会话上等超时。
///
/// 返回 `true` 表示原会话已 `ACTIVATED`、一次探测读成功，且 token 未变。
pub(crate) async fn wait_for_reconnection(
    client: &open62541::AsyncClient,
    settings: ReliabilitySettings,
    expected_token: Option<&str>,
) -> bool {
    let deadline = tokio::time::Instant::now() + settings.session_recovery;
    let probe_interval = settings
        .heartbeat_interval
        .min(std::time::Duration::from_secs(1));

    loop {
        if tokio::time::Instant::now() >= deadline {
            return false;
        }
        tokio::time::sleep(probe_interval).await;

        if !client.state().session_state.is_activated() {
            continue;
        }
        let probe = tokio::time::timeout(
            settings.heartbeat_timeout,
            client.read_value(&open62541::ua::NodeId::numeric(
                0,
                crate::SERVER_STATUS_STATE_NODE_ID,
            )),
        )
        .await;
        if probe.is_ok_and(|result| result.is_ok()) {
            return match (
                client.session_token_fingerprint().as_deref(),
                expected_token,
            ) {
                (Some(current), Some(expected)) => current == expected,
                _ => false,
            };
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn connection_lifecycle_resets_failure_state() {
        let mut state = ConnectionStateMachine::new();
        assert_eq!(state.snapshot().phase, ConnectionPhase::Disconnected);

        state.begin_connect();
        assert_eq!(state.snapshot().phase, ConnectionPhase::Connecting);
        assert_eq!(state.snapshot().attempt, 1);

        state.connected();
        assert_eq!(state.snapshot().phase, ConnectionPhase::Connected);
        assert_eq!(state.snapshot().consecutive_failures, 0);

        state.probe_failed("timeout");
        assert_eq!(state.snapshot().phase, ConnectionPhase::Degraded);
        assert_eq!(state.snapshot().consecutive_failures, 1);

        state.probe_succeeded();
        let snapshot = state.snapshot();
        assert_eq!(snapshot.phase, ConnectionPhase::Connected);
        assert_eq!(snapshot.consecutive_failures, 0);
        assert!(snapshot.last_error.is_none());
    }

    #[test]
    fn retry_delay_is_exponential_and_capped() {
        let policy = RetryPolicy {
            initial_delay: Duration::from_secs(1),
            max_delay: Duration::from_secs(8),
            multiplier: 2,
        };
        assert_eq!(policy.delay_for(1), Duration::from_secs(1));
        assert_eq!(policy.delay_for(2), Duration::from_secs(2));
        assert_eq!(policy.delay_for(3), Duration::from_secs(4));
        assert_eq!(policy.delay_for(4), Duration::from_secs(8));
        assert_eq!(policy.delay_for(10), Duration::from_secs(8));
    }

    /// 默认策略的退避上限固定为 30s：长时间断线后不会无限增长。
    #[test]
    fn default_retry_delay_is_capped_at_thirty_seconds() {
        let policy = RetryPolicy::default();
        assert_eq!(policy.delay_for(1), Duration::from_secs(1));
        assert_eq!(policy.delay_for(2), Duration::from_secs(2));
        assert_eq!(policy.delay_for(3), Duration::from_secs(4));
        assert_eq!(policy.delay_for(4), Duration::from_secs(8));
        assert_eq!(policy.delay_for(5), Duration::from_secs(16));
        assert_eq!(policy.delay_for(6), Duration::from_secs(30));
        assert_eq!(policy.delay_for(u64::MAX), Duration::from_secs(30));
    }

    #[test]
    fn lost_connection_exposes_retry_and_error() {
        let mut state = ConnectionStateMachine::new();
        state.begin_connect();
        state.connected();
        let delay = state.connection_lost("heartbeat timeout", RetryPolicy::default());
        let snapshot = state.snapshot();
        assert_eq!(snapshot.phase, ConnectionPhase::Reconnecting);
        assert_eq!(snapshot.last_error.as_deref(), Some("heartbeat timeout"));
        assert!(snapshot.retry_in.is_some());
        assert_eq!(delay, Duration::from_secs(1));
    }

    #[test]
    fn reliability_settings_follow_config_and_validate() {
        assert_eq!(
            ReliabilitySettings::from_config(None).unwrap(),
            ReliabilitySettings::default()
        );

        let config = ReliabilityConfig {
            connect_timeout_ms: 1_000,
            probe_timeout_ms: 500,
            heartbeat_interval_ms: 2_000,
            heartbeat_timeout_ms: 800,
            max_heartbeat_failures: 3,
            stale_after_ms: 15_000,
            session_recovery_ms: 20_000,
        };
        let settings = ReliabilitySettings::from_config(Some(&config)).unwrap();
        assert_eq!(settings.connect_timeout, Duration::from_millis(1_000));
        assert_eq!(settings.probe_timeout, Duration::from_millis(500));
        assert_eq!(settings.heartbeat_interval, Duration::from_millis(2_000));
        assert_eq!(settings.heartbeat_timeout, Duration::from_millis(800));
        assert_eq!(settings.max_heartbeat_failures, 3);
        assert_eq!(settings.stale_after.stale_after(), Duration::from_secs(15));

        let zero_stale = ReliabilityConfig {
            stale_after_ms: 0,
            ..config.clone()
        };
        assert!(ReliabilitySettings::from_config(Some(&zero_stale)).is_err());

        let invalid = ReliabilityConfig {
            heartbeat_interval_ms: 0,
            ..config.clone()
        };
        assert!(ReliabilitySettings::from_config(Some(&invalid)).is_err());

        let no_failures = ReliabilityConfig {
            max_heartbeat_failures: 0,
            ..config
        };
        assert!(ReliabilitySettings::from_config(Some(&no_failures)).is_err());
    }

    #[test]
    fn stopped_state_is_explicit() {
        let mut state = ConnectionStateMachine::new();
        state.stop();
        assert_eq!(state.snapshot().phase, ConnectionPhase::Stopped);
    }
}
