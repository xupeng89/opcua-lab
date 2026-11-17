//! 写入：带类型解析与权限校验的写值、批量写。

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

/// 带校验的写值：先确认用户有写权限，再按 DataType + ValueRank 解析文本后写入。
///
/// ValueRank = -1 表示标量，1 表示一维数组；UA 的 DataType 属性无法区分两者，
/// 所以必须先读 ValueRank 属性再解析。
pub async fn write_typed_value(
    client: &AsyncClient,
    node_id: &ua::NodeId,
    input: &str,
) -> Result<()> {
    let access = read_user_access_level(client, node_id).await?;
    anyhow::ensure!(access & 0x02 != 0, "当前用户没有写权限");
    let rank = read_value_rank(client, node_id).await?;
    anyhow::ensure!(
        rank == -1 || rank == 1,
        "仅支持标量与一维数组写入，ValueRank={rank}"
    );
    let data_type = read_data_type(client, node_id).await?;
    let data_value = ua::DataValue::new(parse_write_variant_by_rank(&data_type, rank, input)?);
    client.write_value(node_id, &data_value).await?;
    Ok(())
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
