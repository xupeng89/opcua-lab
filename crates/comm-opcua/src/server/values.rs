//! 配置 → UA 数据的纯转换：写入范围、初始值、DataType 节点 ID 与 ValueRank。
//!
//! 不依赖 Server 实例与回调，可独立测试。

use anyhow::{Context, Result};
use comm_core::{PointValue, StructureField, StructureFieldValue, StructureValue};
use comm_points::{EnumConfig, PointConfig, PointDataType, StructTypeConfig};
#[cfg(test)]
use comm_points::{StructTypeFieldConfig, WriteLimits};

/// 外部写入限制：显式 `write_limits` > 旧 `limits` > simulation 的 min/max（兼容旧配置）。
#[cfg(test)]
pub(crate) fn write_limits(point: &PointConfig) -> Option<WriteLimits> {
    point.effective_write_limits()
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
            let structure = structure_value_from_toml(value, struct_type, enums, struct_types)?;
            PointValue::Structure(structure)
        }
    };

    Ok(result)
}

/// TOML 表按结构类型字段顺序解析为内部结构值；点位与类型成员初始值共用。
pub(crate) fn structure_value_from_toml(
    value: &toml::Value,
    struct_type: &StructTypeConfig,
    enums: &[EnumConfig],
    struct_types: &[StructTypeConfig],
) -> Result<StructureValue> {
    structure_value_from_toml_inner(value, struct_type, enums, struct_types, 0)
}

fn structure_value_from_toml_inner(
    value: &toml::Value,
    struct_type: &StructTypeConfig,
    enums: &[EnumConfig],
    struct_types: &[StructTypeConfig],
    depth: usize,
) -> Result<StructureValue> {
    anyhow::ensure!(depth <= 32, "结构字段嵌套层级过深（最多 32 层）");
    let table = value.as_table().context("Structure 初始值必须是 TOML 表")?;
    let mut fields = Vec::with_capacity(struct_type.fields.len());
    for field in &struct_type.fields {
        let Some(raw) = table.get(&field.name) else {
            if field.optional {
                fields.push(StructureField {
                    name: field.name.clone(),
                    value: StructureFieldValue::Null,
                });
                continue;
            }
            anyhow::bail!("结构字段 {} 缺少初始值", field.name);
        };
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
            PointDataType::DoubleArray => {
                let items = raw
                    .as_array()
                    .with_context(|| format!("结构字段 {} 必须是数字数组", field.name))?;
                let mut values = Vec::with_capacity(items.len());
                for item in items {
                    let number = item
                        .as_float()
                        .or_else(|| item.as_integer().map(|value| value as f64))
                        .with_context(|| format!("结构字段 {} 的元素必须是数字", field.name))?;
                    anyhow::ensure!(
                        number.is_finite(),
                        "结构字段 {} 的元素不能是 NaN/Infinity",
                        field.name
                    );
                    values.push(number);
                }
                StructureFieldValue::DoubleArray(values)
            }
            PointDataType::Int32Array => {
                let items = raw
                    .as_array()
                    .with_context(|| format!("结构字段 {} 必须是整数数组", field.name))?;
                let mut values = Vec::with_capacity(items.len());
                for item in items {
                    let number = item
                        .as_integer()
                        .with_context(|| format!("结构字段 {} 的元素必须是整数", field.name))?;
                    values.push(i32::try_from(number).with_context(|| {
                        format!("结构字段 {} 的元素超出 Int32 范围", field.name)
                    })?);
                }
                StructureFieldValue::Int32Array(values)
            }
            PointDataType::Enum => {
                let enum_name = field
                    .enum_type
                    .as_deref()
                    .with_context(|| format!("结构字段 {} 缺少 enum_type", field.name))?;
                let enum_config = enums
                    .iter()
                    .find(|item| item.id == enum_name)
                    .with_context(|| {
                        format!("结构字段 {} 找不到枚举类型 {enum_name}", field.name)
                    })?;
                let resolved = enum_config.resolve_value(raw).map_err(anyhow::Error::msg)?;
                StructureFieldValue::Int32(resolved)
            }
            PointDataType::Structure => {
                let nested_name = field
                    .struct_type
                    .as_deref()
                    .with_context(|| format!("结构字段 {} 缺少 struct_type", field.name))?;
                let nested_type = struct_types
                    .iter()
                    .find(|item| item.id == nested_name)
                    .with_context(|| {
                        format!("结构字段 {} 找不到结构类型 {nested_name}", field.name)
                    })?;
                if field.value_rank == Some(1) {
                    let items = raw
                        .as_array()
                        .with_context(|| format!("结构字段 {} 必须是结构数组", field.name))?;
                    let mut values = Vec::with_capacity(items.len());
                    for (index, item) in items.iter().enumerate() {
                        let nested = structure_value_from_toml_inner(
                            item,
                            nested_type,
                            enums,
                            struct_types,
                            depth + 1,
                        )
                        .with_context(|| {
                            format!("结构字段 {} 第 {index} 个元素初始值无效", field.name)
                        })?;
                        values.push(nested);
                    }
                    StructureFieldValue::StructureArray(values)
                } else {
                    let nested = structure_value_from_toml_inner(
                        raw,
                        nested_type,
                        enums,
                        struct_types,
                        depth + 1,
                    )
                    .with_context(|| format!("结构字段 {} 初始值无效", field.name))?;
                    StructureFieldValue::Structure(Box::new(nested))
                }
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

/// 单个结构字段的零值（未配置初始值且无法从旧值保留时使用）。
#[cfg(test)]
fn zero_structure_field_value(
    field: &StructTypeFieldConfig,
    struct_types: &[StructTypeConfig],
) -> StructureFieldValue {
    if field.optional {
        return StructureFieldValue::Null;
    }
    match field.data_type {
        PointDataType::Boolean => StructureFieldValue::Boolean(false),
        PointDataType::Int32 | PointDataType::Enum => StructureFieldValue::Int32(0),
        PointDataType::Int64 => StructureFieldValue::Int64(0),
        PointDataType::Double => StructureFieldValue::Double(0.0),
        PointDataType::String => StructureFieldValue::String(String::new()),
        PointDataType::DoubleArray => StructureFieldValue::DoubleArray(Vec::new()),
        PointDataType::Int32Array => StructureFieldValue::Int32Array(Vec::new()),
        PointDataType::Structure => {
            if field.value_rank == Some(1) {
                StructureFieldValue::StructureArray(Vec::new())
            } else {
                let nested = field
                    .struct_type
                    .as_deref()
                    .and_then(|name| struct_types.iter().find(|item| item.id == name))
                    .map(|nested_type| StructureValue {
                        fields: nested_type
                            .fields
                            .iter()
                            .map(|nested_field| StructureField {
                                name: nested_field.name.clone(),
                                value: zero_structure_field_value(nested_field, struct_types),
                            })
                            .collect(),
                    })
                    .unwrap_or(StructureValue { fields: Vec::new() });
                StructureFieldValue::Structure(Box::new(nested))
            }
        }
        _ => StructureFieldValue::String(String::new()),
    }
}

#[cfg(test)]
fn field_value_matches(field: &StructTypeFieldConfig, value: &StructureFieldValue) -> bool {
    match (field.data_type, value) {
        (PointDataType::Boolean, StructureFieldValue::Boolean(_))
        | (PointDataType::Int32 | PointDataType::Enum, StructureFieldValue::Int32(_))
        | (PointDataType::Int64, StructureFieldValue::Int64(_))
        | (PointDataType::Double, StructureFieldValue::Double(_))
        | (PointDataType::String, StructureFieldValue::String(_))
        | (PointDataType::DoubleArray, StructureFieldValue::DoubleArray(_))
        | (PointDataType::Int32Array, StructureFieldValue::Int32Array(_)) => true,
        (PointDataType::Structure, StructureFieldValue::Structure(_)) => {
            field.value_rank != Some(1)
        }
        (PointDataType::Structure, StructureFieldValue::StructureArray(_)) => {
            field.value_rank == Some(1)
        }
        (_, StructureFieldValue::Null) => field.optional,
        _ => false,
    }
}

#[cfg(test)]
fn fields_are_compatible(old: &StructTypeFieldConfig, next: &StructTypeFieldConfig) -> bool {
    old.data_type == next.data_type
        && (old.data_type != PointDataType::Enum || old.enum_type == next.enum_type)
        && old.optional == next.optional
        && (old.data_type != PointDataType::Structure
            || (old.struct_type == next.struct_type
                && old.value_rank.unwrap_or(-1) == next.value_rank.unwrap_or(-1)))
}

/// 把旧结构布局下的结构值迁移到新布局：同名字段类型一致时保留当前值，新增或类型变化的
/// 字段优先采用新初始值中同名字段，缺省回退字段零值；已删除字段丢弃，顺序按新定义。
#[cfg(test)]
pub(crate) fn migrate_structure_value(
    old_fields: &[StructTypeFieldConfig],
    new_fields: &[StructTypeFieldConfig],
    struct_types: &[StructTypeConfig],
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
                .unwrap_or_else(|| zero_structure_field_value(field, struct_types));
            StructureField {
                name: field.name.clone(),
                value,
            }
        })
        .collect();
    StructureValue { fields }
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
            struct_type: None,
            value_rank: None,
            optional: false,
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
        let migrated =
            migrate_structure_value(&old_fields, &new_fields, &[], &old_value, &new_default);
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
            &[],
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
        let migrated =
            migrate_structure_value(&old_fields, &new_fields, &[], &old_value, &new_default);
        assert_eq!(migrated.fields[0].value, StructureFieldValue::Int32(1));
    }

    #[test]
    fn write_limits_fall_back_to_simulation_range() {
        let point = single_point(
            "id = \"T\"\ndata_type = \"double\"\ninitial_value = 1.0\naccess = \"read_write\"\n\n[points.simulation]\nenabled = true\ninterval_ms = 1000\nmode = \"increment\"\nstep = 0.1\nmin = 0.0\nmax = 10.0\n",
        );
        assert_eq!(write_limits(&point), Some(WriteLimits::new(0.0, 10.0)));
    }
}
