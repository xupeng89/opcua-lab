//! OPC UA Method 调用：超时、错误码归类与业务错误。
//!
//! 协议层不自动重试：方法可能有副作用，重试必须由调用方（TUI）在确认
//! `idempotent` 后自行决定。这里只保证“超时即失败”，不会在后台继续等待。

use open62541::{AsyncClient, Error, ua};
use std::time::Duration;
use thiserror::Error;

/// 默认调用超时；与 P1 契约一致，可在 TUI 配置层覆盖。
pub const DEFAULT_CALL_TIMEOUT: Duration = Duration::from_secs(5);

/// 方法调用失败的稳定分类；TUI 与上层业务按此分支，不解析文本。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MethodCallFailure {
    /// 客户端等待超时，服务端可能仍在执行；不自动重试。
    Timeout,
    /// 参数个数不匹配。
    ArgumentsMissing,
    /// 参数类型与 `InputArguments` 不匹配。
    TypeMismatch,
    /// 参数越界（含 UInt32 收窄失败）。
    OutOfRange,
    /// 当前角色不可调用该方法。
    AccessDenied,
    /// 方法不存在或不可执行。
    NotExecutable,
    /// 服务端内部错误。
    Internal,
    /// 其他服务端拒绝。
    Other,
}

#[derive(Debug, Error)]
pub enum MethodCallError {
    #[error("方法调用超时（{timeout:?}）")]
    Timeout { timeout: Duration },

    #[error("方法调用被拒绝: {failure:?}（{status:?}）")]
    Rejected {
        status: ua::StatusCode,
        failure: MethodCallFailure,
    },

    #[error(transparent)]
    Protocol(#[from] Error),
}

impl MethodCallError {
    /// 调用失败分类；协议层错误归入 [`MethodCallFailure::Other`]。
    #[must_use]
    pub fn failure(&self) -> MethodCallFailure {
        match self {
            Self::Timeout { .. } => MethodCallFailure::Timeout,
            Self::Rejected { failure, .. } => *failure,
            Self::Protocol(_) => MethodCallFailure::Other,
        }
    }

    /// 服务端返回的 OPC UA 状态码；超时与客户端内部错误为 `None`。
    #[must_use]
    pub fn status_code(&self) -> Option<ua::StatusCode> {
        match self {
            Self::Rejected { status, .. } => Some(status.clone()),
            Self::Timeout { .. } | Self::Protocol(_) => None,
        }
    }
}

/// 调用方法并返回输出参数；超时返回 [`MethodCallError::Timeout`]。
pub async fn call_method(
    client: &AsyncClient,
    object_id: &ua::NodeId,
    method_id: &ua::NodeId,
    input_arguments: &[ua::Variant],
    timeout: Duration,
) -> Result<Vec<ua::Variant>, MethodCallError> {
    match tokio::time::timeout(
        timeout,
        client.call_method(object_id, method_id, input_arguments),
    )
    .await
    {
        Err(_) => Err(MethodCallError::Timeout { timeout }),
        Ok(Ok(outputs)) => Ok(outputs),
        Ok(Err(error)) => Err(classify(error)),
    }
}

/// 使用 [`DEFAULT_CALL_TIMEOUT`] 的便捷入口。
pub async fn call_method_with_default_timeout(
    client: &AsyncClient,
    object_id: &ua::NodeId,
    method_id: &ua::NodeId,
    input_arguments: &[ua::Variant],
) -> Result<Vec<ua::Variant>, MethodCallError> {
    call_method(
        client,
        object_id,
        method_id,
        input_arguments,
        DEFAULT_CALL_TIMEOUT,
    )
    .await
}

fn classify(error: Error) -> MethodCallError {
    let status = error.status_code();
    let failure = if status == ua::StatusCode::BADARGUMENTSMISSING {
        MethodCallFailure::ArgumentsMissing
    } else if status == ua::StatusCode::BADTYPEMISMATCH
        || status == ua::StatusCode::BADINVALIDARGUMENT
    {
        // open62541 在进入 MethodCallback 前会按 InputArguments 做类型检查，
        // 类型不符时返回 BadInvalidArgument（逐参数结果里再细分），不是 BadTypeMismatch。
        MethodCallFailure::TypeMismatch
    } else if status == ua::StatusCode::BADOUTOFRANGE {
        MethodCallFailure::OutOfRange
    } else if status == ua::StatusCode::BADUSERACCESSDENIED {
        MethodCallFailure::AccessDenied
    } else if status == ua::StatusCode::BADNOTEXECUTABLE
        || status == ua::StatusCode::BADMETHODINVALID
    {
        MethodCallFailure::NotExecutable
    } else if status == ua::StatusCode::BADINTERNALERROR {
        MethodCallFailure::Internal
    } else {
        MethodCallFailure::Other
    };

    match error {
        Error::Server(_) => MethodCallError::Rejected { status, failure },
        Error::Internal(message) => MethodCallError::Protocol(Error::Internal(message)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn server_statuses_map_to_stable_failures() {
        let cases = [
            (
                ua::StatusCode::BADARGUMENTSMISSING,
                MethodCallFailure::ArgumentsMissing,
            ),
            (
                ua::StatusCode::BADTYPEMISMATCH,
                MethodCallFailure::TypeMismatch,
            ),
            (ua::StatusCode::BADOUTOFRANGE, MethodCallFailure::OutOfRange),
            (
                ua::StatusCode::BADUSERACCESSDENIED,
                MethodCallFailure::AccessDenied,
            ),
            (
                ua::StatusCode::BADNOTEXECUTABLE,
                MethodCallFailure::NotExecutable,
            ),
            (
                ua::StatusCode::BADINTERNALERROR,
                MethodCallFailure::Internal,
            ),
        ];

        for (status, expected) in cases {
            let error = classify(Error::Server(status));
            assert_eq!(error.failure(), expected);
        }
    }

    #[test]
    fn internal_error_is_not_reported_as_server_status() {
        let error = classify(Error::Internal("boom"));
        assert_eq!(error.failure(), MethodCallFailure::Other);
        assert!(error.status_code().is_none());
    }
}
