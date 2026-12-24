//! OPC UA 类型映射：Variant / DataValue / NodeId / DataType / 状态码 / 时间戳。
//!
//! 原则：
//! - 不把 Variant 简单转成 `serde_json::Value` 后丢弃类型信息；
//! - 保留 StatusCode、SourceTimestamp、ServerTimestamp 与空值语义；
//! - 写入解析按目标 DataType 严格校验，不做隐式截断/放宽。

use comm_core::{PointQuality, PointValue, StructureField, StructureFieldValue, StructureValue};
use comm_points::{PointDataType, PointIoType};
use opcua::types::{
    Array, AttributeId, ByteString, DataTypeId, DataValue, DateTime, Guid, NodeId, StatusCode,
    TimestampsToReturn, Variant, VariantScalarTypeId,
};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use crate::client::attributes::StructSchema;
use crate::structure::{CompiledStruct, variant_to_dynamic_json};

/// 兼容别名。
pub type DataType = PointDataType;
/// 兼容别名。
pub type IoType = PointIoType;

/// 将 async-opcua `StatusCode` 映射为点位质量。
#[must_use]
pub fn status_to_quality(status: Option<StatusCode>) -> PointQuality {
    match status {
        None => PointQuality::Good,
        Some(code) if code.is_good() => PointQuality::Good,
        Some(code) if code.is_uncertain() => PointQuality::Uncertain,
        Some(_) => PointQuality::Bad,
    }
}

/// 将 `SystemTime` 转为 OPC UA `DateTime`。
#[must_use]
pub fn system_time_to_datetime(time: SystemTime) -> DateTime {
    let duration = time.duration_since(UNIX_EPOCH).unwrap_or(Duration::ZERO);
    // DateTime 以 1601-01-01 起的 100ns 为单位。
    const EPOCH_DIFF_100NS: i64 = 11_644_473_600 * 10_000_000;
    let ticks = i64::try_from(duration.as_nanos() / 100).unwrap_or(i64::MAX);
    DateTime::from(EPOCH_DIFF_100NS.saturating_add(ticks))
}

/// 将 OPC UA `DateTime` 转为 `SystemTime`（无效时间返回 `None`）。
#[must_use]
pub fn datetime_to_system_time(time: &DateTime) -> Option<SystemTime> {
    const EPOCH_DIFF_100NS: i64 = 11_644_473_600 * 10_000_000;
    let unix_ticks = i128::from(time.ticks()) - i128::from(EPOCH_DIFF_100NS);
    if unix_ticks < 0 {
        return None;
    }
    let nanos = u128::try_from(unix_ticks).ok()?.checked_mul(100)?;
    UNIX_EPOCH.checked_add(Duration::from_nanos(u64::try_from(nanos).ok()?))
}

/// 构造带时间与状态码的 `DataValue`（服务端发布用）。
#[must_use]
pub fn point_data_value(
    value: Option<&PointValue>,
    quality: PointQuality,
    source_timestamp: Option<SystemTime>,
) -> DataValue {
    let status = quality_to_status(quality);
    let timestamp = source_timestamp.map(system_time_to_datetime);
    DataValue {
        value: value.map(point_value_to_variant),
        status: Some(status),
        source_timestamp: timestamp,
        source_picoseconds: None,
        server_timestamp: timestamp,
        server_picoseconds: None,
    }
}

/// 与 [`point_data_value`] 相同，但允许结构点位使用类型编解码器生成 ExtensionObject。
#[must_use]
pub(crate) fn point_data_value_with_codec(
    value: Option<&PointValue>,
    quality: PointQuality,
    source_timestamp: Option<SystemTime>,
    structure: Option<&CompiledStruct>,
) -> DataValue {
    let status = quality_to_status(quality);
    let timestamp = source_timestamp.map(system_time_to_datetime);
    DataValue {
        value: value.map(|value| point_value_to_variant_with_codec(value, structure)),
        status: Some(status),
        source_timestamp: timestamp,
        source_picoseconds: None,
        server_timestamp: timestamp,
        server_picoseconds: None,
    }
}

/// 点位质量映射为 OPC UA 状态码。
#[must_use]
pub fn quality_to_status(quality: PointQuality) -> StatusCode {
    match quality {
        PointQuality::Good => StatusCode::Good,
        PointQuality::Uncertain => StatusCode::Uncertain,
        PointQuality::Bad => StatusCode::Bad,
    }
}

/// 将业务 `PointValue` 转为 OPC UA `Variant`，保留数组与结构信息。
#[must_use]
pub fn point_value_to_variant(value: &PointValue) -> Variant {
    match value {
        PointValue::Boolean(v) => Variant::Boolean(*v),
        PointValue::Int32(v) => Variant::Int32(*v),
        PointValue::Int64(v) => Variant::Int64(*v),
        PointValue::Double(v) => Variant::Double(*v),
        PointValue::String(v) => Variant::String(v.as_str().into()),
        PointValue::DoubleArray(values) => Array::new(
            VariantScalarTypeId::Double,
            values
                .iter()
                .map(|v| Variant::Double(*v))
                .collect::<Vec<_>>(),
        )
        .map_or_else(|_| Variant::Empty, |array| Variant::Array(Box::new(array))),
        PointValue::Int32Array(values) => Array::new(
            VariantScalarTypeId::Int32,
            values
                .iter()
                .map(|v| Variant::Int32(*v))
                .collect::<Vec<_>>(),
        )
        .map_or_else(|_| Variant::Empty, |array| Variant::Array(Box::new(array))),
        PointValue::Structure(structure) => structure_to_variant(structure),
    }
}

/// 解析 `PointValue` 为 Variant；结构值需要请求上下文提供对应结构编解码器。
#[must_use]
pub(crate) fn point_value_to_variant_with_codec(
    value: &PointValue,
    structure: Option<&CompiledStruct>,
) -> Variant {
    match (value, structure) {
        (PointValue::Structure(value), Some(codec)) => {
            codec.encode_variant(value).unwrap_or(Variant::Empty)
        }
        _ => point_value_to_variant(value),
    }
}

/// 结构体值转换为 `ExtensionObject`（默认二进制编码结构）或可读 JSON 形式。
///
/// 没有全局类型字典时，使用 `ExtensionObject` 的 null body 会丢失数据，因此这里在
/// 服务端内部以 `ExtensionObject` 编码需要类型定义；当前 v1 先转为结构化 `Variant::String`
/// 之外的明确表示由服务端结构注册表处理。此函数作为降级：使用 `Variant::ExtensionObject`
/// 当调用方提供编码器时替换。为保持 `mapping` 不依赖 `server`，返回 `Variant::Empty` 由
/// 上层决定结构映射；非结构的标量/数组不受影响。
fn structure_to_variant(_structure: &StructureValue) -> Variant {
    Variant::Empty
}

/// 解析 Variant 为业务 `PointValue`；结构 ExtensionObject 使用对应编解码器还原。
#[must_use]
pub(crate) fn variant_to_point_value_with_codec(
    variant: &Variant,
    structure: Option<&CompiledStruct>,
) -> Option<PointValue> {
    if let Some(codec) = structure
        && let Some(value) = codec.decode_point_value(variant)
    {
        return Some(value);
    }
    variant_to_point_value(variant)
}

/// 尝试把 OPC UA `Variant` 转为业务 `PointValue`。
#[must_use]
pub fn variant_to_point_value(variant: &Variant) -> Option<PointValue> {
    match variant {
        Variant::Boolean(v) => Some(PointValue::Boolean(*v)),
        Variant::SByte(v) => Some(PointValue::Int32(i32::from(*v))),
        Variant::Byte(v) => Some(PointValue::Int32(i32::from(*v))),
        Variant::Int16(v) => Some(PointValue::Int32(i32::from(*v))),
        Variant::UInt16(v) => Some(PointValue::Int32(i32::from(*v))),
        Variant::Int32(v) => Some(PointValue::Int32(*v)),
        Variant::UInt32(v) => i32::try_from(*v).ok().map(PointValue::Int32),
        Variant::Int64(v) => Some(PointValue::Int64(*v)),
        Variant::UInt64(v) => i64::try_from(*v).ok().map(PointValue::Int64),
        Variant::Float(v) => Some(PointValue::Double(f64::from(*v))),
        Variant::Double(v) => Some(PointValue::Double(*v)),
        Variant::String(v) => Some(PointValue::String(v.to_string())),
        Variant::Array(array) => array_to_point_value(array),
        _ => None,
    }
}

fn array_to_point_value(array: &Array) -> Option<PointValue> {
    match array.value_type {
        VariantScalarTypeId::Double => {
            let mut values = Vec::with_capacity(array.values.len());
            for item in &array.values {
                let Variant::Double(value) = item else {
                    return None;
                };
                values.push(*value);
            }
            Some(PointValue::DoubleArray(values))
        }
        VariantScalarTypeId::Int32 => {
            let mut values = Vec::with_capacity(array.values.len());
            for item in &array.values {
                let Variant::Int32(value) = item else {
                    return None;
                };
                values.push(*value);
            }
            Some(PointValue::Int32Array(values))
        }
        _ => None,
    }
}

/// Variant 的 `VariantTypeId` 名称（诊断/展示用）。
#[must_use]
pub fn variant_type_name(variant: &Variant) -> &'static str {
    match variant {
        Variant::Empty => "Empty",
        Variant::Boolean(_) => "Boolean",
        Variant::SByte(_) => "SByte",
        Variant::Byte(_) => "Byte",
        Variant::Int16(_) => "Int16",
        Variant::UInt16(_) => "UInt16",
        Variant::Int32(_) => "Int32",
        Variant::UInt32(_) => "UInt32",
        Variant::Int64(_) => "Int64",
        Variant::UInt64(_) => "UInt64",
        Variant::Float(_) => "Float",
        Variant::Double(_) => "Double",
        Variant::String(_) => "String",
        Variant::DateTime(_) => "DateTime",
        Variant::Guid(_) => "Guid",
        Variant::StatusCode(_) => "StatusCode",
        Variant::ByteString(_) => "ByteString",
        Variant::XmlElement(_) => "XmlElement",
        Variant::QualifiedName(_) => "QualifiedName",
        Variant::LocalizedText(_) => "LocalizedText",
        Variant::NodeId(_) => "NodeId",
        Variant::ExpandedNodeId(_) => "ExpandedNodeId",
        Variant::ExtensionObject(_) => "ExtensionObject",
        Variant::Variant(_) => "Variant",
        Variant::DataValue(_) => "DataValue",
        Variant::DiagnosticInfo(_) => "DiagnosticInfo",
        _ => "Array",
    }
}

/// 将 Variant 转为人类可读字符串（TUI/日志；不作为写入解析的唯一依据）。
#[must_use]
pub fn variant_to_string(variant: &Variant) -> String {
    variant_to_string_with_schema(variant, None)
}

/// 将 Variant 转为可读字符串；提供结构 schema 时把结构 ExtensionObject 展开为 JSON。
#[must_use]
pub fn variant_to_string_with_schema(variant: &Variant, schema: Option<&StructSchema>) -> String {
    match variant {
        Variant::Empty => String::new(),
        Variant::Boolean(v) => v.to_string(),
        Variant::SByte(v) => v.to_string(),
        Variant::Byte(v) => v.to_string(),
        Variant::Int16(v) => v.to_string(),
        Variant::UInt16(v) => v.to_string(),
        Variant::Int32(v) => v.to_string(),
        Variant::UInt32(v) => v.to_string(),
        Variant::Int64(v) => v.to_string(),
        Variant::UInt64(v) => v.to_string(),
        Variant::Float(v) => v.to_string(),
        Variant::Double(v) => v.to_string(),
        Variant::String(v) => v.to_string(),
        Variant::DateTime(v) => datetime_to_system_time(v)
            .map(format_system_time)
            .unwrap_or_else(|| v.to_string()),
        Variant::Guid(v) => v.to_string(),
        Variant::StatusCode(v) => v.to_string(),
        Variant::ByteString(v) => v.as_base64(),
        Variant::NodeId(v) => v.to_string(),
        Variant::ExpandedNodeId(v) => v.to_string(),
        Variant::QualifiedName(v) => v.to_string(),
        Variant::LocalizedText(v) => v.text.to_string(),
        Variant::XmlElement(v) => v.to_string(),
        Variant::Array(array) => {
            let items = array
                .values
                .iter()
                .map(variant_to_string)
                .collect::<Vec<_>>()
                .join(",");
            format!("[{items}]")
        }
        Variant::ExtensionObject(_) => schema
            .and_then(|schema| variant_to_dynamic_json(schema, variant))
            .unwrap_or_else(|| "<ExtensionObject>".to_owned()),
        other => format!("{other}"),
    }
}

/// 按 `PointDataType` 解析文本输入为 Variant。
pub fn parse_text_for_data_type(input: &str, data_type: PointDataType) -> Result<Variant, String> {
    let trimmed = input.trim();
    match data_type {
        PointDataType::Boolean => match trimmed.to_ascii_lowercase().as_str() {
            "true" | "1" => Ok(Variant::Boolean(true)),
            "false" | "0" => Ok(Variant::Boolean(false)),
            _ => Err(format!("无法将 '{input}' 解析为 Boolean")),
        },
        PointDataType::Int32 | PointDataType::Enum => trimmed
            .parse::<i32>()
            .map(Variant::Int32)
            .map_err(|_| format!("无法将 '{input}' 解析为 Int32")),
        PointDataType::Int64 => trimmed
            .parse::<i64>()
            .map(Variant::Int64)
            .map_err(|_| format!("无法将 '{input}' 解析为 Int64")),
        PointDataType::Double => trimmed
            .parse::<f64>()
            .map(Variant::Double)
            .map_err(|_| format!("无法将 '{input}' 解析为 Double")),
        PointDataType::String => Ok(Variant::String(input.into())),
        PointDataType::DoubleArray => {
            let values = parse_array_text::<f64>(trimmed)?;
            Array::new(
                VariantScalarTypeId::Double,
                values.into_iter().map(Variant::Double).collect::<Vec<_>>(),
            )
            .map(|array| Variant::Array(Box::new(array)))
            .map_err(|_| "DoubleArray 内容与类型不匹配".to_owned())
        }
        PointDataType::Int32Array => {
            let values = parse_array_text::<i32>(trimmed)?;
            Array::new(
                VariantScalarTypeId::Int32,
                values.into_iter().map(Variant::Int32).collect::<Vec<_>>(),
            )
            .map(|array| Variant::Array(Box::new(array)))
            .map_err(|_| "Int32Array 内容与类型不匹配".to_owned())
        }
        PointDataType::Struct | PointDataType::Structure => {
            Err("结构类型必须通过结构字段或结构注册表解析".to_owned())
        }
    }
}

fn parse_array_text<T: std::str::FromStr>(input: &str) -> Result<Vec<T>, String> {
    let trimmed = input.trim();
    let inner = trimmed
        .strip_prefix('[')
        .and_then(|s| s.strip_suffix(']'))
        .unwrap_or(trimmed);
    if inner.trim().is_empty() {
        return Ok(Vec::new());
    }
    inner
        .split(',')
        .map(|part| {
            part.trim()
                .parse::<T>()
                .map_err(|_| format!("无法解析数组元素 '{}'", part.trim()))
        })
        .collect()
}

/// 写入类型校验：检查 Variant 是否与目标 DataType 兼容。
pub fn validate_variant_for_data_type(
    variant: &Variant,
    data_type: PointDataType,
) -> Result<(), &'static str> {
    let ok = match data_type {
        PointDataType::Boolean => matches!(variant, Variant::Boolean(_)),
        PointDataType::Int32 | PointDataType::Enum => matches!(
            variant,
            Variant::Int32(_)
                | Variant::Int16(_)
                | Variant::SByte(_)
                | Variant::Byte(_)
                | Variant::UInt16(_)
        ),
        PointDataType::Int64 => matches!(
            variant,
            Variant::Int64(_) | Variant::Int32(_) | Variant::Int16(_) | Variant::SByte(_)
        ),
        PointDataType::Double => matches!(
            variant,
            Variant::Double(_) | Variant::Float(_) | Variant::Int32(_) | Variant::Int64(_)
        ),
        PointDataType::String => matches!(variant, Variant::String(_)),
        PointDataType::DoubleArray => matches!(
            variant,
            Variant::Array(array) if array.value_type == VariantScalarTypeId::Double
        ),
        PointDataType::Int32Array => matches!(
            variant,
            Variant::Array(array) if array.value_type == VariantScalarTypeId::Int32
        ),
        PointDataType::Struct | PointDataType::Structure => {
            matches!(variant, Variant::ExtensionObject(_))
        }
    };
    if ok {
        Ok(())
    } else {
        Err("Variant 类型与点位 DataType 不匹配")
    }
}

/// 数值范围校验（仅数值标量，单位与 `WriteLimits` 一致）。
#[must_use]
pub fn numeric_value(variant: &Variant) -> Option<f64> {
    match variant {
        Variant::SByte(v) => Some(f64::from(*v)),
        Variant::Byte(v) => Some(f64::from(*v)),
        Variant::Int16(v) => Some(f64::from(*v)),
        Variant::UInt16(v) => Some(f64::from(*v)),
        Variant::Int32(v) => Some(f64::from(*v)),
        Variant::UInt32(v) => Some(f64::from(*v)),
        Variant::Int64(v) => Some(*v as f64),
        Variant::UInt64(v) => Some(*v as f64),
        Variant::Float(v) => Some(f64::from(*v)),
        Variant::Double(v) => Some(*v),
        _ => None,
    }
}

/// `PointIoType` 映射为 UA 属性字符串。
#[must_use]
pub const fn io_type_label(io_type: PointIoType) -> &'static str {
    io_type.label()
}

/// `PointDataType` 映射为标准 `DataTypeId`。
#[must_use]
pub fn data_type_node_id(data_type: PointDataType) -> NodeId {
    let id = match data_type {
        PointDataType::Boolean => DataTypeId::Boolean,
        PointDataType::Int32 | PointDataType::Enum => DataTypeId::Int32,
        PointDataType::Int64 => DataTypeId::Int64,
        PointDataType::Double | PointDataType::DoubleArray => DataTypeId::Double,
        PointDataType::String => DataTypeId::String,
        PointDataType::Int32Array => DataTypeId::Int32,
        PointDataType::Struct | PointDataType::Structure => DataTypeId::Structure,
    };
    NodeId::from(id)
}

/// 从 DataType NodeId 得到可读名称。
#[must_use]
pub fn data_type_name(node_id: &NodeId) -> String {
    builtin_data_type_name(node_id)
        .map(str::to_owned)
        .unwrap_or_else(|| node_id.to_string())
}

/// 内置 DataType NodeId → 名称（仅 ns=0 数值 id）。
#[must_use]
pub fn builtin_data_type_name(node_id: &NodeId) -> Option<&'static str> {
    if node_id.namespace != 0 {
        return None;
    }
    let opcua::types::Identifier::Numeric(id) = node_id.identifier else {
        return None;
    };
    Some(match id {
        1 => "Boolean",
        2 => "SByte",
        3 => "Byte",
        4 => "Int16",
        5 => "UInt16",
        6 => "Int32",
        7 => "UInt32",
        8 => "Int64",
        9 => "UInt64",
        10 => "Float",
        11 => "Double",
        12 => "String",
        13 => "DateTime",
        14 => "Guid",
        15 => "ByteString",
        16 => "XmlElement",
        17 => "NodeId",
        18 => "ExpandedNodeId",
        19 => "StatusCode",
        20 => "QualifiedName",
        21 => "LocalizedText",
        22 => "Structure",
        23 => "DataValue",
        24 => "BaseDataType",
        25 => "DiagnosticInfo",
        29 => "Enumeration",
        _ => return None,
    })
}

fn format_system_time(time: SystemTime) -> String {
    let millis = time
        .duration_since(UNIX_EPOCH)
        .map(|duration| u64::try_from(duration.as_millis()).unwrap_or(u64::MAX))
        .unwrap_or(0);
    crate::client::diagnostics::unix_millis_to_rfc3339(millis)
}

/// 访问级别位（`AccessLevel` / `UserAccessLevel`）。
#[must_use]
pub fn access_level_bits(read: bool, write: bool) -> u8 {
    let mut bits = 0;
    if read {
        bits |= 0x01;
    }
    if write {
        bits |= 0x02;
    }
    bits
}

/// 将 `DataValue` 转为业务可读结构（保留状态与时间戳）。
#[derive(Debug, Clone)]
pub struct MappedDataValue {
    pub variant: Option<Variant>,
    pub status: StatusCode,
    pub source_timestamp: Option<SystemTime>,
    pub server_timestamp: Option<SystemTime>,
    pub raw_type: &'static str,
}

impl MappedDataValue {
    #[must_use]
    pub fn from_data_value(value: &DataValue) -> Self {
        Self {
            variant: value.value.clone(),
            status: value.status.unwrap_or(StatusCode::Good),
            source_timestamp: value
                .source_timestamp
                .as_ref()
                .and_then(datetime_to_system_time),
            server_timestamp: value
                .server_timestamp
                .as_ref()
                .and_then(datetime_to_system_time),
            raw_type: value.value.as_ref().map_or("Empty", variant_type_name),
        }
    }

    #[must_use]
    pub fn quality(&self) -> PointQuality {
        status_to_quality(Some(self.status))
    }

    #[must_use]
    pub fn display_string(&self) -> String {
        self.variant
            .as_ref()
            .map(variant_to_string)
            .unwrap_or_default()
    }
}

/// 时间戳返回选项（内部使用）。
pub const DEFAULT_TIMESTAMPS: TimestampsToReturn = TimestampsToReturn::Both;
/// 读取属性默认 NodeId 类型。
pub type Attribute = AttributeId;

/// 空 `ByteString` 构造辅助（保留原始字节类型）。
#[must_use]
pub fn byte_string(bytes: Vec<u8>) -> Variant {
    Variant::ByteString(ByteString::from(bytes))
}

/// Guid 解析辅助。
pub fn parse_guid(input: &str) -> Result<Guid, String> {
    input
        .parse::<Guid>()
        .map_err(|_| format!("无法解析 Guid: {input}"))
}

/// 把结构字段列表编码为诊断字符串（当前结构 ExtensionObject 需要类型注册表）。
#[must_use]
pub fn structure_fields_debug(fields: &[StructureField]) -> String {
    fields
        .iter()
        .map(|field| {
            let value = match &field.value {
                StructureFieldValue::Boolean(v) => v.to_string(),
                StructureFieldValue::Int32(v) => v.to_string(),
                StructureFieldValue::Int64(v) => v.to_string(),
                StructureFieldValue::Double(v) => v.to_string(),
                StructureFieldValue::String(v) => v.clone(),
                StructureFieldValue::DoubleArray(values) => format!(
                    "[{}]",
                    values
                        .iter()
                        .map(ToString::to_string)
                        .collect::<Vec<_>>()
                        .join(", ")
                ),
                StructureFieldValue::Int32Array(values) => format!(
                    "[{}]",
                    values
                        .iter()
                        .map(ToString::to_string)
                        .collect::<Vec<_>>()
                        .join(", ")
                ),
                StructureFieldValue::Structure(v) => {
                    format!("{{{}}}", structure_fields_debug(&v.fields))
                }
                StructureFieldValue::StructureArray(values) => format!(
                    "[{}]",
                    values
                        .iter()
                        .map(|value| format!("{{{}}}", structure_fields_debug(&value.fields)))
                        .collect::<Vec<_>>()
                        .join(", ")
                ),
                StructureFieldValue::Null => "null".to_owned(),
            };
            format!("{}={value}", field.name)
        })
        .collect::<Vec<_>>()
        .join(", ")
}
