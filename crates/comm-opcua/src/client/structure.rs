//! 自定义 Structure DataType 的 JSON ↔ 二进制 ExtensionObject 编解码（客户端侧），
//! 以及按字段读写（读整值取字段；写字段走读-改-写）。
//!
//! 支持内置标量字段（boolean/int32/int64/double/string）与配置内枚举字段（按 Int32 编码，
//! 写入接受变体标签或整数），字段顺序由服务器 `StructureDefinition` 提供；线上编码为 OPC UA 二进制（小端）。
//!
//! 按字段写入是**读-改-写**：OPC UA 的写服务只能整值覆盖，协议层没有字段级写或
//! CAS，并发写同一结构点时后写会覆盖先写，调用方需自行接受这一语义。

use super::attributes::{
    EnumValue, StructFieldKind, StructFieldMeta, StructSchema, read_data_type, read_struct_schema,
    read_user_access_level, read_value_rank,
};
use super::handle::ClientHandle;
use super::node_ref::NodeRef;
use super::write::PreparedWrite;
use anyhow::{Context, Result, bail, ensure};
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
        StructFieldKind::Int32 | StructFieldKind::Enum => Some(Value::from(i32::from_le_bytes(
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

fn enum_choices(values: &[EnumValue]) -> String {
    values
        .iter()
        .map(|entry| format!("{}({})", entry.label, entry.value))
        .collect::<Vec<_>>()
        .join(", ")
}

/// 按枚举变体标签（大小写不敏感）或定义中的整数解析枚举值。
fn resolve_enum_text(values: &[EnumValue], trimmed: &str) -> Result<i32> {
    if let Ok(number) = trimmed.parse::<i32>() {
        anyhow::ensure!(
            values.iter().any(|entry| entry.value == number),
            "枚举值 {number} 不在定义中；可选: {}",
            enum_choices(values)
        );
        return Ok(number);
    }
    let entry = values
        .iter()
        .find(|entry| entry.label == trimmed || entry.label.eq_ignore_ascii_case(trimmed))
        .with_context(|| format!("未知枚举值 {trimmed}；可选: {}", enum_choices(values)))?;
    Ok(entry.value)
}

/// 把用户输入的字段文本按字段类型解析成 JSON 值。
///
/// boolean 接受大小写不敏感的 true/false；int32/int64 需在取值范围内；
/// double 必须是有限数字；string 保留原文（不剥引号、不裁剪空白）；
/// enum 接受变体标签（大小写不敏感）或定义中的整数。
pub(crate) fn parse_field_input(meta: &StructFieldMeta, input: &str) -> Result<Value> {
    let trimmed = input.trim();
    match meta.kind {
        StructFieldKind::Boolean => match trimmed.to_ascii_lowercase().as_str() {
            "true" => Ok(Value::Bool(true)),
            "false" => Ok(Value::Bool(false)),
            _ => bail!("字段值必须是 true/false，收到: {trimmed}"),
        },
        StructFieldKind::Int32 => {
            let number = trimmed.parse::<i32>().context("字段值必须是 Int32 整数")?;
            Ok(Value::from(number))
        }
        StructFieldKind::Enum => {
            let number = resolve_enum_text(&meta.enum_values, trimmed)?;
            Ok(Value::from(number))
        }
        StructFieldKind::Int64 => {
            let number = trimmed.parse::<i64>().context("字段值必须是 Int64 整数")?;
            Ok(Value::from(number))
        }
        StructFieldKind::Double => {
            let number = trimmed.parse::<f64>().context("字段值必须是数字")?;
            anyhow::ensure!(number.is_finite(), "字段值不能是 NaN/Infinity");
            Ok(Value::from(number))
        }
        StructFieldKind::String => Ok(Value::String(input.to_owned())),
    }
}

/// JSON 字段值 → 输入/展示文本：字符串返回原文，其余返回 JSON 文本。
pub(crate) fn field_text(kind: StructFieldKind, value: &Value) -> String {
    match (kind, value) {
        (StructFieldKind::String, Value::String(text)) => text.clone(),
        _ => value.to_string(),
    }
}

/// 把解码后的 JSON 文本转回字段表，供按字段读写合并使用。
pub(crate) fn decode_struct_object(
    variant: &ua::Variant,
    schema: &StructSchema,
) -> Result<Map<String, Value>> {
    let json = decode_structure_variant(variant, schema)
        .context("结构值无法解码（节点值不是自定义结构 ExtensionObject）")?;
    let value: Value =
        serde_json::from_str(&json).with_context(|| format!("结构值 JSON 解析失败: {json}"))?;
    match value {
        Value::Object(object) => Ok(object),
        _ => bail!("结构值解码结果不是 JSON 对象: {json}"),
    }
}

/// 从整值 JSON 文本里取某字段的展示文本（TUI 预填/展示用）；解析失败或缺字段返回 `None`。
///
/// 字符串字段返回原文（不带引号），数值/布尔返回 JSON 文本。
pub fn struct_field_display_from_json(json: &str, field: &str) -> Option<String> {
    let Value::Object(map) = serde_json::from_str::<Value>(json).ok()? else {
        return None;
    };
    match map.get(field)? {
        Value::String(text) => Some(text.clone()),
        other => Some(other.to_string()),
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
        encode_scalar(raw, field, &mut bytes)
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

fn encode_scalar(raw: &Value, field: &StructFieldMeta, bytes: &mut Vec<u8>) -> Result<()> {
    match field.kind {
        StructFieldKind::Boolean => {
            let value = raw.as_bool().context("必须是 true/false")?;
            bytes.push(u8::from(value));
        }
        StructFieldKind::Int32 => {
            let number = raw.as_i64().context("必须是整数")?;
            let value = i32::try_from(number).context("超出 Int32 范围")?;
            bytes.extend_from_slice(&value.to_le_bytes());
        }
        StructFieldKind::Enum => {
            let value = match raw {
                Value::String(label) => resolve_enum_text(&field.enum_values, label.trim())?,
                _ => {
                    let number = raw.as_i64().context("必须是整数或枚举标签")?;
                    let value = i32::try_from(number).context("超出 Int32 范围")?;
                    anyhow::ensure!(
                        field.enum_values.iter().any(|entry| entry.value == value),
                        "枚举值 {value} 不在定义中；可选: {}",
                        enum_choices(&field.enum_values)
                    );
                    value
                }
            };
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

/// 解析节点 DataType 对应的自定义结构 schema；非结构节点报错。
async fn struct_schema_of(client: &ClientHandle, node_id: &NodeRef) -> Result<StructSchema> {
    let data_type = read_data_type(client, node_id).await?;
    read_struct_schema(client, &data_type)
        .await?
        .with_context(|| format!("节点 {node_id} 不是自定义结构类型（DataType={data_type}）"))
}

fn field_meta<'a>(
    schema: &'a StructSchema,
    field: &str,
) -> Result<&'a super::attributes::StructFieldMeta> {
    schema
        .fields
        .iter()
        .find(|meta| meta.name == field)
        .with_context(|| {
            format!(
                "未知结构字段 {field}；可选: {}",
                schema
                    .fields
                    .iter()
                    .map(|meta| meta.name.as_str())
                    .collect::<Vec<_>>()
                    .join(", ")
            )
        })
}

/// 按字段读：读整值并解码为 JSON，返回指定字段的展示文本。
///
/// 字符串字段返回原文（不带引号），数值/布尔返回文本；节点不是自定义结构或
/// 字段不存在时报错。
pub async fn read_struct_field(
    client: &ClientHandle,
    node_id: impl Into<NodeRef>,
    field: &str,
) -> Result<String> {
    let node_id = node_id.into();
    let schema = struct_schema_of(client, &node_id).await?;
    let meta = field_meta(&schema, field)?;
    let value = client.raw().read_value(node_id.as_ua_node_id()).await?;
    let variant = value.value().context("节点 Value 为空")?;
    let object = decode_struct_object(variant, &schema)?;
    let raw = object
        .get(field)
        .with_context(|| format!("结构值缺少字段 {field}"))?;
    Ok(field_text(meta.kind, raw))
}

/// 按字段写的预检与编码：返回可直接提交（或进重连写入队列）的 [`PreparedWrite`]。
///
/// 读-改-写：先读当前整值解码为 JSON，只替换目标字段，其余字段原样保留，再按
/// 服务端 schema 重新编码为整值 ExtensionObject。协议层没有 CAS，并发写同一结构
/// 点时后写覆盖先写。
pub async fn prepare_struct_field_write(
    client: &ClientHandle,
    node_id: impl Into<NodeRef>,
    field: &str,
    input: &str,
) -> Result<PreparedWrite> {
    let node_id = node_id.into();
    let access = read_user_access_level(client, &node_id).await?;
    ensure!(access & 0x02 != 0, "当前用户没有写权限");
    let rank = read_value_rank(client, &node_id).await?;
    ensure!(rank == -1, "结构点位只支持标量写入，ValueRank={rank}");
    let schema = struct_schema_of(client, &node_id).await?;
    let meta = field_meta(&schema, field)?;
    let parsed =
        parse_field_input(meta, input).with_context(|| format!("结构字段 {field} 类型不匹配"))?;

    let value = client.raw().read_value(node_id.as_ua_node_id()).await?;
    let variant = value.value().context("节点 Value 为空")?;
    let mut object = decode_struct_object(variant, &schema)?;
    object.insert(field.to_owned(), parsed);
    let variant = encode_structure_variant(&Value::Object(object).to_string(), &schema)
        .with_context(|| format!("编码结构字段 {field} 失败"))?;
    Ok(PreparedWrite::new(node_id, ua::DataValue::new(variant)))
}

#[cfg(test)]
mod tests {
    use super::{
        decode_structure_variant, encode_structure_variant, field_text, parse_field_input,
    };
    use crate::client::NodeRef;
    use crate::client::attributes::{EnumValue, StructFieldKind, StructFieldMeta, StructSchema};
    use serde_json::Value;

    fn field(name: &str, kind: StructFieldKind) -> StructFieldMeta {
        StructFieldMeta {
            name: name.into(),
            kind,
            enum_values: Vec::new(),
        }
    }

    fn enum_field() -> StructFieldMeta {
        StructFieldMeta {
            name: "ModeSwitch".into(),
            kind: StructFieldKind::Enum,
            enum_values: vec![
                EnumValue {
                    value: 0,
                    label: "Idle".into(),
                },
                EnumValue {
                    value: 1,
                    label: "Run".into(),
                },
            ],
        }
    }

    fn schema() -> StructSchema {
        StructSchema {
            fields: vec![
                field("Kp", StructFieldKind::Double),
                field("Enabled", StructFieldKind::Boolean),
                field("Name", StructFieldKind::String),
                field("Mode", StructFieldKind::Int32),
                field("Count", StructFieldKind::Int64),
                enum_field(),
            ],
            encoding_id: Some(NodeRef::string(1, "PidParam__Encoding_DefaultBinary")),
        }
    }

    #[test]
    fn structure_variant_round_trips_json() {
        let schema = schema();
        let input = r#"{"Kp":1.5,"Enabled":true,"Name":"pid","Mode":7,"Count":-9,"ModeSwitch":1}"#;
        let variant = encode_structure_variant(input, &schema).expect("编码结构体失败");
        let json = decode_structure_variant(&variant, &schema).expect("解码结构体失败");
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&json).unwrap(),
            serde_json::from_str::<serde_json::Value>(input).unwrap()
        );
    }

    #[test]
    fn structure_enum_field_accepts_label_and_number() {
        let schema = schema();
        let by_label = encode_structure_variant(
            r#"{"Kp":1.0,"Enabled":true,"Name":"x","Mode":1,"Count":1,"ModeSwitch":"Run"}"#,
            &schema,
        )
        .expect("枚举字段应按变体标签编码");
        let by_number = encode_structure_variant(
            r#"{"Kp":1.0,"Enabled":true,"Name":"x","Mode":1,"Count":1,"ModeSwitch":1}"#,
            &schema,
        )
        .expect("枚举字段应按整数编码");
        assert_eq!(by_label, by_number);
        let json = decode_structure_variant(&by_label, &schema).expect("解码失败");
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&json).unwrap()["ModeSwitch"],
            serde_json::json!(1)
        );
        for invalid in ["Nope", "2"] {
            let input = format!(
                r#"{{"Kp":1.0,"Enabled":true,"Name":"x","Mode":1,"Count":1,"ModeSwitch":"{invalid}"}}"#
            );
            assert!(
                encode_structure_variant(&input, &schema).is_err(),
                "非法枚举输入应被拒绝: {invalid}"
            );
        }
        let numeric_out_of_definition =
            r#"{"Kp":1.0,"Enabled":true,"Name":"x","Mode":1,"Count":1,"ModeSwitch":2}"#;
        assert!(
            encode_structure_variant(numeric_out_of_definition, &schema).is_err(),
            "未定义的枚举整数值应被拒绝"
        );
    }

    #[test]
    fn field_input_parses_per_kind_and_formats_display_text() {
        let parse =
            |kind: StructFieldKind, input: &str| parse_field_input(&field("field", kind), input);
        assert_eq!(
            parse(StructFieldKind::Boolean, "TRUE").unwrap(),
            Value::Bool(true)
        );
        assert_eq!(
            parse(StructFieldKind::Boolean, " false ").unwrap(),
            Value::Bool(false)
        );
        assert!(parse(StructFieldKind::Boolean, "yes").is_err());

        assert_eq!(
            parse(StructFieldKind::Int32, " -7 ").unwrap(),
            Value::from(-7i32)
        );
        assert!(
            parse(StructFieldKind::Int32, "2147483648").is_err(),
            "超出 Int32 范围应报错"
        );

        assert_eq!(
            parse(StructFieldKind::Int64, "10000000000").unwrap(),
            Value::from(10000000000i64)
        );
        assert!(parse(StructFieldKind::Int64, "abc").is_err());

        assert_eq!(
            parse(StructFieldKind::Double, "2.5").unwrap(),
            Value::from(2.5f64)
        );
        assert!(
            parse(StructFieldKind::Double, "NaN").is_err(),
            "NaN 应被拒绝"
        );
        assert!(parse(StructFieldKind::Double, "inf").is_err());

        // 字符串保持原文（包括空格），展示文本不带 JSON 引号。
        assert_eq!(
            parse(StructFieldKind::String, " pid 1 ").unwrap(),
            Value::String(" pid 1 ".into())
        );

        let enum_meta = enum_field();
        assert_eq!(
            parse_field_input(&enum_meta, " run ").unwrap(),
            Value::from(1i32),
            "枚举标签应大小写不敏感"
        );
        assert_eq!(
            parse_field_input(&enum_meta, "0").unwrap(),
            Value::from(0i32)
        );
        let error = parse_field_input(&enum_meta, "Nope").unwrap_err();
        assert!(
            format!("{error:#}").contains("未知枚举值 Nope"),
            "{error:#}"
        );
        let error = parse_field_input(&enum_meta, "2").unwrap_err();
        assert!(
            format!("{error:#}").contains("枚举值 2 不在定义中"),
            "{error:#}"
        );

        assert_eq!(
            field_text(StructFieldKind::String, &Value::String("pid-1".into())),
            "pid-1"
        );
        assert_eq!(
            field_text(StructFieldKind::Double, &Value::from(1.5)),
            "1.5"
        );
        assert_eq!(
            field_text(StructFieldKind::Int64, &Value::from(12i64)),
            "12"
        );
        assert_eq!(
            field_text(StructFieldKind::Boolean, &Value::Bool(true)),
            "true"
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
                r#"{"Kp":1.5,"Enabled":true,"Name":"x","Mode":1,"Count":1,"ModeSwitch":1,"Extra":1}"#,
                &schema
            )
            .is_err(),
            "未知字段应报错"
        );
        assert!(
            encode_structure_variant(
                r#"{"Kp":"bad","Enabled":true,"Name":"x","Mode":1,"Count":1,"ModeSwitch":1}"#,
                &schema
            )
            .is_err(),
            "字段类型不符应报错"
        );
    }
}
