//! 自定义结构体的字段级读写辅助。
//!
//! 当前迁移版本中 `read_struct_schema` / 结构值编解码尚未迁移到 async-opcua，
//! 因此字段级写入会明确返回错误；`struct_field_display_from_json` 是纯文本解析，
//! 保留用于 TUI 展示整值 JSON 中的字段。

use crate::client::write::PreparedWrite;
use crate::client::{ClientHandle, NodeRef};
use anyhow::{Result, bail};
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

/// 按字段写结构点位（当前版本不支持，返回明确错误）。
pub async fn prepare_struct_field_write(
    _client: &ClientHandle,
    _node_id: impl Into<NodeRef>,
    _field: &str,
    _input: &str,
) -> Result<PreparedWrite> {
    bail!("async-opcua 迁移版本尚未实现自定义结构体字段级写入（缺少结构 schema 编解码）")
}
