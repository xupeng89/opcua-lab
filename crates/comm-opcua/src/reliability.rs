//! Connection reliability primitives shared by the OPC UA client and TUI layers.
//!
//! This module intentionally does not own an AsyncClient. It models observable
//! connection state and retry policy so transport code can drive it explicitly.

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
    fn stopped_state_is_explicit() {
        let mut state = ConnectionStateMachine::new();
        state.stop();
        assert_eq!(state.snapshot().phase, ConnectionPhase::Stopped);
    }
}
