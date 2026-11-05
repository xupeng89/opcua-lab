//! 读取：单点、批量、只读取值。

use anyhow::{Context, Result};
use comm_core::PointQuality;
use open62541::{AsyncClient, ua};

use crate::common::conversion::{status_to_quality, variant_to_string};

/// 批量读取的单项结果。单项失败只体现在 status/value，不影响其他节点。
#[derive(Debug, Clone)]
pub struct BatchReadItem {
    pub node_id: ua::NodeId,
    /// `None` 按 UA 规范视为 Good。
    pub status: Option<ua::StatusCode>,
    pub value: Option<String>,
    pub quality: PointQuality,
}

/// 一次请求批量读取多个节点的 Value。
///
/// 只有整条请求失败（如连接中断）才返回 Err；节点级错误在 [`BatchReadItem`] 中返回。
pub async fn read_values(
    client: &AsyncClient,
    node_ids: &[ua::NodeId],
) -> Result<Vec<BatchReadItem>> {
    let attributes = node_ids
        .iter()
        .map(|node_id| (node_id.clone(), ua::AttributeId::VALUE))
        .collect::<Vec<_>>();
    let data_values = client.read_many_attributes(&attributes).await?;

    Ok(node_ids
        .iter()
        .cloned()
        .zip(data_values)
        .map(|(node_id, data_value)| BatchReadItem {
            node_id,
            status: data_value.status(),
            value: data_value.value().map(variant_to_string),
            quality: status_to_quality(data_value.status()),
        })
        .collect())
}

/// 读单个节点的 Value，返回字符串形式。
pub async fn read_typed_value(client: &AsyncClient, node_id: &ua::NodeId) -> Result<String> {
    let value = client.read_value(node_id).await?;
    let variant = value.value().context("节点 Value 为空")?;
    Ok(variant_to_string(variant))
}
