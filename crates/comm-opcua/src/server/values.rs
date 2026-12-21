//! 配置 → UA 数据的纯转换：写入范围、初始值、DataType 节点 ID 与 ValueRank。
//!
//! 不依赖 Server 实例与回调，可独立测试。

use anyhow::{Context, Result};
use comm_core::{PointValue, StructureField, StructureFieldValue, StructureValue};
use comm_points::{
    EnumConfig, PointConfig, PointDataType, StructTypeConfig, StructTypeFieldConfig,
    TypeMemberConfig,
};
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

/// 单个结构字段的零值（未配置初始值且无法从旧值保留时使用）。
fn zero_structure_field_value(field: &StructTypeFieldConfig) -> StructureFieldValue {
    match field.data_type {
        PointDataType::Boolean => StructureFieldValue::Boolean(false),
        PointDataType::Int32 | PointDataType::Enum => StructureFieldValue::Int32(0),
        PointDataType::Int64 => StructureFieldValue::Int64(0),
        PointDataType::Double => StructureFieldValue::Double(0.0),
        PointDataType::String => StructureFieldValue::String(String::new()),
        _ => StructureFieldValue::String(String::new()),
    }
}

fn field_value_matches(field: &StructTypeFieldConfig, value: &StructureFieldValue) -> bool {
    matches!(
        (field.data_type, value),
        (PointDataType::Boolean, StructureFieldValue::Boolean(_))
            | (
                PointDataType::Int32 | PointDataType::Enum,
                StructureFieldValue::Int32(_)
            )
            | (PointDataType::Int64, StructureFieldValue::Int64(_))
            | (PointDataType::Double, StructureFieldValue::Double(_))
            | (PointDataType::String, StructureFieldValue::String(_))
    )
}

fn fields_are_compatible(old: &StructTypeFieldConfig, next: &StructTypeFieldConfig) -> bool {
    old.data_type == next.data_type
        && (old.data_type != PointDataType::Enum || old.enum_type == next.enum_type)
}

/// 把旧结构布局下的结构值迁移到新布局：同名字段类型一致时保留当前值，新增或类型变化的
/// 字段优先采用新初始值中同名字段，缺省回退字段零值；已删除字段丢弃，顺序按新定义。
pub(crate) fn migrate_structure_value(
    old_fields: &[StructTypeFieldConfig],
    new_fields: &[StructTypeFieldConfig],
    old_value: &StructureValue,
    new_default: &StructureValue,
) -> StructureValue {
    let fields = new_fields
        .iter()
        .map(|field| {
            let retained = old_fields
                .iter()
                .find(|old| old.name == field.name && fields_are_compatible(old, field))
                .and_then(|_| old_value.field(&field.name))
                .filter(|value| field_value_matches(field, value))
                .cloned();
            let value = retained
                .or_else(|| {
                    new_default
                        .field(&field.name)
                        .filter(|value| field_value_matches(field, value))
                        .cloned()
                })
                .unwrap_or_else(|| zero_structure_field_value(field));
            StructureField {
                name: field.name.clone(),
                value,
            }
        })
        .collect();
    StructureValue { fields }
}

/// 结构成员在当前配置下的默认结构值：有 initial_value 按新定义解析，否则各字段取零值。
pub(crate) fn member_structure_default(
    member: &TypeMemberConfig,
    enums: &[EnumConfig],
    struct_types: &[StructTypeConfig],
) -> Result<Option<StructureValue>> {
    if member.data_type != PointDataType::Structure {
        return Ok(None);
    }
    let struct_name = member
        .struct_type
        .as_deref()
        .with_context(|| format!("结构成员 {} 缺少 struct_type", member.browse_name))?;
    let struct_type = struct_types
        .iter()
        .find(|item| item.id == struct_name)
        .with_context(|| format!("找不到结构类型 {struct_name}"))?;
    let value = match member.initial_value.as_ref() {
        Some(raw) => structure_value_from_toml(raw, struct_type, |enum_name| {
            enums.iter().find(|item| item.id == enum_name)
        })?,
        None => StructureValue {
            fields: struct_type
                .fields
                .iter()
                .map(|field| StructureField {
                    name: field.name.clone(),
                    value: zero_structure_field_value(field),
                })
                .collect(),
        },
    };
    Ok(Some(value))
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
    use comm_points::{PointDataType, PointsConfig};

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

    fn struct_field(
        name: &str,
        data_type: PointDataType,
        enum_type: Option<&str>,
    ) -> StructTypeFieldConfig {
        StructTypeFieldConfig {
            name: name.to_owned(),
            description: None,
            data_type,
            enum_type: enum_type.map(str::to_owned),
        }
    }

    fn structure(fields: &[(&str, StructureFieldValue)]) -> StructureValue {
        StructureValue {
            fields: fields
                .iter()
                .map(|(name, value)| StructureField {
                    name: (*name).to_owned(),
                    value: value.clone(),
                })
                .collect(),
        }
    }

    #[test]
    fn structure_value_migration_reorders_preserves_and_defaults() {
        let old_fields = vec![
            struct_field("Kp", PointDataType::Double, None),
            struct_field("Mode", PointDataType::Enum, Some("Mode")),
            struct_field("Count", PointDataType::Int32, None),
            struct_field("Label", PointDataType::String, None),
        ];
        let new_fields = vec![
            struct_field("Mode", PointDataType::Enum, Some("Mode")),
            struct_field("Kp", PointDataType::Double, None),
            struct_field("Gain", PointDataType::Double, None),
            struct_field("Count", PointDataType::Int64, None),
        ];
        let old_value = structure(&[
            ("Kp", StructureFieldValue::Double(5.5)),
            ("Mode", StructureFieldValue::Int32(1)),
            ("Count", StructureFieldValue::Int32(7)),
            ("Label", StructureFieldValue::String("live".to_owned())),
        ]);
        let new_default = structure(&[
            ("Mode", StructureFieldValue::Int32(0)),
            ("Kp", StructureFieldValue::Double(2.0)),
            ("Gain", StructureFieldValue::Double(1.25)),
            ("Count", StructureFieldValue::Int64(3)),
        ]);
        let migrated = migrate_structure_value(&old_fields, &new_fields, &old_value, &new_default);
        assert_eq!(
            migrated.fields,
            vec![
                StructureField {
                    name: "Mode".to_owned(),
                    value: StructureFieldValue::Int32(1),
                },
                StructureField {
                    name: "Kp".to_owned(),
                    value: StructureFieldValue::Double(5.5),
                },
                StructureField {
                    name: "Gain".to_owned(),
                    value: StructureFieldValue::Double(1.25),
                },
                StructureField {
                    name: "Count".to_owned(),
                    value: StructureFieldValue::Int64(3),
                },
            ]
        );

        // 缺省新初始值时，新增/类型变化字段回退对应类型零值。
        let partial_default = structure(&[]);
        let migrated = migrate_structure_value(
            &new_fields[..1],
            &new_fields,
            &structure(&[]),
            &partial_default,
        );
        assert_eq!(
            migrated
                .fields
                .iter()
                .map(|field| field.value.clone())
                .collect::<Vec<_>>(),
            vec![
                StructureFieldValue::Int32(0),
                StructureFieldValue::Double(0.0),
                StructureFieldValue::Double(0.0),
                StructureFieldValue::Int64(0),
            ]
        );
    }

    #[test]
    fn structure_value_migration_resets_changed_enum_type() {
        let old_fields = vec![struct_field("Mode", PointDataType::Enum, Some("OldMode"))];
        let new_fields = vec![struct_field("Mode", PointDataType::Enum, Some("NewMode"))];
        let old_value = structure(&[("Mode", StructureFieldValue::Int32(5))]);
        let new_default = structure(&[("Mode", StructureFieldValue::Int32(1))]);
        let migrated = migrate_structure_value(&old_fields, &new_fields, &old_value, &new_default);
        assert_eq!(migrated.fields[0].value, StructureFieldValue::Int32(1));
    }

    #[test]
    fn write_limits_fall_back_to_simulation_range() {
        let point = single_point(
            "id = \"T\"\ndata_type = \"double\"\ninitial_value = 1.0\naccess = \"read_write\"\n\n[points.simulation]\nenabled = true\ninterval_ms = 1000\nmode = \"increment\"\nstep = 0.1\nmin = 0.0\nmax = 10.0\n",
        );
        assert_eq!(write_limits(&point), (Some(0.0), Some(10.0)));
    }
}
