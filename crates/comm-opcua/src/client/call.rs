//! OPC UA Method 调用：超时、错误码归类与业务错误。
//!
//! 协议层不自动重试：方法可能有副作用，重试必须由调用方（TUI）在确认
//! `idempotent` 后自行决定。这里只保证“超时即失败”，不会在后台继续等待。

use anyhow::{Context, Result, bail};
use open62541::{Error, ua};
use std::{ops::Deref, time::Duration};
use thiserror::Error;

use crate::client::handle::ClientHandle;
use crate::client::node_ref::NodeRef;
use crate::common::conversion::variant_to_string;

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
    /// 目标点位只读，方法拒绝写入。
    NotWritable,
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

    #[error("方法调用被拒绝: {failure:?}（{status_name} / 0x{status_code:08X}）")]
    Rejected {
        /// 原始 OPC UA StatusCode 数值（已归一化，不暴露协议库类型）。
        status_code: u32,
        /// StatusCode 名称，例如 `BadUserAccessDenied`。
        status_name: String,
        failure: MethodCallFailure,
    },

    #[error("方法调用协议错误: {message}")]
    Protocol { message: String },
}

impl MethodCallError {
    /// 调用失败分类；协议层错误归入 [`MethodCallFailure::Other`]。
    #[must_use]
    pub fn failure(&self) -> MethodCallFailure {
        match self {
            Self::Timeout { .. } => MethodCallFailure::Timeout,
            Self::Rejected { failure, .. } => *failure,
            Self::Protocol { .. } => MethodCallFailure::Other,
        }
    }

    /// 服务端返回的 OPC UA 状态码；超时与客户端内部错误为 `None`。
    #[must_use]
    pub fn status_code(&self) -> Option<u32> {
        match self {
            Self::Rejected { status_code, .. } => Some(*status_code),
            Self::Timeout { .. } | Self::Protocol { .. } => None,
        }
    }
}

/// 已解析的方法输入参数值；内部持有 UA `Variant`，上层只负责传递与展示。
#[derive(Debug, Clone, Default)]
pub struct MethodValues(Vec<ua::Variant>);

impl MethodValues {
    #[must_use]
    pub fn len(&self) -> usize {
        self.0.len()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// 按逗号拼接参数展示文本；空参数返回 `-`。
    #[must_use]
    pub fn text(&self) -> String {
        if self.0.is_empty() {
            "-".to_owned()
        } else {
            self.0
                .iter()
                .map(variant_to_string)
                .collect::<Vec<_>>()
                .join(", ")
        }
    }
}

impl Deref for MethodValues {
    type Target = [ua::Variant];

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

/// 方法调用输出参数；内部持有 UA `Variant`，上层只负责展示。
#[derive(Debug, Clone, Default)]
pub struct MethodOutputs(Vec<ua::Variant>);

impl MethodOutputs {
    fn new(values: Vec<ua::Variant>) -> Self {
        Self(values)
    }

    #[must_use]
    pub fn len(&self) -> usize {
        self.0.len()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// 按逗号拼接输出展示文本；无输出返回 `-`。
    #[must_use]
    pub fn text(&self) -> String {
        if self.0.is_empty() {
            "-".to_owned()
        } else {
            self.0
                .iter()
                .map(variant_to_string)
                .collect::<Vec<_>>()
                .join(", ")
        }
    }
}

impl Deref for MethodOutputs {
    type Target = [ua::Variant];

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

/// 方法签名里的一条输入/输出参数；从服务端 `InputArguments` 属性读取。
#[derive(Debug, Clone)]
pub struct MethodArgument {
    pub name: String,
    pub data_type: NodeRef,
    pub value_rank: i32,
}

/// 读取方法节点的 `InputArguments` 列表；没有该属性时返回空列表。
pub async fn read_method_arguments(
    client: &ClientHandle,
    method_id: impl Into<NodeRef>,
) -> Result<Vec<MethodArgument>> {
    let method_id = method_id.into();
    let description = ua::BrowseDescription::default().with_node_id(method_id.as_ua_node_id());
    let (references, _) = client.raw().browse(&description).await?;
    let Some(reference) = references
        .iter()
        .find(|reference| reference.browse_name().name().as_str() == Some("InputArguments"))
    else {
        return Ok(Vec::new());
    };

    let node_id = reference.node_id().node_id().clone();
    let value = client
        .raw()
        .read_value(&node_id)
        .await
        .context("读取 InputArguments 失败")?;
    let Some(value) = value.value() else {
        return Ok(Vec::new());
    };
    let Some(arguments) = value.to_array::<ua::Argument>() else {
        bail!("InputArguments 不是 Argument[]");
    };

    Ok(arguments
        .iter()
        .map(|argument| MethodArgument {
            name: argument
                .name()
                .as_str()
                .unwrap_or("<invalid UTF-8>")
                .to_owned(),
            data_type: NodeRef::from(argument.data_type().clone()),
            value_rank: argument.value_rank(),
        })
        .collect())
}

/// 把 TUI 的输入文本解析为方法输入参数；个数/类型由 `MethodArgument` 约束。
///
/// 标量参数用逗号分隔；数组参数可写 `[1, 2]` 或 `1, 2`。仅有一个数组参数时，
/// 整段输入都视为该参数的值，不再按顶层逗号拆分。
pub fn parse_method_arguments(input: &str, arguments: &[MethodArgument]) -> Result<MethodValues> {
    if arguments.is_empty() {
        return Ok(MethodValues::default());
    }

    let items = if arguments.len() == 1 && arguments[0].value_rank == 1 {
        let trimmed = input.trim();
        if trimmed.is_empty() {
            bail!("需要 1 个参数（{}），实际 0 个", arguments[0].name.as_str());
        }
        vec![trimmed]
    } else {
        split_method_arguments(input)
    };
    if items.len() != arguments.len() {
        bail!(
            "需要 {} 个参数（{}），实际 {} 个",
            arguments.len(),
            arguments
                .iter()
                .map(|argument| argument.name.as_str())
                .collect::<Vec<_>>()
                .join(","),
            items.len()
        );
    }

    let values = arguments
        .iter()
        .zip(items)
        .map(|(argument, item)| {
            crate::common::conversion::parse_write_variant_by_rank(
                &argument.data_type,
                argument.value_rank,
                item,
            )
            .with_context(|| format!("参数 {} 解析失败", argument.name))
        })
        .collect::<Result<Vec<_>>>()?;
    Ok(MethodValues(values))
}

/// 按顶层逗号拆分多个参数，忽略方括号与引号内的逗号。
fn split_method_arguments(input: &str) -> Vec<&str> {
    let mut items = Vec::new();
    let mut start = 0;
    let mut depth = 0usize;
    let mut quote: Option<char> = None;

    for (index, character) in input.char_indices() {
        if let Some(active) = quote {
            if character == active {
                quote = None;
            }
            continue;
        }
        match character {
            '"' | '\'' => quote = Some(character),
            '[' => depth += 1,
            ']' => depth = depth.saturating_sub(1),
            ',' if depth == 0 => {
                items.push(input[start..index].trim());
                start = index + character.len_utf8();
            }
            _ => {}
        }
    }
    items.push(input[start..].trim());
    items.into_iter().filter(|item| !item.is_empty()).collect()
}

/// 调用方法并返回输出参数；超时返回 [`MethodCallError::Timeout`]。
pub async fn call_method(
    client: &ClientHandle,
    object_id: impl Into<NodeRef>,
    method_id: impl Into<NodeRef>,
    input_arguments: &[ua::Variant],
    timeout: Duration,
) -> Result<MethodOutputs, MethodCallError> {
    let object_id = object_id.into();
    let method_id = method_id.into();
    match tokio::time::timeout(
        timeout,
        client.raw().call_method(
            object_id.as_ua_node_id(),
            method_id.as_ua_node_id(),
            input_arguments,
        ),
    )
    .await
    {
        Err(_) => Err(MethodCallError::Timeout { timeout }),
        Ok(Ok(outputs)) => Ok(MethodOutputs::new(outputs)),
        Ok(Err(error)) => Err(classify(error)),
    }
}

/// 使用 [`DEFAULT_CALL_TIMEOUT`] 的便捷入口。
pub async fn call_method_with_default_timeout(
    client: &ClientHandle,
    object_id: impl Into<NodeRef>,
    method_id: impl Into<NodeRef>,
    input_arguments: &[ua::Variant],
) -> Result<MethodOutputs, MethodCallError> {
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
    } else if status == ua::StatusCode::BADNOTWRITABLE {
        MethodCallFailure::NotWritable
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
        Error::Server(_) => MethodCallError::Rejected {
            status_code: u32::from_ne_bytes(status.raw_code().to_ne_bytes()),
            status_name: status.name().to_owned(),
            failure,
        },
        Error::Internal(message) => MethodCallError::Protocol {
            message: message.to_owned(),
        },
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
    fn method_arguments_parse_by_signature_order_and_type() {
        let arguments = vec![
            MethodArgument {
                name: "Count".into(),
                data_type: NodeRef::ns0(7),
                value_rank: -1,
            },
            MethodArgument {
                name: "Label".into(),
                data_type: NodeRef::ns0(12),
                value_rank: -1,
            },
        ];

        let values = parse_method_arguments("42, hello", &arguments).unwrap();
        assert_eq!(values.len(), 2);
        assert_eq!(
            values[0]
                .to_scalar::<ua::UInt32>()
                .map(|value| value.value()),
            Some(42)
        );
        assert_eq!(
            values[1]
                .to_scalar::<ua::String>()
                .and_then(|value| value.as_str().map(str::to_owned)),
            Some("hello".to_owned())
        );
        assert!(parse_method_arguments("42", &arguments).is_err());
        assert!(parse_method_arguments("42,hello,extra", &arguments).is_err());
        assert!(parse_method_arguments("", &arguments).is_err());
    }

    #[test]
    fn method_array_argument_parses_brackets_and_bare_list() {
        let arguments = vec![MethodArgument {
            name: "Values".into(),
            data_type: NodeRef::ns0(11),
            value_rank: 1,
        }];

        for input in ["[1.5, -2]", "1.5, -2"] {
            let values = parse_method_arguments(input, &arguments).unwrap();
            assert_eq!(values.len(), 1);
            let array = values[0].to_array::<ua::Double>().unwrap();
            let numbers = array.iter().map(|value| value.value()).collect::<Vec<_>>();
            assert_eq!(numbers, vec![1.5, -2.0]);
        }
        assert!(parse_method_arguments("", &arguments).is_err());
        assert!(parse_method_arguments("[1.5, NaN]", &arguments).is_err());

        let two = vec![
            MethodArgument {
                name: "Label".into(),
                data_type: NodeRef::ns0(12),
                value_rank: -1,
            },
            MethodArgument {
                name: "Values".into(),
                data_type: NodeRef::ns0(11),
                value_rank: 1,
            },
        ];
        let values = parse_method_arguments("hello, [1, 2]", &two).unwrap();
        assert_eq!(values.len(), 2);
        assert_eq!(
            values[0]
                .to_scalar::<ua::String>()
                .and_then(|value| value.as_str().map(str::to_owned)),
            Some("hello".to_owned())
        );
        assert_eq!(
            values[1]
                .to_array::<ua::Double>()
                .unwrap()
                .iter()
                .map(|value| value.value())
                .collect::<Vec<_>>(),
            vec![1.0, 2.0]
        );
    }

    #[test]
    fn bad_invalid_argument_is_reported_as_type_mismatch() {
        let error = classify(Error::Server(ua::StatusCode::BADINVALIDARGUMENT));
        assert_eq!(error.failure(), MethodCallFailure::TypeMismatch);
    }

    #[test]
    fn internal_error_is_not_reported_as_server_status() {
        let error = classify(Error::Internal("boom"));
        assert_eq!(error.failure(), MethodCallFailure::Other);
        assert!(error.status_code().is_none());
    }
}
