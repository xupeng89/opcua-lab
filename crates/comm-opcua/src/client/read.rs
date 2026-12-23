//! 读取：单点、批量、只读取值。

use anyhow::{Context, Result};
use comm_core::PointQuality;
use open62541::ua;

use crate::client::attributes::StructSchema;
use crate::client::handle::ClientHandle;
use crate::client::node_ref::NodeRef;
use crate::common::conversion::{status_to_quality, variant_to_string};

/// 批量读取的单项结果。单项失败只体现在 status/value，不影响其他节点。
#[derive(Debug, Clone)]
pub struct BatchReadItem {
    pub node_id: NodeRef,
    /// `None` 按 UA 规范视为 Good。
    pub status: Option<ua::StatusCode>,
    pub value: Option<String>,
    pub quality: PointQuality,
}

/// 一次请求批量读取多个节点的 Value。
///
/// 只有整条请求失败（如连接中断）才返回 Err；节点级错误在 [`BatchReadItem`] 中返回。
pub async fn read_values<N>(client: &ClientHandle, node_ids: &[N]) -> Result<Vec<BatchReadItem>>
where
    for<'a> &'a N: Into<NodeRef>,
{
    read_values_with_schemas(client, node_ids, &[]).await
}

/// 批量读取并允许为部分节点提供结构 schema（用于把结构值格式化为 JSON）。
pub async fn read_values_with_schemas<N>(
    client: &ClientHandle,
    node_ids: &[N],
    schemas: &[Option<StructSchema>],
) -> Result<Vec<BatchReadItem>>
where
    for<'a> &'a N: Into<NodeRef>,
{
    let node_refs = node_ids
        .iter()
        .map(|node_id| node_id.into())
        .collect::<Vec<NodeRef>>();
    let attributes = node_refs
        .iter()
        .map(|node_id| (node_id.to_ua_node_id(), ua::AttributeId::VALUE))
        .collect::<Vec<_>>();
    let data_values = client.raw().read_many_attributes(&attributes).await?;

    Ok(node_refs
        .into_iter()
        .zip(data_values)
        .enumerate()
        .map(|(index, (node_id, data_value))| {
            let value = data_value.value().map(|variant| {
                schemas
                    .get(index)
                    .and_then(Option::as_ref)
                    .and_then(|schema| {
                        crate::client::structure::decode_structure_variant(variant, schema)
                    })
                    .unwrap_or_else(|| variant_to_string(variant))
            });
            BatchReadItem {
                node_id,
                status: data_value.status(),
                value,
                quality: status_to_quality(data_value.status()),
            }
        })
        .collect())
}

/// 读单个节点的 Value，返回字符串形式。
pub async fn read_typed_value(
    client: &ClientHandle,
    node_id: impl Into<NodeRef>,
) -> Result<String> {
    read_typed_value_with_schema(client, node_id, None).await
}

/// 读单个节点的 Value；提供结构 schema 时把结构值解码为 JSON 文本。
pub async fn read_typed_value_with_schema(
    client: &ClientHandle,
    node_id: impl Into<NodeRef>,
    schema: Option<&StructSchema>,
) -> Result<String> {
    let node_id = node_id.into();
    let value = client.raw().read_value(node_id.as_ua_node_id()).await?;
    let variant = value.value().context("节点 Value 为空")?;
    if let Some(schema) = schema
        && let Some(json) = crate::client::structure::decode_structure_variant(variant, schema)
    {
        return Ok(json);
    }
    Ok(variant_to_string(variant))
}
