//! OPC UA 错误分类与统一转换。
//!
//! 目标：连接、安全、认证、服务状态（Bad Status）、超时、配置等错误必须有明确语义，
//! 不允许把服务端 Bad Status 伪装为成功，也不允许把安全失败静默降级为普通断线。

use comm_core::{ConnectionState, DataSourceError};
use opcua::types::StatusCode;
use std::fmt;

/// 业务层统一错误类型。
#[derive(Debug, Clone)]
pub enum OpcuaError {
    /// 配置/参数错误（不可重试）。
    Configuration(String),
    /// 连接建立失败（网络、端点不可达等）。
    Connect { endpoint: String, message: String },
    /// 请求/连接超时。
    Timeout(String),
    /// 安全通道/证书校验失败（不可降级）。
    Security(String),
    /// 用户认证失败。
    Authentication(String),
    /// 权限不足（用户已认证但无权执行）。
    PermissionDenied(String),
    /// 连接尚未建立或已失效。
    NotConnected(String),
    /// 服务端返回的 Bad StatusCode。
    Status { code: StatusCode, context: String },
    /// 当前版本/配置不支持的功能。
    Unsupported(String),
    /// 生命周期正在关闭或已关闭。
    Shutdown(String),
    /// 协议/内部错误。
    Internal(String),
}

pub type Result<T, E = OpcuaError> = std::result::Result<T, E>;

impl OpcuaError {
    /// 从 `StatusCode` 构造带上下文的错误。
    pub fn status(code: StatusCode, context: impl Into<String>) -> Self {
        Self::Status {
            code,
            context: context.into(),
        }
    }

    /// 状态码是否属于安全/证书错误。
    pub fn is_security_status(code: StatusCode) -> bool {
        matches!(
            code,
            StatusCode::BadCertificateInvalid
                | StatusCode::BadSecurityChecksFailed
                | StatusCode::BadCertificatePolicyCheckFailed
                | StatusCode::BadCertificateTimeInvalid
                | StatusCode::BadCertificateIssuerTimeInvalid
                | StatusCode::BadCertificateHostNameInvalid
                | StatusCode::BadCertificateUriInvalid
                | StatusCode::BadCertificateUseNotAllowed
                | StatusCode::BadCertificateIssuerUseNotAllowed
                | StatusCode::BadCertificateUntrusted
                | StatusCode::BadCertificateRevocationUnknown
                | StatusCode::BadCertificateIssuerRevocationUnknown
                | StatusCode::BadCertificateRevoked
                | StatusCode::BadCertificateIssuerRevoked
                | StatusCode::BadCertificateChainIncomplete
                | StatusCode::BadSecurityModeRejected
                | StatusCode::BadSecurityPolicyRejected
                | StatusCode::BadSecurityModeInsufficient
        )
    }

    /// 状态码是否属于身份认证错误。
    pub fn is_auth_status(code: StatusCode) -> bool {
        matches!(
            code,
            StatusCode::BadUserAccessDenied
                | StatusCode::BadIdentityTokenInvalid
                | StatusCode::BadIdentityTokenRejected
        )
    }

    /// 是否为可重试的连接类错误。
    pub fn is_retryable(&self) -> bool {
        matches!(
            self,
            Self::Connect { .. } | Self::Timeout(_) | Self::NotConnected(_)
        )
    }

    /// 映射到 `comm-core` 的统一错误分类。
    pub fn to_data_source_error(&self) -> DataSourceError {
        match self {
            Self::Configuration(message) => DataSourceError::Configuration(message.clone()),
            Self::Connect { endpoint, message } => {
                DataSourceError::NotConnected(format!("{endpoint}: {message}"))
            }
            Self::Timeout(message) => DataSourceError::Timeout(message.clone()),
            Self::Security(message) => DataSourceError::Security(message.clone()),
            Self::Authentication(message) => DataSourceError::Authentication(message.clone()),
            Self::PermissionDenied(message) => DataSourceError::PermissionDenied(message.clone()),
            Self::NotConnected(message) => DataSourceError::NotConnected(message.clone()),
            Self::Status { code, context } => {
                let detail = format!("{code} ({context})");
                if Self::is_security_status(*code) {
                    DataSourceError::Security(detail)
                } else if Self::is_auth_status(*code) {
                    DataSourceError::Authentication(detail)
                } else if *code == StatusCode::BadNotWritable
                    || *code == StatusCode::BadUserAccessDenied
                {
                    DataSourceError::NotWritable(detail)
                } else if *code == StatusCode::BadTypeMismatch {
                    DataSourceError::TypeMismatch(detail)
                } else if *code == StatusCode::BadOutOfRange {
                    DataSourceError::OutOfRange(detail)
                } else if *code == StatusCode::BadNodeIdUnknown {
                    DataSourceError::NotFound(detail)
                } else if *code == StatusCode::BadNotImplemented
                    || *code == StatusCode::BadServiceUnsupported
                {
                    DataSourceError::Unsupported(detail)
                } else {
                    DataSourceError::Protocol(detail)
                }
            }
            Self::Unsupported(message) => DataSourceError::Unsupported(message.clone()),
            Self::Shutdown(message) => DataSourceError::Shutdown(message.clone()),
            Self::Internal(message) => DataSourceError::Other(message.clone()),
        }
    }

    /// 是否属于安全/认证失败（UI 必须明确展示，不能当成普通断线）。
    pub fn is_security_or_auth(&self) -> bool {
        matches!(
            self,
            Self::Security(_) | Self::Authentication(_) | Self::PermissionDenied(_)
        )
    }
}

impl fmt::Display for OpcuaError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Configuration(message) => write!(f, "配置错误: {message}"),
            Self::Connect { endpoint, message } => write!(f, "连接 {endpoint} 失败: {message}"),
            Self::Timeout(message) => write!(f, "超时: {message}"),
            Self::Security(message) => write!(f, "安全校验失败: {message}"),
            Self::Authentication(message) => write!(f, "认证失败: {message}"),
            Self::PermissionDenied(message) => write!(f, "权限不足: {message}"),
            Self::NotConnected(message) => write!(f, "未连接: {message}"),
            Self::Status { code, context } => write!(f, "服务端返回 {code}: {context}"),
            Self::Unsupported(message) => write!(f, "不支持: {message}"),
            Self::Shutdown(message) => write!(f, "连接已关闭: {message}"),
            Self::Internal(message) => write!(f, "内部错误: {message}"),
        }
    }
}

impl std::error::Error for OpcuaError {}

impl From<DataSourceError> for OpcuaError {
    fn from(value: DataSourceError) -> Self {
        match value {
            DataSourceError::Configuration(message) => Self::Configuration(message),
            DataSourceError::NotConnected(message) => Self::NotConnected(message),
            DataSourceError::Timeout(message) => Self::Timeout(message),
            DataSourceError::Security(message) => Self::Security(message),
            DataSourceError::Authentication(message) => Self::Authentication(message),
            DataSourceError::PermissionDenied(message) => Self::PermissionDenied(message),
            DataSourceError::Protocol(message) => Self::Internal(message),
            DataSourceError::NotFound(message) => Self::Status {
                code: StatusCode::BadNodeIdUnknown,
                context: message,
            },
            DataSourceError::NotWritable(message) => Self::Status {
                code: StatusCode::BadNotWritable,
                context: message,
            },
            DataSourceError::TypeMismatch(message) => Self::Status {
                code: StatusCode::BadTypeMismatch,
                context: message,
            },
            DataSourceError::OutOfRange(message) => Self::Status {
                code: StatusCode::BadOutOfRange,
                context: message,
            },
            DataSourceError::Unsupported(message) => Self::Unsupported(message),
            DataSourceError::Shutdown(message) => Self::Shutdown(message),
            DataSourceError::Other(message) => Self::Internal(message),
        }
    }
}

impl From<anyhow::Error> for OpcuaError {
    fn from(value: anyhow::Error) -> Self {
        Self::Internal(format!("{value:#}"))
    }
}

/// 兼容别名。
pub type Error = OpcuaError;

/// 把连接状态中的错误文本转换为错误对象（用于状态机事件）。
pub fn state_error(state: ConnectionState, message: impl Into<String>) -> OpcuaError {
    let message = message.into();
    match state {
        ConnectionState::Failed => OpcuaError::Connect {
            endpoint: String::new(),
            message,
        },
        ConnectionState::Closing | ConnectionState::Disconnected => OpcuaError::Shutdown(message),
        _ => OpcuaError::NotConnected(message),
    }
}
