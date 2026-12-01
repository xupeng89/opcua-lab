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

/// 标准库时间 → UA 时间戳；早于 Unix epoch 或超出 `i64` 范围时返回 `None`。
///
/// UA 的 `DateTime` 精度是 100ns，纳秒部分会被向下取整到 100ns。
pub(crate) fn systemtime_to_ua_datetime(time: SystemTime) -> Option<ua::DateTime> {
    let nanos = time.duration_since(UNIX_EPOCH).ok()?.as_nanos();
    let nanos = i128::try_from(nanos).ok()?;
    ua::DateTime::try_from_unix_timestamp_nanos(nanos).ok()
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
    // 数组没有标量分支，放在标量之后；ValueRank = 1 的变量才会走到这里。
    if let Some(values) = variant.to_array::<ua::Double>() {
        return format!(
            "[{}]",
            values
                .iter()
                .map(|v| format!("{:.3}", v.value()))
                .collect::<Vec<_>>()
                .join(", ")
        );
    }
    if let Some(values) = variant.to_array::<ua::Int32>() {
        return format!(
            "[{}]",
            values
                .iter()
                .map(|v| v.value().to_string())
                .collect::<Vec<_>>()
                .join(", ")
        );
    }
    if let Some(values) = variant.to_array::<ua::Boolean>() {
        return format!(
            "[{}]",
            values
                .iter()
                .map(|v| v.value().to_string())
                .collect::<Vec<_>>()
                .join(", ")
        );
    }
    if let Some(values) = variant.to_array::<ua::String>() {
        return format!(
            "[{}]",
            values
                .iter()
                .map(|v| v.as_str().unwrap_or("<invalid UTF-8>").to_owned())
                .collect::<Vec<_>>()
                .join(", ")
        );
    }
    format!("{variant:?}")
}

/// 去掉数组文本的 `[` `]` 与空白后按 `,` 切分；空文本得到空数组。
fn array_items(input: &str) -> Vec<&str> {
    input
        .trim()
        .trim_start_matches('[')
        .trim_end_matches(']')
        .split(',')
        .map(str::trim)
        .filter(|item| !item.is_empty())
        .collect()
}

/// 用户输入文本 → 按 DataType 解析出的写入 Variant（标量语义，ValueRank = -1）。
pub fn parse_write_variant(data_type: &ua::NodeId, input: &str) -> Result<ua::Variant> {
    parse_write_variant_by_rank(data_type, -1, input)
}

/// 带 ValueRank 的写入解析：DataType 节点无法区分标量/数组，必须由调用方先读 ValueRank。
pub fn parse_write_variant_by_rank(
    data_type: &ua::NodeId,
    value_rank: i32,
    input: &str,
) -> Result<ua::Variant> {
    let type_name = data_type_name(data_type);

    if value_rank == 1 {
        let items = array_items(input);
        return match type_name {
            "Double" => {
                let values = items
                    .iter()
                    .map(|item| {
                        let value = item.parse::<f64>()?;
                        anyhow::ensure!(value.is_finite(), "不能写入 NaN/Infinity");
                        Ok(ua::Double::new(value))
                    })
                    .collect::<Result<Vec<_>>>()?;
                Ok(ua::Variant::array(ua::Array::from_slice(&values)))
            }
            "Int32" => {
                let values = items
                    .iter()
                    .map(|item| Ok(ua::Int32::new(item.parse::<i32>()?)))
                    .collect::<Result<Vec<_>>>()?;
                Ok(ua::Variant::array(ua::Array::from_slice(&values)))
            }
            "Boolean" => {
                let values = items
                    .iter()
                    .map(|item| Ok(ua::Boolean::new(item.parse::<bool>()?)))
                    .collect::<Result<Vec<_>>>()?;
                Ok(ua::Variant::array(ua::Array::from_slice(&values)))
            }
            "String" => {
                let values = items
                    .iter()
                    .map(|item| ua::String::new(item).map_err(Into::into))
                    .collect::<Result<Vec<_>>>()?;
                Ok(ua::Variant::array(ua::Array::from_slice(&values)))
            }
            other => anyhow::bail!("数组写入暂不支持类型: {other}"),
        };
    }

    anyhow::ensure!(value_rank == -1, "仅支持 ValueRank = -1 或 1");

    Ok(match type_name {
        "Boolean" => ua::Variant::scalar(ua::Boolean::new(input.parse::<bool>()?)),
        "Int32" => ua::Variant::scalar(ua::Int32::new(input.parse::<i32>()?)),
        "UInt32" => ua::Variant::scalar(ua::UInt32::new(input.parse::<u32>()?)),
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

    #[test]
    fn systemtime_roundtrips_through_ua_datetime() {
        // 毫秒是 100ns 的整数倍，往返应完全相等。
        let timestamp = UNIX_EPOCH + std::time::Duration::from_millis(1_707_482_096_123);
        let datetime = systemtime_to_ua_datetime(timestamp).expect("转 UA 时间失败");
        assert_eq!(ua_datetime_to_systemtime(&datetime), Some(timestamp));
    }

    #[test]
    fn pre_epoch_systemtime_has_no_ua_datetime() {
        let timestamp = UNIX_EPOCH - std::time::Duration::from_secs(1);
        assert!(systemtime_to_ua_datetime(timestamp).is_none());
    }

    fn double_node() -> ua::NodeId {
        ua::NodeId::ns0(open62541_sys::UA_NS0ID_DOUBLE)
    }

    fn int32_node() -> ua::NodeId {
        ua::NodeId::ns0(open62541_sys::UA_NS0ID_INT32)
    }

    #[test]
    fn array_variants_render_with_brackets() {
        let variant = parse_write_variant_by_rank(&double_node(), 1, "[1, 2.5]").unwrap();
        assert_eq!(variant_to_string(&variant), "[1.000, 2.500]");

        let variant = parse_write_variant_by_rank(&int32_node(), 1, "3, -4").unwrap();
        assert_eq!(variant_to_string(&variant), "[3, -4]");
    }

    #[test]
    fn array_write_parsing_is_forgiving() {
        let variant = parse_write_variant_by_rank(&double_node(), 1, " 1 , 2 ,3 ").unwrap();
        assert_eq!(variant_to_string(&variant), "[1.000, 2.000, 3.000]");

        assert!(parse_write_variant_by_rank(&double_node(), 1, "[1.0, x]").is_err());
        assert!(parse_write_variant_by_rank(&int32_node(), 1, "[1.5]").is_err());
        assert!(
            parse_write_variant_by_rank(&double_node(), 1, "[NaN]").is_err(),
            "数组写入必须拒绝 NaN"
        );
    }

    #[test]
    fn scalar_write_still_requires_rank_minus_one() {
        assert_eq!(
            variant_to_string(&parse_write_variant(&double_node(), "2.5").unwrap()),
            "2.500"
        );

        let error =
            parse_write_variant_by_rank(&double_node(), 2, "1.0").expect_err("多维数组不支持写入");
        assert!(error.to_string().contains("ValueRank"), "{error}");
    }
}
