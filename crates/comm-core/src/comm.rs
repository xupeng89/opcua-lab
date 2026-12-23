//! 协议无关的通信通用抽象。
//!
//! 本模块刻意不依赖任何协议库（包括 async-opcua / rumqttc 等具体协议库）：
//! - [`ConnectionState`] / [`ConnectionStatus`]：所有协议驱动共享的连接生命周期状态；
//! - [`CommunicationEvent`]：面向业务层/诊断层的统一事件；
//! - [`HealthStatus`]：连接与数据源健康度；
//! - [`DataSource`] / [`DataSourceError`]：统一数据接口与错误分类；
//! - [`PointTimestamp`]：协议无关的时间戳包装。
//!
//! 具体协议（OPC UA / MQTT / Modbus）只能在本模块的抽象之上做适配，
//! 不得把协议专属类型泄漏进 `comm-core`。

use crate::{PointQuality, PointValue};
use std::{
    fmt,
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use thiserror::Error;

/// 连接生命周期状态。
///
/// 状态转换规则：
/// - `Disconnected -> Connecting`（首次连接或显式重连）
/// - `Connecting -> Connected`（握手、安全通道、会话激活全部成功）
/// - `Connecting -> Failed`（重试耗尽或不可恢复错误，如配置/证书校验失败）
/// - `Connecting -> Disconnected`（主动取消 / 优雅关闭）
/// - `Connected -> Reconnecting`（检测到断线且允许重连）
/// - `Connected -> Closing`（主动关闭）
/// - `Reconnecting -> Connected`（会话恢复成功）
/// - `Reconnecting -> Failed`（重试耗尽或不可恢复错误）
/// - `Reconnecting -> Closing` / `Closing -> Disconnected`
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ConnectionState {
    Disconnected,
    Connecting,
    Connected,
    Reconnecting,
    Closing,
    Failed,
}

impl ConnectionState {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Disconnected => "disconnected",
            Self::Connecting => "connecting",
            Self::Connected => "connected",
            Self::Reconnecting => "reconnecting",
            Self::Closing => "closing",
            Self::Failed => "failed",
        }
    }

    #[must_use]
    pub const fn is_terminal(self) -> bool {
        matches!(self, Self::Disconnected | Self::Failed)
    }
}

impl fmt::Display for ConnectionState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// 连接状态快照（展示/诊断用，不持有协议句柄）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConnectionStatus {
    pub connection_id: String,
    pub endpoint: String,
    pub state: ConnectionState,
    /// 最近一次错误（成功连接后清空）。
    pub last_error: Option<String>,
    /// 当前重连尝试次数（`Connected`/`Disconnected` 时为 0）。
    pub retry_attempt: u32,
    /// 下一次重连等待时间（仅 `Reconnecting` 有意义）。
    pub next_retry_in: Option<Duration>,
    /// 状态变化时刻。
    pub changed_at: SystemTime,
}

impl ConnectionStatus {
    #[must_use]
    pub fn new(connection_id: impl Into<String>, endpoint: impl Into<String>) -> Self {
        Self {
            connection_id: connection_id.into(),
            endpoint: endpoint.into(),
            state: ConnectionState::Disconnected,
            last_error: None,
            retry_attempt: 0,
            next_retry_in: None,
            changed_at: SystemTime::now(),
        }
    }

    #[must_use]
    pub fn is_connected(&self) -> bool {
        self.state == ConnectionState::Connected
    }
}

/// 健康度。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HealthStatus {
    Healthy,
    Degraded(String),
    Unhealthy(String),
}

impl HealthStatus {
    #[must_use]
    pub fn is_healthy(&self) -> bool {
        matches!(self, Self::Healthy)
    }
}

/// 协议无关的点位时间戳。
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct PointTimestamp(SystemTime);

impl PointTimestamp {
    #[must_use]
    pub fn now() -> Self {
        Self(SystemTime::now())
    }

    #[must_use]
    pub const fn from_system(time: SystemTime) -> Self {
        Self(time)
    }

    #[must_use]
    pub const fn as_system(&self) -> SystemTime {
        self.0
    }

    #[must_use]
    pub fn unix_nanos(&self) -> u128 {
        self.0
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos())
    }
}

impl From<SystemTime> for PointTimestamp {
    fn from(value: SystemTime) -> Self {
        Self(value)
    }
}

impl From<PointTimestamp> for SystemTime {
    fn from(value: PointTimestamp) -> Self {
        value.0
    }
}

/// 通信错误分类（协议层错误应映射到这里，再向业务层暴露）。
#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum DataSourceError {
    #[error("未连接: {0}")]
    NotConnected(String),
    #[error("连接超时: {0}")]
    Timeout(String),
    #[error("安全校验失败: {0}")]
    Security(String),
    #[error("认证失败: {0}")]
    Authentication(String),
    #[error("权限不足: {0}")]
    PermissionDenied(String),
    #[error("协议错误: {0}")]
    Protocol(String),
    #[error("点位不存在: {0}")]
    NotFound(String),
    #[error("点位不可写: {0}")]
    NotWritable(String),
    #[error("数据类型不匹配: {0}")]
    TypeMismatch(String),
    #[error("数值越界: {0}")]
    OutOfRange(String),
    #[error("不支持的能力: {0}")]
    Unsupported(String),
    #[error("配置错误: {0}")]
    Configuration(String),
    #[error("连接已关闭: {0}")]
    Shutdown(String),
    #[error("其它错误: {0}")]
    Other(String),
}

impl DataSourceError {
    /// 是否值得重试（连接/超时类）。
    #[must_use]
    pub const fn is_retryable(&self) -> bool {
        matches!(self, Self::NotConnected(_) | Self::Timeout(_))
    }

    /// 是否属于安全/认证类错误（不可静默降级）。
    #[must_use]
    pub const fn is_security(&self) -> bool {
        matches!(self, Self::Security(_) | Self::Authentication(_))
    }
}

/// 协议驱动与业务层通信的统一数据接口。
///
/// 各协议（OPC UA / MQTT / Modbus）实现该 trait 的适配器只负责暴露
/// 连接状态、健康度和点位读写；业务层不感知底层协议对象（如 Session）。
pub trait DataSource: Send + Sync {
    /// 连接/数据源标识。
    fn id(&self) -> &str;

    /// 当前连接状态快照。
    fn connection_status(&self) -> ConnectionStatus;

    /// 当前健康度。
    fn health(&self) -> HealthStatus;

    /// 读取点位当前值（非阻塞、返回快照）。
    fn read_point(&self, point_id: &str) -> Result<PointValue, DataSourceError>;

    /// 写入点位值。
    fn write_point(&self, point_id: &str, value: PointValue) -> Result<(), DataSourceError>;
}

/// 统一通信事件（业务层/诊断层消费）。
#[derive(Debug, Clone)]
pub enum CommunicationEvent {
    ConnectionChanged {
        connection_id: String,
        status: ConnectionStatus,
    },
    DataChanged {
        connection_id: String,
        point_id: String,
        value: Option<PointValue>,
        quality: PointQuality,
        source_timestamp: Option<PointTimestamp>,
        server_timestamp: Option<PointTimestamp>,
        status_code: Option<u32>,
    },
    HealthChanged {
        connection_id: String,
        health: HealthStatus,
    },
    Error {
        connection_id: String,
        error: DataSourceError,
    },
}

/// 计算单调递增的毫秒时间戳（用于诊断展示）。
#[must_use]
pub fn unix_millis(time: SystemTime) -> u128 {
    time.duration_since(UNIX_EPOCH)
        .map_or(0, |duration| duration.as_millis())
}
