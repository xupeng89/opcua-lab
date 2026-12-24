//! 自定义结构体的字段级读写辅助。
//!
//! 字段级写入采用读-改-写：读取当前结构值（由 `DynamicTypeLoader` 解码为
//! `DynamicStructure`），替换目标字段后重新编码为 `ExtensionObject`。

use crate::client::attributes::read_point_metadata;
use crate::client::write::PreparedWrite;
use crate::client::{ClientHandle, NodeRef};
use crate::structure::{CompiledStruct, parse_field_input};
use anyhow::{Context, Result, bail};
use opcua::types::{Variant, custom::DynamicStructure};
use serde_json::Value;

/// 从整值 JSON 文本里取某字段的展示文本；解析失败或缺字段返回 `None`。
pub fn struct_field_display_from_json(json: &str, field: &str) -> Option<String> {
    let Value::Object(map) = serde_json::from_str::<Value>(json).ok()? else {
        return None;
    };
    match map.get(field)? {
        Value::String(text) => Some(text.clone()),
        other => Some(other.to_string()),
    }
}

/// 按字段写结构点位：读取当前整值，替换单个字段后生成写入值。
pub async fn prepare_struct_field_write(
    client: &ClientHandle,
    node_id: impl Into<NodeRef>,
    field: &str,
    input: &str,
) -> Result<PreparedWrite> {
    let node_id = node_id.into();
    let metadata = read_point_metadata(client, &node_id)
        .await
        .with_context(|| format!("读取结构点位 {node_id} 元数据失败"))?;
    let schema = metadata
        .struct_schema
        .as_ref()
        .with_context(|| format!("节点 {node_id} 不是自定义结构点位"))?;
    let field_meta = schema
        .fields
        .iter()
        .find(|meta| meta.name == field)
        .with_context(|| format!("结构类型没有字段 {field}"))?;
    let compiled = CompiledStruct::from_schema(schema)?;
    let new_value = parse_field_input(field_meta, input)?;

    let data_value = client
        .read_value(node_id.as_ua_node_id())
        .await
        .map_err(anyhow::Error::new)
        .with_context(|| format!("读取结构点位 {node_id} 当前值失败"))?;
    if let Some(status) = data_value.status
        && status.is_bad()
    {
        bail!("读取结构点位 {node_id} 返回 {status}");
    }
    let current = data_value.value.as_ref().context("结构点位当前值为空")?;
    let Variant::ExtensionObject(object) = current else {
        bail!(
            "结构点位返回的不是 ExtensionObject（实际 {}）",
            crate::mapping::variant_type_name(current)
        );
    };
    let dynamic = object
        .inner_as::<DynamicStructure>()
        .context("结构点位当前值无法按结构 schema 解码")?;
    let updated = compiled.replace_field(dynamic, &field_meta.name, new_value)?;
    Ok(PreparedWrite::new_with_structure(
        node_id,
        updated,
        schema.clone(),
    ))
}
