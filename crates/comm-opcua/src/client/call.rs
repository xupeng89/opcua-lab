//! OPC UA Method 调用：读取 InputArguments、解析参数、调用并分类失败。

use std::ops::Deref;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use opcua::types::{
    Argument, AttributeId, BrowseDescription, BrowseDirection, CallMethodRequest, ExtensionObject,
    NodeId, ObjectId, ReferenceTypeId, StatusCode, Variant,
};
use thiserror::Error;

use crate::client::handle::ClientHandle;
use crate::client::node_ref::NodeRef;
use crate::mapping::{data_type_name, parse_text_for_data_type, variant_to_string};
use comm_points::PointDataType;

/// 默认调用超时。
pub const DEFAULT_CALL_TIMEOUT: Duration = Duration::from_secs(5);

/// 方法调用失败的稳定分类。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MethodCallFailure {
    Timeout,
    ArgumentsMissing,
    TypeMismatch,
    OutOfRange,
    AccessDenied,
    NotWritable,
    NotExecutable,
    Internal,
    Other,
}

#[derive(Debug, Error)]
pub enum MethodCallError {
    #[error("方法调用超时（{timeout:?}）")]
    Timeout { timeout: Duration },

    #[error("方法调用被拒绝: {failure:?}（{status_name} / 0x{status_code:08X}）")]
    Rejected {
        status_code: u32,
        status_name: String,
        failure: MethodCallFailure,
    },

    #[error("方法调用协议错误: {message}")]
    Protocol { message: String },
}

impl MethodCallError {
    #[must_use]
    pub fn failure(&self) -> MethodCallFailure {
        match self {
            Self::Timeout { .. } => MethodCallFailure::Timeout,
            Self::Rejected { failure, .. } => *failure,
            Self::Protocol { .. } => MethodCallFailure::Other,
        }
    }

    #[must_use]
    pub fn status_code(&self) -> Option<u32> {
        match self {
            Self::Rejected { status_code, .. } => Some(*status_code),
            Self::Timeout { .. } | Self::Protocol { .. } => None,
        }
    }
}

/// 已解析的方法输入参数值。
#[derive(Debug, Clone, Default)]
pub struct MethodValues(Vec<Variant>);

impl MethodValues {
    #[must_use]
    pub fn len(&self) -> usize {
        self.0.len()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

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
    type Target = [Variant];

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

/// 方法调用输出参数。
#[derive(Debug, Clone, Default)]
pub struct MethodOutputs(Vec<Variant>);

impl MethodOutputs {
    fn new(values: Vec<Variant>) -> Self {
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
    type Target = [Variant];

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

/// 方法签名里的一条输入/输出参数。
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
    let description = BrowseDescription {
        node_id: method_id.as_ua_node_id().clone(),
        browse_direction: BrowseDirection::Forward,
        reference_type_id: ReferenceTypeId::HasProperty.into(),
        include_subtypes: true,
        node_class_mask: 0,
        result_mask: 0x3f,
    };
    let results = client
        .session()
        .browse(&[description], 0, None)
        .await
        .context("Browse 方法节点失败")?;
    let Some(result) = results.into_iter().next() else {
        return Ok(Vec::new());
    };
    if result.status_code.is_bad() {
        bail!("Browse 方法节点返回 {}", result.status_code);
    }
    let Some(property) = result
        .references
        .unwrap_or_default()
        .into_iter()
        .find(|reference| reference.browse_name.name.as_ref() == "InputArguments")
    else {
        return Ok(Vec::new());
    };
    let value = client
        .read_value(&property.node_id.node_id)
        .await
        .context("读取 InputArguments 失败")?;
    if let Some(status) = value.status
        && status.is_bad()
    {
        bail!("读取 InputArguments 返回 {status}");
    }
    let Some(variant) = value.value else {
        return Ok(Vec::new());
    };
    let Variant::Array(array) = variant else {
        return Ok(Vec::new());
    };
    let mut arguments = Vec::new();
    for item in array.values {
        let Variant::ExtensionObject(extension) = item else {
            continue;
        };
        let Some(argument) = extension.into_inner_as::<Argument>() else {
            continue;
        };
        arguments.push(MethodArgument {
            name: argument.name.to_string(),
            data_type: NodeRef::from(argument.data_type),
            value_rank: argument.value_rank,
        });
    }
    Ok(arguments)
}

fn argument_point_type(data_type: &NodeRef) -> PointDataType {
    match data_type_name(data_type.as_ua_node_id()).as_str() {
        "Boolean" => PointDataType::Boolean,
        "Int64" => PointDataType::Int64,
        "Double" | "Float" => PointDataType::Double,
        "String" => PointDataType::String,
        _ => PointDataType::Int32,
    }
}

fn parse_argument_value(argument: &MethodArgument, raw: &str) -> Result<Variant> {
    let type_name = data_type_name(argument.data_type.as_ua_node_id());
    if crate::mapping::builtin_data_type_name(argument.data_type.as_ua_node_id()).is_none()
        || type_name == "Structure"
    {
        bail!(
            "参数 {} 的类型 {} 是结构体，TUI 暂不支持文本输入结构体方法参数；请在客户端 API 直接传入 ExtensionObject",
            argument.name,
            type_name
        );
    }
    let text = raw.trim();
    if type_name == "UInt32" && argument.value_rank != 1 {
        return text
            .parse::<u32>()
            .map(Variant::UInt32)
            .with_context(|| format!("参数 {} 解析失败", argument.name));
    }
    let element = argument_point_type(&argument.data_type);
    if argument.value_rank == 1 {
        let inner = text
            .strip_prefix('[')
            .and_then(|value| value.strip_suffix(']'))
            .unwrap_or(text);
        let values = inner
            .split(',')
            .map(str::trim)
            .filter(|item| !item.is_empty())
            .map(|item| {
                parse_text_for_data_type(item, element)
                    .map_err(|reason| anyhow::anyhow!("{reason}"))
            })
            .collect::<Result<Vec<_>>>()
            .with_context(|| format!("参数 {} 数组元素解析失败", argument.name))?;
        let variant_type = match element {
            PointDataType::Boolean => opcua::types::VariantScalarTypeId::Boolean,
            PointDataType::Int64 => opcua::types::VariantScalarTypeId::Int64,
            PointDataType::Double => opcua::types::VariantScalarTypeId::Double,
            PointDataType::String => opcua::types::VariantScalarTypeId::String,
            _ => opcua::types::VariantScalarTypeId::Int32,
        };
        let array = opcua::types::Array::new(variant_type, values)
            .map_err(|error| anyhow::anyhow!("构造数组参数失败: {error:?}"))?;
        Ok(Variant::Array(Box::new(array)))
    } else {
        parse_text_for_data_type(text, element)
            .map_err(|reason| anyhow::anyhow!("{reason}"))
            .with_context(|| format!("参数 {} 解析失败", argument.name))
    }
}

/// 把 TUI 的输入文本解析为方法输入参数。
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
        .map(|(argument, item)| parse_argument_value(argument, item))
        .collect::<Result<Vec<_>>>()?;
    Ok(MethodValues(values))
}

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

fn classify_status(status: StatusCode) -> MethodCallFailure {
    match status {
        StatusCode::BadArgumentsMissing => MethodCallFailure::ArgumentsMissing,
        StatusCode::BadTypeMismatch | StatusCode::BadInvalidArgument => {
            MethodCallFailure::TypeMismatch
        }
        StatusCode::BadOutOfRange => MethodCallFailure::OutOfRange,
        StatusCode::BadUserAccessDenied => MethodCallFailure::AccessDenied,
        StatusCode::BadNotWritable => MethodCallFailure::NotWritable,
        StatusCode::BadNotExecutable | StatusCode::BadMethodInvalid => {
            MethodCallFailure::NotExecutable
        }
        StatusCode::BadInternalError => MethodCallFailure::Internal,
        _ => MethodCallFailure::Other,
    }
}

/// 调用方法并返回输出参数；超时返回 [`MethodCallError::Timeout`]。
pub async fn call_method(
    client: &ClientHandle,
    object_id: impl Into<NodeRef>,
    method_id: impl Into<NodeRef>,
    input_arguments: &[Variant],
    timeout: Duration,
) -> Result<MethodOutputs, MethodCallError> {
    let object_id = object_id.into();
    let method_id = method_id.into();
    let request = CallMethodRequest {
        object_id: object_id.as_ua_node_id().clone(),
        method_id: method_id.as_ua_node_id().clone(),
        input_arguments: Some(input_arguments.to_vec()),
    };
    match tokio::time::timeout(timeout, client.session().call_one(request)).await {
        Err(_) => Err(MethodCallError::Timeout { timeout }),
        Ok(Err(error)) => Err(MethodCallError::Protocol {
            message: format!("{error}"),
        }),
        Ok(Ok(result)) => {
            if result.status_code.is_bad() {
                return Err(MethodCallError::Rejected {
                    status_code: result.status_code.bits(),
                    status_name: format!("{:?}", result.status_code),
                    failure: classify_status(result.status_code),
                });
            }
            Ok(MethodOutputs::new(
                result.output_arguments.unwrap_or_default(),
            ))
        }
    }
}

/// 使用 [`DEFAULT_CALL_TIMEOUT`] 的便捷入口。
pub async fn call_method_with_default_timeout(
    client: &ClientHandle,
    object_id: impl Into<NodeRef>,
    method_id: impl Into<NodeRef>,
    input_arguments: &[Variant],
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

// 保留旧代码引用的协议类型名，避免调用方直接依赖 opcua 类型。
pub use opcua::types::Variant as MethodVariant;
const _: Option<ExtensionObject> = None;
const _: Option<ObjectId> = None;
const _: Option<AttributeId> = None;
const _: Option<NodeId> = None;
