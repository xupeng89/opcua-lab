//! 写入：带类型解析与权限校验的写值、批量写、失败分类。

use anyhow::{Context, Result};
use opcua::types::{DataValue, StatusCode, Variant, WriteValue};

use crate::client::attributes::{
    StructSchema, read_data_type, read_enum_values, read_struct_schema, read_user_access_level,
    read_value_rank,
};
use crate::client::handle::ClientHandle;
use crate::client::node_ref::NodeRef;
use crate::mapping::{parse_text_for_data_type, validate_variant_for_data_type, variant_type_name};
use comm_points::PointDataType;

/// 批量写入的单项结果。
#[derive(Debug, Clone)]
pub struct BatchWriteItem {
    pub node_id: NodeRef,
    pub status: StatusCode,
}

/// 已完成权限、ValueRank 与 DataType 解析的写入。
#[derive(Debug, Clone)]
pub struct PreparedWrite {
    node_id: NodeRef,
    value: DataValue,
    /// 自定义结构写入的 schema（用于写队列 JSON 持久化与补发类型校验）。
    structure: Option<StructSchema>,
}

impl PreparedWrite {
    pub(crate) fn new(node_id: NodeRef, value: Variant) -> Self {
        Self {
            node_id,
            value: DataValue::new_now(value),
            structure: None,
        }
    }

    pub(crate) fn new_with_structure(
        node_id: NodeRef,
        value: Variant,
        structure: StructSchema,
    ) -> Self {
        Self {
            node_id,
            value: DataValue::new_now(value),
            structure: Some(structure),
        }
    }

    pub(crate) fn structure_schema(&self) -> Option<&StructSchema> {
        self.structure.as_ref()
    }

    #[must_use]
    pub fn node_id(&self) -> &NodeRef {
        &self.node_id
    }

    /// 待写入的 Variant（供历史写入与写入队列序列化复用）。
    #[must_use]
    pub fn variant(&self) -> Option<&Variant> {
        self.value.value.as_ref()
    }

    pub(crate) fn set_node_id(&mut self, node_id: NodeRef) {
        self.node_id = node_id;
    }
}

/// 写入失败的处置类别。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WriteFailureKind {
    Rejected,
    Retryable,
    Unknown,
}

/// 按 OPC UA 状态码判定写入失败类别。
#[must_use]
pub fn write_failure_kind(status: &StatusCode) -> WriteFailureKind {
    if *status == StatusCode::BadConnectionRejected
        || *status == StatusCode::BadServerNotConnected
        || *status == StatusCode::BadSecureChannelTokenUnknown
        || *status == StatusCode::BadSessionClosed
        || *status == StatusCode::BadSessionIdInvalid
        || *status == StatusCode::BadSessionNotActivated
    {
        return WriteFailureKind::Retryable;
    }
    if *status == StatusCode::BadConnectionClosed
        || *status == StatusCode::BadSecureChannelClosed
        || *status == StatusCode::BadTimeout
        || *status == StatusCode::BadRequestTimeout
        || *status == StatusCode::BadCommunicationError
        || *status == StatusCode::BadShutdown
    {
        return WriteFailureKind::Unknown;
    }
    WriteFailureKind::Rejected
}

#[must_use]
pub fn classify_write_error(error: &anyhow::Error) -> WriteFailureKind {
    error
        .chain()
        .find_map(|cause| cause.downcast_ref::<crate::error::OpcuaError>())
        .map(|error| match error {
            crate::error::OpcuaError::Status { code, .. } => write_failure_kind(code),
            crate::error::OpcuaError::Timeout(_) => WriteFailureKind::Unknown,
            crate::error::OpcuaError::NotConnected(_) => WriteFailureKind::Retryable,
            _ => WriteFailureKind::Rejected,
        })
        .unwrap_or(WriteFailureKind::Rejected)
}

fn data_type_from_node_id(node_id: &NodeRef) -> PointDataType {
    match node_id.data_type_name() {
        "Boolean" => PointDataType::Boolean,
        "Int64" => PointDataType::Int64,
        "Double" | "Float" => PointDataType::Double,
        "String" => PointDataType::String,
        "Int32" | "UInt32" | "Int16" | "UInt16" | "Byte" | "SByte" | "Enumeration" => {
            PointDataType::Int32
        }
        _ => PointDataType::Int32,
    }
}

/// 读取节点元数据并解析写入值，不真正提交。
pub async fn prepare_typed_write(
    client: &ClientHandle,
    node_id: impl Into<NodeRef>,
    input: &str,
) -> Result<PreparedWrite> {
    let node_id = node_id.into();
    let access = read_user_access_level(client, &node_id).await?;
    anyhow::ensure!(access & 0x02 != 0, "当前用户没有写权限");
    let rank = read_value_rank(client, &node_id).await?;
    anyhow::ensure!(
        rank == -1 || rank == 1,
        "仅支持标量与一维数组写入，ValueRank={rank}"
    );
    let data_type_node = read_data_type(client, &node_id).await?;
    if data_type_node.namespace_index() != 0
        && let Some(schema) = read_struct_schema(client, &data_type_node).await?
    {
        crate::structure::install_schema_loader(client, &schema)?;
        let compiled = crate::structure::CompiledStruct::from_schema(&schema)?;
        let variant = compiled.parse_json_variant(input)?;
        validate_variant_for_data_type(&variant, PointDataType::Structure)
            .map_err(|reason| anyhow::anyhow!(reason))?;
        return Ok(PreparedWrite::new_with_structure(node_id, variant, schema));
    }
    let mut data_type = data_type_from_node_id(&data_type_node);
    if let Some(enum_values) = read_enum_values(client, &data_type_node)
        .await
        .ok()
        .flatten()
    {
        let trimmed = input.trim();
        if let Ok(number) = trimmed.parse::<i32>() {
            anyhow::ensure!(
                enum_values.iter().any(|entry| entry.value == number),
                "枚举值 {number} 不在定义中"
            );
        } else {
            let entry = enum_values
                .iter()
                .find(|entry| entry.label == trimmed || entry.label.eq_ignore_ascii_case(trimmed))
                .with_context(|| format!("未知枚举值 {trimmed}"))?;
            let variant = Variant::Int32(entry.value);
            validate_variant_for_data_type(&variant, PointDataType::Int32)
                .map_err(|reason| anyhow::anyhow!(reason))?;
            return Ok(PreparedWrite::new(node_id, variant));
        }
    }
    // 基于 ValueRank 修正为数组类型。
    if rank == 1 {
        match data_type_node.data_type_name() {
            "Double" | "Float" => data_type = PointDataType::DoubleArray,
            "Int32" | "UInt32" | "Int16" | "UInt16" | "Enumeration" => {
                data_type = PointDataType::Int32Array
            }
            _ => {}
        }
    }
    let variant =
        parse_text_for_data_type(input, data_type).map_err(|reason| anyhow::anyhow!(reason))?;
    validate_variant_for_data_type(&variant, data_type)
        .map_err(|reason| anyhow::anyhow!(reason))?;
    Ok(PreparedWrite::new(node_id, variant))
}

/// 提交一次已完成解析的写入。
pub async fn write_prepared(client: &ClientHandle, write: &PreparedWrite) -> Result<()> {
    let status = client
        .write_value(
            write.node_id.as_ua_node_id(),
            extract_variant(&write.value)?,
        )
        .await
        .map_err(anyhow::Error::new)?;
    ensure_write_good(status, &write.node_id)
}

fn extract_variant(value: &DataValue) -> Result<Variant> {
    value.value.clone().context("写入值为空")
}

fn ensure_write_good(status: StatusCode, node_id: &NodeRef) -> Result<()> {
    if status.is_good() {
        Ok(())
    } else if status == StatusCode::BadUserAccessDenied {
        anyhow::bail!("写入 {node_id} 权限不足: {status}")
    } else {
        anyhow::bail!("写入 {node_id} 被服务端拒绝: {status}")
    }
}

/// 带校验的写值。
pub async fn write_typed_value(
    client: &ClientHandle,
    node_id: impl Into<NodeRef>,
    input: &str,
) -> Result<()> {
    let write = prepare_typed_write(client, node_id, input).await?;
    write_prepared(client, &write).await
}

/// 一次请求批量写入多个节点。
pub async fn write_values<N>(
    client: &ClientHandle,
    writes: &[(N, DataValue)],
) -> Result<Vec<BatchWriteItem>>
where
    for<'a> &'a N: Into<NodeRef>,
{
    if writes.is_empty() {
        return Ok(Vec::new());
    }
    let normalized = writes
        .iter()
        .map(|(node_id, value)| (node_id.into(), value))
        .collect::<Vec<(NodeRef, &DataValue)>>();
    let nodes_to_write = normalized
        .iter()
        .map(|(node_id, value)| WriteValue {
            node_id: node_id.to_ua_node_id(),
            attribute_id: opcua::types::AttributeId::Value as u32,
            value: (*value).clone(),
            ..Default::default()
        })
        .collect::<Vec<_>>();
    let results = client
        .session()
        .write(&nodes_to_write)
        .await
        .context("批量 Write 请求失败")?;
    anyhow::ensure!(
        results.len() == writes.len(),
        "WriteResponse 结果数量与请求不一致"
    );
    Ok(normalized
        .into_iter()
        .zip(results)
        .map(|((node_id, _), status)| BatchWriteItem { node_id, status })
        .collect())
}

/// 兼容未使用导入告警。
#[allow(dead_code)]
fn _variant_type_name_hint(variant: &Variant) -> &'static str {
    variant_type_name(variant)
}
