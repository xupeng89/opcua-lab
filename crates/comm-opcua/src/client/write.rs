//! 写入：带类型解析与权限校验的写值、批量写、失败分类。
//!
//! 写入失败要区分三种语义：服务端明确拒绝（重试无意义）、请求未送达
//! （可安全重放）、结果未知（超时/通信中断，不能重放，避免重复写）。

use anyhow::{Context, Result};
use open62541::{DataType as _, ua};

use crate::client::attributes::{
    EnumValue, read_data_type, read_enum_values, read_struct_schema, read_user_access_level,
    read_value_rank,
};
use crate::client::handle::ClientHandle;
use crate::client::node_ref::NodeRef;
use crate::common::conversion::parse_write_variant_by_rank;

/// 批量写入的单项结果。
#[derive(Debug, Clone)]
pub struct BatchWriteItem {
    pub node_id: NodeRef,
    pub status: ua::StatusCode,
}

/// 已完成权限、ValueRank 与 DataType 解析的写入，可安全交给重连队列重放。
///
/// 写入值属于协议适配层内部表示，不向业务层直接暴露；业务层只通过
/// [`PreparedWrite::node_id`] 获取目标引用，并原样交给 [`write_prepared`] 或写入队列。
#[derive(Debug, Clone)]
pub struct PreparedWrite {
    node_id: NodeRef,
    value: ua::DataValue,
}

impl PreparedWrite {
    pub(crate) fn new(node_id: NodeRef, value: ua::DataValue) -> Self {
        Self { node_id, value }
    }

    /// 预检阶段确定的目标节点引用。
    #[must_use]
    pub fn node_id(&self) -> &NodeRef {
        &self.node_id
    }

    pub(crate) fn value(&self) -> &ua::DataValue {
        &self.value
    }

    pub(crate) fn set_node_id(&mut self, node_id: NodeRef) {
        self.node_id = node_id;
    }
}

/// 写入失败的处置类别。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WriteFailureKind {
    /// 服务端明确拒绝（权限、类型、范围、节点不存在等），重试无意义。
    Rejected,
    /// 请求在客户端发送前就被拒绝（未连接、会话未激活等），重连后可安全重放。
    Retryable,
    /// 结果未知（超时或通信中断），可能已经写入，不能重放。
    Unknown,
}

/// 按 OPC UA 状态码判定写入失败类别。
#[must_use]
pub fn write_failure_kind(status: &ua::StatusCode) -> WriteFailureKind {
    // 这些状态表示请求在客户端/会话层就被挡下，未到达服务端。
    if status == &ua::StatusCode::BADCONNECTIONREJECTED
        || status == &ua::StatusCode::BADNOTCONNECTED
        || status == &ua::StatusCode::BADSERVERNOTCONNECTED
        || status == &ua::StatusCode::BADSECURECHANNELTOKENUNKNOWN
        || status == &ua::StatusCode::BADSESSIONCLOSED
        || status == &ua::StatusCode::BADSESSIONIDINVALID
        || status == &ua::StatusCode::BADSESSIONNOTACTIVATED
    {
        return WriteFailureKind::Retryable;
    }
    // 连接中途关闭、请求超时或通信中断：请求可能已经发出，不能假设未执行。
    if status == &ua::StatusCode::BADCONNECTIONCLOSED
        || status == &ua::StatusCode::BADSECURECHANNELCLOSED
        || status == &ua::StatusCode::BADTIMEOUT
        || status == &ua::StatusCode::BADREQUESTTIMEOUT
        || status == &ua::StatusCode::BADCOMMUNICATIONERROR
        || status == &ua::StatusCode::BADSHUTDOWN
    {
        return WriteFailureKind::Unknown;
    }
    WriteFailureKind::Rejected
}

/// 判断一次写入错误是否可安全重放；非 OPC UA 状态错误按拒绝处理。
#[must_use]
pub fn classify_write_error(error: &anyhow::Error) -> WriteFailureKind {
    error
        .downcast_ref::<open62541::Error>()
        .map_or(WriteFailureKind::Rejected, |error| {
            write_failure_kind(&error.status_code())
        })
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
    let data_type = read_data_type(client, &node_id).await?;
    // 自定义枚举：接受枚举标签或定义的整数值，线上仍按 Int32 写入。
    let variant = match read_enum_values(client, &data_type).await? {
        Some(values) => parse_enum_variant(&values, input)?,
        None => match read_struct_schema(client, &data_type).await? {
            Some(schema) => crate::client::structure::encode_structure_variant(input, &schema)?,
            None => parse_write_variant_by_rank(data_type.as_ua_node_id(), rank, input)?,
        },
    };
    Ok(PreparedWrite::new(node_id, ua::DataValue::new(variant)))
}

/// 按枚举标签或数值解析写入值；返回 Int32 标量 Variant。
fn parse_enum_variant(values: &[EnumValue], input: &str) -> Result<ua::Variant> {
    let trimmed = input.trim();
    let choices = || {
        values
            .iter()
            .map(|entry| format!("{}({})", entry.label, entry.value))
            .collect::<Vec<_>>()
            .join(", ")
    };
    if let Ok(number) = trimmed.parse::<i32>() {
        anyhow::ensure!(
            values.iter().any(|entry| entry.value == number),
            "枚举值 {number} 不在定义中；可选: {}",
            choices()
        );
        return Ok(ua::Variant::scalar(ua::Int32::new(number)));
    }
    let entry = values
        .iter()
        .find(|entry| entry.label == trimmed || entry.label.eq_ignore_ascii_case(trimmed))
        .with_context(|| format!("未知枚举值 {trimmed}；可选: {}", choices()))?;
    Ok(ua::Variant::scalar(ua::Int32::new(entry.value)))
}

/// 提交一次已完成解析的写入。
pub async fn write_prepared(client: &ClientHandle, write: &PreparedWrite) -> Result<()> {
    client
        .raw()
        .write_value(write.node_id.as_ua_node_id(), write.value())
        .await?;
    Ok(())
}

/// 带校验的写值：先确认用户有写权限，再按 DataType + ValueRank 解析文本后写入。
///
/// ValueRank = -1 表示标量，1 表示一维数组；UA 的 DataType 属性无法区分两者，
/// 所以必须先读 ValueRank 属性再解析。
pub async fn write_typed_value(
    client: &ClientHandle,
    node_id: impl Into<NodeRef>,
    input: &str,
) -> Result<()> {
    let write = prepare_typed_write(client, node_id, input).await?;
    write_prepared(client, &write).await
}

/// 一次请求批量写入多个节点（Value 属性）。
///
/// 只有整条请求失败才返回 Err；节点级错误（权限、范围、类型）在 [`BatchWriteItem`] 中返回。
pub async fn write_values<N>(
    client: &ClientHandle,
    writes: &[(N, ua::DataValue)],
) -> Result<Vec<BatchWriteItem>>
where
    for<'a> &'a N: Into<NodeRef>,
{
    let normalized = writes
        .iter()
        .map(|(node_id, value)| (node_id.into(), value))
        .collect::<Vec<(NodeRef, &ua::DataValue)>>();
    let nodes_to_write = normalized
        .iter()
        .map(|(node_id, value)| {
            ua::WriteValue::init()
                .with_node_id(node_id.as_ua_node_id())
                .with_attribute_id(&ua::AttributeId::VALUE)
                .with_value(value)
        })
        .collect::<Vec<_>>();
    let request = ua::WriteRequest::init().with_nodes_to_write(&nodes_to_write);

    let response = client.raw().service_request(request).await?;
    let Some(results) = response.results() else {
        anyhow::bail!("WriteResponse 缺少 results");
    };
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn write_failure_kinds_cover_transport_and_timeout() {
        assert_eq!(
            write_failure_kind(&ua::StatusCode::BADSERVERNOTCONNECTED),
            WriteFailureKind::Retryable
        );
        assert_eq!(
            write_failure_kind(&ua::StatusCode::BADSESSIONCLOSED),
            WriteFailureKind::Retryable
        );
        assert_eq!(
            write_failure_kind(&ua::StatusCode::BADCONNECTIONCLOSED),
            WriteFailureKind::Unknown
        );
        assert_eq!(
            write_failure_kind(&ua::StatusCode::BADTIMEOUT),
            WriteFailureKind::Unknown
        );
        assert_eq!(
            write_failure_kind(&ua::StatusCode::BADREQUESTTIMEOUT),
            WriteFailureKind::Unknown
        );
        assert_eq!(
            write_failure_kind(&ua::StatusCode::BADNOTWRITABLE),
            WriteFailureKind::Rejected
        );
    }

    #[test]
    fn enum_variant_accepts_label_or_value() {
        let values = vec![
            EnumValue {
                value: 0,
                label: "Idle".into(),
            },
            EnumValue {
                value: 10,
                label: "警告".into(),
            },
        ];
        let value_of = |variant: ua::Variant| {
            variant
                .to_scalar::<ua::Int32>()
                .expect("枚举写入应为 Int32")
                .value()
        };
        assert_eq!(value_of(parse_enum_variant(&values, "0").unwrap()), 0);
        assert_eq!(value_of(parse_enum_variant(&values, "10").unwrap()), 10);
        assert_eq!(value_of(parse_enum_variant(&values, " idle ").unwrap()), 0);
        assert_eq!(value_of(parse_enum_variant(&values, "警告").unwrap()), 10);

        let error = parse_enum_variant(&values, "5").expect_err("未定义枚举值应报错");
        assert!(error.to_string().contains("不在定义中"), "{error}");
        let error = parse_enum_variant(&values, "bogus").expect_err("未知标签应报错");
        assert!(error.to_string().contains("可选"), "{error}");
    }
}
