//! 读取：单点、批量、只读取值。

use anyhow::{Context, Result};
use comm_core::PointQuality;
use opcua::types::{DataValue, ReadValueId, TimestampsToReturn};

use crate::client::attributes::StructSchema;
use crate::client::handle::ClientHandle;
use crate::client::node_ref::NodeRef;
use crate::mapping::{status_to_quality, variant_to_string_with_schema};

/// 批量读取的单项结果。
#[derive(Debug, Clone)]
pub struct BatchReadItem {
    pub node_id: NodeRef,
    pub status: opcua::types::StatusCode,
    pub value: Option<String>,
    pub quality: PointQuality,
}

/// 一次请求批量读取多个节点的 Value。
pub async fn read_values<N>(client: &ClientHandle, node_ids: &[N]) -> Result<Vec<BatchReadItem>>
where
    for<'a> &'a N: Into<NodeRef>,
{
    read_values_with_schemas(client, node_ids, &[]).await
}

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
    for schema in schemas.iter().flatten() {
        crate::structure::install_schema_loader(client, schema)?;
    }
    if node_refs.is_empty() {
        return Ok(Vec::new());
    }
    let reads = node_refs
        .iter()
        .map(|node_id| ReadValueId {
            node_id: node_id.to_ua_node_id(),
            attribute_id: opcua::types::AttributeId::Value as u32,
            ..Default::default()
        })
        .collect::<Vec<_>>();
    let data_values = client
        .session()
        .read(&reads, TimestampsToReturn::Both, 0.0)
        .await
        .context("批量 Read 请求失败")?;

    Ok(node_refs
        .into_iter()
        .zip(data_values)
        .enumerate()
        .map(|(index, (node_id, data_value))| {
            let schema = schemas.get(index).and_then(Option::as_ref);
            let value = data_value
                .value
                .as_ref()
                .map(|variant| variant_to_string_with_schema(variant, schema));
            let status = data_value.status.unwrap_or(opcua::types::StatusCode::Good);
            BatchReadItem {
                node_id,
                status,
                value,
                quality: status_to_quality(data_value.status),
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

pub async fn read_typed_value_with_schema(
    client: &ClientHandle,
    node_id: impl Into<NodeRef>,
    schema: Option<&StructSchema>,
) -> Result<String> {
    if let Some(schema) = schema {
        crate::structure::install_schema_loader(client, schema)?;
    }
    let node_id = node_id.into();
    let data_value = client
        .read_value(node_id.as_ua_node_id())
        .await
        .map_err(anyhow::Error::new)
        .with_context(|| format!("读取节点 {node_id} 失败"))?;
    read_data_value_to_string_with_schema(&data_value, schema)
}

fn read_data_value_to_string_with_schema(
    data_value: &DataValue,
    schema: Option<&StructSchema>,
) -> Result<String> {
    if let Some(status) = data_value.status
        && status.is_bad()
    {
        anyhow::bail!("节点返回 {status}");
    }
    let variant = data_value.value.as_ref().context("节点 Value 为空")?;
    Ok(variant_to_string_with_schema(variant, schema))
}
