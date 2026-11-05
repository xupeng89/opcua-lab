//! 协议层通用转换：UA 值/状态/类型 ⇄ 内部表示。
//!
//! 放在 `common` 而非 `client`，因为 Server 侧（`data_source`）与 Client 侧都要用；
//! 现状只有 Client 使用，是"数据方向不对称"的病根，后续 Server 侧复用同一套转换。

use anyhow::Result;
use comm_core::PointQuality;
use open62541::ua;
use std::time::{SystemTime, UNIX_EPOCH};

/// OPC UA StatusCode 质量位 → 内部统一质量。
///
/// `None`（DataValue 省略状态码）按 UA 规范视为 Good。
pub fn status_to_quality(status: Option<ua::StatusCode>) -> PointQuality {
    match status {
        None => PointQuality::Good,
        Some(code) if code.is_good() => PointQuality::Good,
        Some(code) if code.is_uncertain() => PointQuality::Uncertain,
        Some(_) => PointQuality::Bad,
    }
}

/// UA 时间戳 → 标准库时间；超出 `u64` 纳秒范围时返回 `None`。
pub(crate) fn ua_datetime_to_systemtime(time: &ua::DateTime) -> Option<SystemTime> {
    let nanos = time.as_unix_timestamp_nanos();
    let nanos = u64::try_from(nanos).ok()?;
    Some(UNIX_EPOCH + std::time::Duration::from_nanos(nanos))
}

/// Variant 标量 → 字符串；无法识别的类型退回 Debug 输出。
pub fn variant_to_string(variant: &ua::Variant) -> String {
    if let Some(v) = variant.to_scalar::<ua::Boolean>() {
        return v.value().to_string();
    }
    if let Some(v) = variant.to_scalar::<ua::Int32>() {
        return v.value().to_string();
    }
    if let Some(v) = variant.to_scalar::<ua::Int64>() {
        return v.value().to_string();
    }
    if let Some(v) = variant.to_scalar::<ua::UInt32>() {
        return v.value().to_string();
    }
    if let Some(v) = variant.to_scalar::<ua::UInt64>() {
        return v.value().to_string();
    }
    if let Some(v) = variant.to_scalar::<ua::Double>() {
        return format!("{:.3}", v.value());
    }
    if let Some(v) = variant.to_scalar::<ua::String>() {
        return v.as_str().unwrap_or("<invalid UTF-8>").to_owned();
    }
    format!("{variant:?}")
}

/// 用户输入文本 → 按 DataType 解析出的写入 Variant。
pub fn parse_write_variant(data_type: &ua::NodeId, input: &str) -> Result<ua::Variant> {
    Ok(match data_type_name(data_type) {
        "Boolean" => ua::Variant::scalar(ua::Boolean::new(input.parse::<bool>()?)),
        "Int32" => ua::Variant::scalar(ua::Int32::new(input.parse::<i32>()?)),
        "Int64" => ua::Variant::scalar(ua::Int64::new(input.parse::<i64>()?)),
        "Double" => {
            let value = input.parse::<f64>()?;
            anyhow::ensure!(value.is_finite(), "不能写入 NaN/Infinity");
            ua::Variant::scalar(ua::Double::new(value))
        }
        "String" => ua::Variant::scalar(ua::String::new(input)?),
        other => anyhow::bail!("暂不支持写入类型: {other}"),
    })
}

/// DataType 节点 ID → 类型名；仅覆盖本工程支持的内置类型。
pub fn data_type_name(data_type: &ua::NodeId) -> &'static str {
    match format!("{data_type:?}").as_str() {
        "\"i=1\"" => "Boolean",
        "\"i=2\"" => "SByte",
        "\"i=3\"" => "Byte",
        "\"i=4\"" => "Int16",
        "\"i=5\"" => "UInt16",
        "\"i=6\"" => "Int32",
        "\"i=7\"" => "UInt32",
        "\"i=8\"" => "Int64",
        "\"i=9\"" => "UInt64",
        "\"i=10\"" => "Float",
        "\"i=11\"" => "Double",
        "\"i=12\"" => "String",
        _ => "Unknown",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // OPC UA 状态码质量位：Good=0x00，Uncertain=0x40...，Bad=0x80...
    #[test]
    fn status_quality_mapping() {
        assert_eq!(status_to_quality(None), PointQuality::Good);
        assert_eq!(
            status_to_quality(Some(ua::StatusCode::GOOD)),
            PointQuality::Good
        );
        assert_eq!(
            status_to_quality(Some(ua::StatusCode::UNCERTAIN)),
            PointQuality::Uncertain
        );
        assert_eq!(
            status_to_quality(Some(ua::StatusCode::BAD)),
            PointQuality::Bad
        );
    }
}
