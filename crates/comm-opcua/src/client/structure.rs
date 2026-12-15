//! 自定义 Structure DataType 的 JSON ↔ 二进制 ExtensionObject 编解码（客户端侧）。
//!
//! v1 仅支持内置标量字段（boolean/int32/int64/double/string），字段顺序由服务器
//! `StructureDefinition` 提供；线上编码为 OPC UA 二进制（小端）。

use super::attributes::{StructFieldKind, StructSchema};
use anyhow::{Context, Result, bail};
use open62541::ua;
use serde_json::{Map, Value};

/// 把收到的 ExtensionObject 结构值解码成 JSON 字符串。
pub(crate) fn decode_structure_variant(
    variant: &ua::Variant,
    schema: &StructSchema,
) -> Option<String> {
    let extension = variant.to_scalar::<ua::ExtensionObject>()?;
    let (_, body) = extension.encoded_content_bytestring()?;
    let bytes = body.as_bytes()?;
    let mut offset = 0usize;
    let mut object = Map::new();
    for field in &schema.fields {
        let value = decode_scalar(bytes, &mut offset, field.kind)?;
        object.insert(field.name.clone(), value);
    }
    Some(Value::Object(object).to_string())
}

fn decode_scalar(bytes: &[u8], offset: &mut usize, kind: StructFieldKind) -> Option<Value> {
    let take = |offset: &mut usize, count: usize| -> Option<&[u8]> {
        let end = offset.checked_add(count)?;
        let slice = bytes.get(*offset..end)?;
        *offset = end;
        Some(slice)
    };
    match kind {
        StructFieldKind::Boolean => Some(Value::Bool(take(offset, 1)?[0] != 0)),
        StructFieldKind::Int32 => Some(Value::from(i32::from_le_bytes(
            take(offset, 4)?.try_into().ok()?,
        ))),
        StructFieldKind::Int64 => Some(Value::from(i64::from_le_bytes(
            take(offset, 8)?.try_into().ok()?,
        ))),
        StructFieldKind::Double => Some(Value::from(f64::from_le_bytes(
            take(offset, 8)?.try_into().ok()?,
        ))),
        StructFieldKind::String => {
            let length = i32::from_le_bytes(take(offset, 4)?.try_into().ok()?);
            if length <= 0 {
                return Some(Value::String(String::new()));
            }
            let raw = take(offset, usize::try_from(length).ok()?)?;
            let text = std::str::from_utf8(raw).ok()?;
            Some(Value::String(text.to_owned()))
        }
    }
}

/// 解析 JSON 对象文本为结构值的 ExtensionObject 标量 Variant。
pub(crate) fn encode_structure_variant(input: &str, schema: &StructSchema) -> Result<ua::Variant> {
    let value: Value = serde_json::from_str(input)
        .with_context(|| format!("结构体写入值不是合法 JSON: {input}"))?;
    let Value::Object(object) = value else {
        bail!("结构体写入值必须是 JSON 对象（如 {{\"Kp\":1.0}}）");
    };
    for key in object.keys() {
        if !schema.fields.iter().any(|field| &field.name == key) {
            bail!("未知结构字段 {key}");
        }
    }
    let mut bytes = Vec::new();
    for field in &schema.fields {
        let Some(raw) = object.get(&field.name) else {
            bail!("缺少结构字段 {}", field.name);
        };
        encode_scalar(raw, field.kind, &mut bytes)
            .with_context(|| format!("结构字段 {} 类型不匹配", field.name))?;
    }
    let encoding_id = schema
        .encoding_id
        .as_ref()
        .context("结构类型缺少二进制编码节点（HasEncoding）")?;
    Ok(ua::Variant::scalar(ua::ExtensionObject::from_encoded(
        encoding_id,
        &bytes,
    )))
}

fn encode_scalar(raw: &Value, kind: StructFieldKind, bytes: &mut Vec<u8>) -> Result<()> {
    match kind {
        StructFieldKind::Boolean => {
            let value = raw.as_bool().context("必须是 true/false")?;
            bytes.push(u8::from(value));
        }
        StructFieldKind::Int32 => {
            let number = raw.as_i64().context("必须是整数")?;
            let value = i32::try_from(number).context("超出 Int32 范围")?;
            bytes.extend_from_slice(&value.to_le_bytes());
        }
        StructFieldKind::Int64 => {
            let value = raw.as_i64().context("必须是整数")?;
            bytes.extend_from_slice(&value.to_le_bytes());
        }
        StructFieldKind::Double => {
            let number = raw
                .as_f64()
                .or_else(|| raw.as_i64().map(|n| n as f64))
                .context("必须是数字")?;
            anyhow::ensure!(number.is_finite(), "不能是 NaN/Infinity");
            bytes.extend_from_slice(&number.to_le_bytes());
        }
        StructFieldKind::String => {
            let text = raw.as_str().context("必须是字符串")?;
            let length = i32::try_from(text.len()).context("字符串过长")?;
            bytes.extend_from_slice(&length.to_le_bytes());
            bytes.extend_from_slice(text.as_bytes());
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{decode_structure_variant, encode_structure_variant};
    use crate::client::attributes::{StructFieldKind, StructFieldMeta, StructSchema};
    use open62541::ua;

    fn schema() -> StructSchema {
        StructSchema {
            fields: vec![
                StructFieldMeta {
                    name: "Kp".into(),
                    kind: StructFieldKind::Double,
                },
                StructFieldMeta {
                    name: "Enabled".into(),
                    kind: StructFieldKind::Boolean,
                },
                StructFieldMeta {
                    name: "Name".into(),
                    kind: StructFieldKind::String,
                },
                StructFieldMeta {
                    name: "Mode".into(),
                    kind: StructFieldKind::Int32,
                },
                StructFieldMeta {
                    name: "Count".into(),
                    kind: StructFieldKind::Int64,
                },
            ],
            encoding_id: Some(ua::NodeId::string(1, "PidParam__Encoding_DefaultBinary")),
        }
    }

    #[test]
    fn structure_variant_round_trips_json() {
        let schema = schema();
        let input = r#"{"Kp":1.5,"Enabled":true,"Name":"pid","Mode":7,"Count":-9}"#;
        let variant = encode_structure_variant(input, &schema).expect("编码结构体失败");
        let json = decode_structure_variant(&variant, &schema).expect("解码结构体失败");
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&json).unwrap(),
            serde_json::from_str::<serde_json::Value>(input).unwrap()
        );
    }

    #[test]
    fn structure_encoding_rejects_invalid_input() {
        let schema = schema();
        assert!(encode_structure_variant("not-json", &schema).is_err());
        assert!(
            encode_structure_variant(r#"{"Kp":1.5}"#, &schema).is_err(),
            "缺字段应报错"
        );
        assert!(
            encode_structure_variant(
                r#"{"Kp":1.5,"Enabled":true,"Name":"x","Mode":1,"Count":1,"Extra":1}"#,
                &schema
            )
            .is_err(),
            "未知字段应报错"
        );
        assert!(
            encode_structure_variant(
                r#"{"Kp":"bad","Enabled":true,"Name":"x","Mode":1,"Count":1}"#,
                &schema
            )
            .is_err(),
            "字段类型不符应报错"
        );
    }
}
