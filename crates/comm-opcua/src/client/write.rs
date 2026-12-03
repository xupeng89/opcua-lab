//! 写入：带类型解析与权限校验的写值、批量写、失败分类。
//!
//! 写入失败要区分三种语义：服务端明确拒绝（重试无意义）、请求未送达
//! （可安全重放）、结果未知（超时/通信中断，不能重放，避免重复写）。

use anyhow::Result;
use open62541::{AsyncClient, DataType as _, ua};

use crate::client::attributes::{read_data_type, read_user_access_level, read_value_rank};
use crate::common::conversion::parse_write_variant_by_rank;

/// 批量写入的单项结果。
#[derive(Debug, Clone)]
pub struct BatchWriteItem {
    pub node_id: ua::NodeId,
    pub status: ua::StatusCode,
}

/// 已完成权限、ValueRank 与 DataType 解析的写入，可安全交给重连队列重放。
#[derive(Debug, Clone)]
pub struct PreparedWrite {
    pub node_id: ua::NodeId,
    pub value: ua::DataValue,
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
    client: &AsyncClient,
    node_id: &ua::NodeId,
    input: &str,
) -> Result<PreparedWrite> {
    let access = read_user_access_level(client, node_id).await?;
    anyhow::ensure!(access & 0x02 != 0, "当前用户没有写权限");
    let rank = read_value_rank(client, node_id).await?;
    anyhow::ensure!(
        rank == -1 || rank == 1,
        "仅支持标量与一维数组写入，ValueRank={rank}"
    );
    let data_type = read_data_type(client, node_id).await?;
    let value = ua::DataValue::new(parse_write_variant_by_rank(&data_type, rank, input)?);
    Ok(PreparedWrite {
        node_id: node_id.clone(),
        value,
    })
}

/// 提交一次已完成解析的写入。
pub async fn write_prepared(client: &AsyncClient, write: &PreparedWrite) -> Result<()> {
    client.write_value(&write.node_id, &write.value).await?;
    Ok(())
}

/// 带校验的写值：先确认用户有写权限，再按 DataType + ValueRank 解析文本后写入。
///
/// ValueRank = -1 表示标量，1 表示一维数组；UA 的 DataType 属性无法区分两者，
/// 所以必须先读 ValueRank 属性再解析。
pub async fn write_typed_value(
    client: &AsyncClient,
    node_id: &ua::NodeId,
    input: &str,
) -> Result<()> {
    let write = prepare_typed_write(client, node_id, input).await?;
    write_prepared(client, &write).await
}

/// 一次请求批量写入多个节点（Value 属性）。
///
/// 只有整条请求失败才返回 Err；节点级错误（权限、范围、类型）在 [`BatchWriteItem`] 中返回。
pub async fn write_values(
    client: &AsyncClient,
    writes: &[(ua::NodeId, ua::DataValue)],
) -> Result<Vec<BatchWriteItem>> {
    let nodes_to_write = writes
        .iter()
        .map(|(node_id, value)| {
            ua::WriteValue::init()
                .with_node_id(node_id)
                .with_attribute_id(&ua::AttributeId::VALUE)
                .with_value(value)
        })
        .collect::<Vec<_>>();
    let request = ua::WriteRequest::init().with_nodes_to_write(&nodes_to_write);

    let response = client.service_request(request).await?;
    let Some(results) = response.results() else {
        anyhow::bail!("WriteResponse 缺少 results");
    };
    anyhow::ensure!(
        results.len() == writes.len(),
        "WriteResponse 结果数量与请求不一致"
    );

    Ok(writes
        .iter()
        .map(|(node_id, _)| node_id)
        .cloned()
        .zip(results)
        .map(|(node_id, status)| BatchWriteItem { node_id, status })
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
}
