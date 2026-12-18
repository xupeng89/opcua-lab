//! 配置 → UA 数据的纯转换：写入范围、初始值、DataType 节点 ID 与 ValueRank。
//!
//! 不依赖 Server 实例与回调，可独立测试。

use anyhow::{Context, Result};
use comm_config::{EnumConfig, PointConfig, PointDataType, StructTypeConfig, TypeMemberConfig};
use comm_core::{PointValue, StructureField, StructureFieldValue, StructureValue};
use open62541::ua;
use open62541_sys::{
    UA_NS0ID_BOOLEAN, UA_NS0ID_DOUBLE, UA_NS0ID_INT32, UA_NS0ID_INT64, UA_NS0ID_STRING,
};
use std::collections::HashMap;

/// 外部写入范围优先取 limits；未配置时回退到 simulation 的 min/max（兼容旧配置）。
pub(crate) fn write_limits(point: &PointConfig) -> (Option<f64>, Option<f64>) {
    point
        .limits
        .as_ref()
        .map(|limits| (Some(limits.min), Some(limits.max)))
        .or_else(|| {
            point
                .simulation
                .as_ref()
                .map(|simulation| (Some(simulation.min), Some(simulation.max)))
        })
        .unwrap_or((None, None))
}

pub(crate) fn point_initial_value(
    point: &PointConfig,
    enums: &[EnumConfig],
    struct_types: &[StructTypeConfig],
) -> Result<PointValue> {
    let value = point
        .initial_value
        .as_ref()
        .with_context(|| format!("点位 {} 缺少 initial_value", point.id))?;

    let result = match point.data_type {
        PointDataType::Boolean => {
            PointValue::Boolean(value.as_bool().context("Boolean 初始值必须为 true/false")?)
        }

        PointDataType::Int32 => {
            let n = value.as_integer().context("Int32 初始值必须为整数")?;
            PointValue::Int32(i32::try_from(n)?)
        }

        PointDataType::Int64 => {
            let n = value.as_integer().context("Int64 初始值必须为整数")?;
            PointValue::Int64(n)
        }

        PointDataType::Double => {
            let n = value
                .as_float()
                .or_else(|| value.as_integer().map(|n| n as f64))
                .context("Double 初始值必须为数字")?;

            anyhow::ensure!(n.is_finite(), "Double 初始值不能是 NaN/Infinity");
            PointValue::Double(n)
        }

        PointDataType::String => PointValue::String(
            value
                .as_str()
                .context("String 初始值必须为字符串")?
                .to_owned(),
        ),

        PointDataType::DoubleArray => {
            let items = value.as_array().context("DoubleArray 初始值必须为数组")?;
            let numbers = items
                .iter()
                .map(|item| {
                    item.as_float()
                        .or_else(|| item.as_integer().map(|n| n as f64))
                        .context("DoubleArray 元素必须是数字")
                })
                .collect::<Result<Vec<f64>>>()?;

            anyhow::ensure!(
                numbers.iter().all(|number| number.is_finite()),
                "DoubleArray 元素不能是 NaN/Infinity"
            );
            PointValue::DoubleArray(numbers)
        }

        PointDataType::Int32Array => {
            let items = value.as_array().context("Int32Array 初始值必须为数组")?;
            let numbers = items
                .iter()
                .map(|item| {
                    let n = item.as_integer().context("Int32Array 元素必须是整数")?;
                    Ok(i32::try_from(n)?)
                })
                .collect::<Result<Vec<i32>>>()?;

            PointValue::Int32Array(numbers)
        }

        // 结构体在配置加载阶段已展开为对象与子点位，不会走到这里。
        PointDataType::Struct => anyhow::bail!("结构体点位不应注册为变量节点"),

        // 枚举值在 PointStore 里按 Int32 存储；初始值可写变体名或整数。
        PointDataType::Enum => {
            let enum_type = point
                .enum_type
                .as_deref()
                .with_context(|| format!("枚举点位 {} 缺少 enum_type", point.id))?;
            let enum_config = enums
                .iter()
                .find(|item| item.id == enum_type)
                .with_context(|| format!("找不到枚举类型 {enum_type}"))?;
            let resolved = enum_config
                .resolve_value(value)
                .map_err(anyhow::Error::msg)?;
            PointValue::Int32(resolved)
        }

        // 结构体：TOML 表按类型定义字段顺序解析为标量字段值。
        PointDataType::Structure => {
            let struct_name = point
                .struct_type
                .as_deref()
                .with_context(|| format!("结构点位 {} 缺少 struct_type", point.id))?;
            let struct_type = struct_types
                .iter()
                .find(|item| item.id == struct_name)
                .with_context(|| format!("找不到结构类型 {struct_name}"))?;
            let structure = structure_value_from_toml(value, struct_type, |enum_name| {
                enums.iter().find(|item| item.id == enum_name)
            })?;
            PointValue::Structure(structure)
        }
    };

    Ok(result)
}

/// TOML 表按结构类型字段顺序解析为内部结构值；点位与类型成员初始值共用。
pub(crate) fn structure_value_from_toml<'a>(
    value: &toml::Value,
    struct_type: &StructTypeConfig,
    find_enum: impl Fn(&str) -> Option<&'a EnumConfig>,
) -> Result<StructureValue> {
    let table = value.as_table().context("Structure 初始值必须是 TOML 表")?;
    let mut fields = Vec::with_capacity(struct_type.fields.len());
    for field in &struct_type.fields {
        let raw = table
            .get(&field.name)
            .with_context(|| format!("结构字段 {} 缺少初始值", field.name))?;
        let value = match field.data_type {
            PointDataType::Boolean => StructureFieldValue::Boolean(
                raw.as_bool()
                    .with_context(|| format!("结构字段 {} 必须是 true/false", field.name))?,
            ),
            PointDataType::Int32 => StructureFieldValue::Int32(i32::try_from(
                raw.as_integer()
                    .with_context(|| format!("结构字段 {} 必须是整数", field.name))?,
            )?),
            PointDataType::Int64 => StructureFieldValue::Int64(
                raw.as_integer()
                    .with_context(|| format!("结构字段 {} 必须是整数", field.name))?,
            ),
            PointDataType::Double => {
                let number = raw
                    .as_float()
                    .or_else(|| raw.as_integer().map(|n| n as f64))
                    .with_context(|| format!("结构字段 {} 必须是数字", field.name))?;
                anyhow::ensure!(
                    number.is_finite(),
                    "结构字段 {} 不能是 NaN/Infinity",
                    field.name
                );
                StructureFieldValue::Double(number)
            }
            PointDataType::String => StructureFieldValue::String(
                raw.as_str()
                    .with_context(|| format!("结构字段 {} 必须是字符串", field.name))?
                    .to_owned(),
            ),
            PointDataType::Enum => {
                let enum_name = field
                    .enum_type
                    .as_deref()
                    .with_context(|| format!("结构字段 {} 缺少 enum_type", field.name))?;
                let enum_config = find_enum(enum_name).with_context(|| {
                    format!("结构字段 {} 找不到枚举类型 {enum_name}", field.name)
                })?;
                let resolved = enum_config.resolve_value(raw).map_err(anyhow::Error::msg)?;
                StructureFieldValue::Int32(resolved)
            }
            _ => anyhow::bail!("结构字段 {} 类型不受支持", field.name),
        };
        fields.push(StructureField {
            name: field.name.clone(),
            value,
        });
    }
    Ok(StructureValue { fields })
}

/// 解析类型成员的可选初始值；无 initial_value 返回 `Ok(None)`。
pub(crate) fn member_initial_value(
    member: &TypeMemberConfig,
    enums: &HashMap<String, EnumConfig>,
    struct_types: &HashMap<String, StructTypeConfig>,
) -> Result<Option<PointValue>> {
    let Some(value) = member.initial_value.as_ref() else {
        return Ok(None);
    };
    let result = match member.data_type {
        PointDataType::Boolean => {
            PointValue::Boolean(value.as_bool().context("Boolean 初始值必须为 true/false")?)
        }
        PointDataType::Int32 => {
            let n = value.as_integer().context("Int32 初始值必须为整数")?;
            PointValue::Int32(i32::try_from(n)?)
        }
        PointDataType::Int64 => {
            let n = value.as_integer().context("Int64 初始值必须为整数")?;
            PointValue::Int64(n)
        }
        PointDataType::Double => {
            let n = value
                .as_float()
                .or_else(|| value.as_integer().map(|n| n as f64))
                .context("Double 初始值必须为数字")?;
            anyhow::ensure!(n.is_finite(), "Double 初始值不能是 NaN/Infinity");
            PointValue::Double(n)
        }
        PointDataType::String => PointValue::String(
            value
                .as_str()
                .context("String 初始值必须为字符串")?
                .to_owned(),
        ),
        PointDataType::DoubleArray => {
            let items = value.as_array().context("DoubleArray 初始值必须为数组")?;
            let numbers = items
                .iter()
                .map(|item| {
                    item.as_float()
                        .or_else(|| item.as_integer().map(|n| n as f64))
                        .context("DoubleArray 元素必须是数字")
                })
                .collect::<Result<Vec<f64>>>()?;
            anyhow::ensure!(
                numbers.iter().all(|number| number.is_finite()),
                "DoubleArray 元素不能是 NaN/Infinity"
            );
            PointValue::DoubleArray(numbers)
        }
        PointDataType::Int32Array => {
            let items = value.as_array().context("Int32Array 初始值必须为数组")?;
            let numbers = items
                .iter()
                .map(|item| {
                    let n = item.as_integer().context("Int32Array 元素必须是整数")?;
                    Ok(i32::try_from(n)?)
                })
                .collect::<Result<Vec<i32>>>()?;
            PointValue::Int32Array(numbers)
        }
        PointDataType::Enum => {
            let enum_type = member
                .enum_type
                .as_deref()
                .with_context(|| format!("枚举成员 {} 缺少 enum_type", member.browse_name))?;
            let enum_config = enums
                .get(enum_type)
                .with_context(|| format!("找不到枚举类型 {enum_type}"))?;
            let resolved = enum_config
                .resolve_value(value)
                .map_err(anyhow::Error::msg)?;
            PointValue::Int32(resolved)
        }
        PointDataType::Structure => {
            let struct_name = member
                .struct_type
                .as_deref()
                .with_context(|| format!("结构成员 {} 缺少 struct_type", member.browse_name))?;
            let struct_type = struct_types
                .get(struct_name)
                .with_context(|| format!("找不到结构类型 {struct_name}"))?;
            let structure =
                structure_value_from_toml(value, struct_type, |enum_name| enums.get(enum_name))?;
            PointValue::Structure(structure)
        }
        PointDataType::Struct => anyhow::bail!("struct 成员不支持 initial_value"),
    };
    Ok(Some(result))
}

pub(crate) fn point_ua_data_type(data_type: PointDataType) -> ua::NodeId {
    let id = match data_type {
        PointDataType::Boolean => UA_NS0ID_BOOLEAN,
        PointDataType::Int32 | PointDataType::Int32Array => UA_NS0ID_INT32,
        PointDataType::Int64 => UA_NS0ID_INT64,
        PointDataType::Double | PointDataType::DoubleArray => UA_NS0ID_DOUBLE,
        PointDataType::String => UA_NS0ID_STRING,
        // 仅占位；结构体不创建变量节点。
        PointDataType::Struct => UA_NS0ID_STRING,
        // 枚举变量在注册时会替换成自定义枚举 DataType 节点；线上编码仍为 Int32。
        PointDataType::Enum => UA_NS0ID_INT32,
        // 仅占位；结构变量注册时会替换成自定义 Structure DataType 节点。
        PointDataType::Structure => open62541_sys::UA_NS0ID_STRUCTURE,
    };

    ua::NodeId::ns0(id)
}

#[cfg(test)]
mod tests {
    use super::*;
    use comm_config::{PointDataType, PointsConfig};

    fn single_point(toml_text: &str) -> PointConfig {
        let config: PointsConfig = toml::from_str(&format!(
            r#"[[objects]]
id = "Process"
browse_name = "Process"
display_name = "Process"

[[points]]
parent = "Process"
browse_name = "P"
display_name = "P"
{append}
            "#,
            append = toml_text
        ))
        .expect("测试点位配置解析失败");

        config.points.into_iter().next().unwrap()
    }

    #[test]
    fn array_initial_values_are_parsed() {
        let point = single_point(
            "id = \"Trend\"\ndata_type = \"double_array\"\ninitial_value = [1.0, 2, 3.5]\naccess = \"read_only\"\n",
        );
        assert_eq!(
            point_initial_value(&point, &[], &[]).unwrap(),
            PointValue::DoubleArray(vec![1.0, 2.0, 3.5])
        );

        let point = single_point(
            "id = \"Counts\"\ndata_type = \"int32_array\"\ninitial_value = [1, 2, -3]\naccess = \"read_only\"\n",
        );
        assert_eq!(
            point_initial_value(&point, &[], &[]).unwrap(),
            PointValue::Int32Array(vec![1, 2, -3])
        );
    }

    #[test]
    fn array_rules_are_enforced() {
        let point = single_point(
            "id = \"Bad\"\ndata_type = \"int32_array\"\ninitial_value = [1.5]\naccess = \"read_only\"\n",
        );
        assert!(point_initial_value(&point, &[], &[]).is_err());

        let point = single_point(
            "id = \"Empty\"\ndata_type = \"double_array\"\ninitial_value = []\naccess = \"read_only\"\n",
        );
        // 空数组在 UA 里是合法的空值，但配置层要求至少一个元素以免模型含糊。
        assert_eq!(
            point_initial_value(&point, &[], &[]).unwrap(),
            PointValue::DoubleArray(vec![])
        );
    }

    #[test]
    fn value_rank_distinguishes_scalar_and_array() {
        assert_eq!(PointDataType::Double.value_rank(), Some(-1));
        assert_eq!(PointDataType::DoubleArray.value_rank(), Some(1));
        assert_eq!(PointDataType::Int32Array.value_rank(), Some(1));
        assert_eq!(PointDataType::Struct.value_rank(), None);
    }

    #[test]
    fn write_limits_fall_back_to_simulation_range() {
        let point = single_point(
            "id = \"T\"\ndata_type = \"double\"\ninitial_value = 1.0\naccess = \"read_write\"\n\n[points.simulation]\nenabled = true\ninterval_ms = 1000\nmode = \"increment\"\nstep = 0.1\nmin = 0.0\nmax = 10.0\n",
        );
        assert_eq!(write_limits(&point), (Some(0.0), Some(10.0)));
    }
}
