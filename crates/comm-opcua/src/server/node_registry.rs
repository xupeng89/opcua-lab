//! 点位注册表同步：热重载时校验兼容性，并把配置落到 `PointStore`。
//!
//! 数值标量（含枚举底层 Int32）之间的数据类型切换可在线迁移当前值；其余不支持的数据类型变化
//! 仍然拒绝。其余点位只刷新 metadata、保留当前值，避免重载把业务状态冲掉。Methods 节点随整代
//! Server 重建，配置变更随点位重载一起生效。

use anyhow::{Context, Result};
use comm_config::{PointAccess, PointConfig, PointDataType, PointsConfig, VariableTypeConfig};
use comm_core::{PointError, PointMetadata, PointStore, PointValue};
use open62541::ua;

use super::values::{point_initial_value, write_limits};

/// 支持在线迁移当前值的数据类型范围：标量数值（Int32/Int64/Double）与枚举底层 Int32。
pub(crate) fn point_data_type_change_supported(old: PointDataType, next: PointDataType) -> bool {
    let supported = |data_type| {
        matches!(
            data_type,
            PointDataType::Int32
                | PointDataType::Int64
                | PointDataType::Double
                | PointDataType::Enum
        )
    };
    supported(old) && supported(next) && old.value_rank() == next.value_rank()
}

/// 判断点位的数据类型是否满足 VariableType 的 DataType 约束。
///
/// `data_type = None` 对应 BaseDataType（不限类型）；内置类型、枚举与结构类型按精确类型匹配。
pub(crate) fn variable_type_data_type_matches_point(
    variable_type: &VariableTypeConfig,
    point: &PointConfig,
) -> bool {
    match variable_type.data_type {
        None => true,
        Some(PointDataType::Enum) => {
            point.data_type == PointDataType::Enum && point.enum_type == variable_type.enum_type
        }
        Some(PointDataType::Structure) => {
            point.data_type == PointDataType::Structure
                && point.struct_type == variable_type.struct_type
        }
        Some(PointDataType::Struct) => false,
        Some(data_type) => point.data_type == data_type,
    }
}

/// 判断点位显式 `type_definition` 引用配置内 VariableType 时，其 DataType 约束是否接受当前 DataType。
///
/// 未显式引用配置内 VariableType（默认类型或内置 NodeId）时返回 true。
pub(crate) fn point_type_definition_data_type_matches(
    points: &PointsConfig,
    point: &PointConfig,
) -> bool {
    let Some(reference) = point.type_definition.as_deref() else {
        return true;
    };
    let configured = points
        .variable_types
        .iter()
        .find(|variable_type| variable_type.id == reference)
        .or_else(|| {
            let identifier = reference.parse::<ua::NodeId>().ok().and_then(|node_id| {
                node_id
                    .as_string()
                    .and_then(|(_, value)| value.as_str().map(str::to_owned))
            });
            identifier.and_then(|identifier| {
                points
                    .variable_types
                    .iter()
                    .find(|variable_type| variable_type.id == identifier)
            })
        });
    configured
        .is_none_or(|variable_type| variable_type_data_type_matches_point(variable_type, point))
}

/// 已有点位的数据类型变化仅支持可无损迁移的标量数值/枚举切换，且需满足显式类型定义约束；
/// 其余拒绝本次更新并保留旧配置。
pub(crate) fn ensure_compatible_points(current: &PointsConfig, next: &PointsConfig) -> Result<()> {
    for point in &next.points {
        if let Some(old) = current.points.iter().find(|old| old.id == point.id)
            && old.data_type != point.data_type
        {
            if !point_data_type_change_supported(old.data_type, point.data_type) {
                anyhow::bail!(
                    "点位 {} 数据类型变化（{:?} -> {:?}）需要重启进程",
                    point.id,
                    old.data_type,
                    point.data_type
                );
            }
            if !point_type_definition_data_type_matches(next, point) {
                anyhow::bail!(
                    "点位 {} 的数据类型变化与类型定义 {} 不兼容，需要重启进程",
                    point.id,
                    point.type_definition.as_deref().unwrap_or_default()
                );
            }
        }
    }
    Ok(())
}

/// 将当前值从旧数据类型无损转换为新数据类型；不支持的变更或无法无损表示时返回错误。
fn convert_point_value(
    old: PointDataType,
    next: PointDataType,
    value: &PointValue,
) -> Result<PointValue> {
    enum Numeric {
        I32(i32),
        I64(i64),
        F64(f64),
    }

    let source = match (old, value) {
        (PointDataType::Int32 | PointDataType::Enum, PointValue::Int32(value)) => {
            Numeric::I32(*value)
        }
        (PointDataType::Int64, PointValue::Int64(value)) => Numeric::I64(*value),
        (PointDataType::Double, PointValue::Double(value)) => Numeric::F64(*value),
        _ => anyhow::bail!("旧数据类型 {old:?} 与当前值 {value:?} 不一致"),
    };

    match next {
        PointDataType::Int32 | PointDataType::Enum => match source {
            Numeric::I32(value) => Ok(PointValue::Int32(value)),
            Numeric::I64(value) => {
                let converted = i32::try_from(value)
                    .map_err(|_| anyhow::anyhow!("Int64 当前值 {value} 超出 Int32 范围"))?;
                Ok(PointValue::Int32(converted))
            }
            Numeric::F64(value) => {
                if !value.is_finite()
                    || value.fract() != 0.0
                    || value < f64::from(i32::MIN)
                    || value > f64::from(i32::MAX)
                {
                    anyhow::bail!("Double 当前值 {value} 无法无损转换为 Int32");
                }
                Ok(PointValue::Int32(value as i32))
            }
        },
        PointDataType::Int64 => match source {
            Numeric::I32(value) => Ok(PointValue::Int64(i64::from(value))),
            Numeric::I64(value) => Ok(PointValue::Int64(value)),
            Numeric::F64(value) => {
                const I64_MIN_F64: f64 = -9_223_372_036_854_775_808.0;
                const I64_LIMIT_F64: f64 = 9_223_372_036_854_775_808.0;
                if !value.is_finite()
                    || value.fract() != 0.0
                    || !(I64_MIN_F64..I64_LIMIT_F64).contains(&value)
                {
                    anyhow::bail!("Double 当前值 {value} 无法无损转换为 Int64");
                }
                Ok(PointValue::Int64(value as i64))
            }
        },
        PointDataType::Double => match source {
            Numeric::I32(value) => Ok(PointValue::Double(f64::from(value))),
            Numeric::I64(value) => Ok(PointValue::Double(value as f64)),
            Numeric::F64(value) => Ok(PointValue::Double(value)),
        },
        _ => anyhow::bail!("不支持的目标数据类型 {next:?}"),
    }
}

/// 在应用配置前迁移可增量点位的当前值表示，返回用于失败回滚的旧值列表。
pub(crate) fn convert_point_store_data_types(
    current: &PointsConfig,
    next: &PointsConfig,
    store: &PointStore,
) -> Result<Vec<(String, PointValue)>> {
    let mut plan = Vec::new();
    for point in &next.points {
        let Some(old) = current.points.iter().find(|old| old.id == point.id) else {
            continue;
        };
        if old.data_type == point.data_type {
            continue;
        }
        if !point_data_type_change_supported(old.data_type, point.data_type) {
            anyhow::bail!(
                "点位 {} 数据类型变化（{:?} -> {:?}）需要重启进程",
                point.id,
                old.data_type,
                point.data_type
            );
        }
        let state = store
            .get(&point.id)
            .with_context(|| format!("读取点位 {} 当前值失败", point.id))?;
        let converted = convert_point_value(old.data_type, point.data_type, &state.value)
            .with_context(|| {
                format!(
                    "点位 {} 当前值 {:?} 无法从 {:?} 迁移到 {:?}，需整代重建",
                    point.id, state.value, old.data_type, point.data_type
                )
            })?;
        if converted != state.value {
            plan.push((point.id.clone(), state.value, converted));
        }
    }

    let mut backups = Vec::with_capacity(plan.len());
    for (id, old_value, new_value) in plan {
        if let Err(error) = store.replace_value(&id, new_value) {
            restore_point_store_values(store, &backups);
            return Err(error).with_context(|| format!("迁移点位 {id} 当前值类型失败"));
        }
        backups.push((id, old_value));
    }
    Ok(backups)
}

/// 回滚 `convert_point_store_data_types` 已替换的点位当前值。
pub(crate) fn restore_point_store_values(store: &PointStore, backups: &[(String, PointValue)]) {
    for (id, value) in backups.iter().rev() {
        if let Err(error) = store.replace_value(id, value.clone()) {
            comm_core::log_err!("[ConfigReload] 回滚点位 {id} 当前值类型失败: {error}");
        }
    }
}
/// 把点位配置同步到 PointStore：新点位注册初始值，已有点位保留当前值，只刷新 metadata。
pub(crate) fn apply_points_store(store: &PointStore, points: &PointsConfig) -> Result<()> {
    for point in &points.points {
        if let Err(err) = store.get(&point.id) {
            if !matches!(err, PointError::NotFound(_)) {
                return Err(err.into());
            }

            let initial_value = point_initial_value(point, &points.enums, &points.struct_types)
                .with_context(|| format!("点位 {} 初始值错误", point.id))?;
            store.register(point.id.clone(), initial_value)?;
        }

        let (min, max) = write_limits(point);
        store.register_metadata(
            point.id.clone(),
            PointMetadata {
                writable: matches!(point.access, PointAccess::ReadWrite),
                min,
                max,
            },
        )?;
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config(method: &str, point_type: &str) -> PointsConfig {
        let text = format!(
            r#"
[[objects]]
id = "Process"
browse_name = "Process"
display_name = "Process"

[[points]]
id = "Counter"
parent = "Process"
browse_name = "Counter"
display_name = "Counter"
data_type = "{point_type}"
initial_value = 0
access = "read_write"

[[methods]]
id = "{method}"
display_name = "{method}"
parent = "Process"
role = "operator"
target = "Counter"
value = 0
"#
        );
        toml::from_str(&text).expect("测试配置应可解析")
    }

    #[test]
    fn method_changes_are_allowed_without_restart() {
        let current = config("Reset", "int64");
        let next = config("ResetAll", "int64");
        ensure_compatible_points(&current, &next).expect("Methods 变更应允许热重载");
    }

    #[test]
    fn scalar_point_type_changes_are_allowed() {
        let current = config("Reset", "int64");
        let next = config("Reset", "double");
        ensure_compatible_points(&current, &next).expect("数值标量切换应允许热重载");
    }

    #[test]
    fn unsupported_point_type_changes_are_still_rejected() {
        let current = config("Reset", "int64");
        let next = config("Reset", "string");
        let err = ensure_compatible_points(&current, &next).expect_err("非标量数值切换必须拒绝");
        assert!(err.to_string().contains("数据类型变化"));
    }

    #[test]
    fn converts_numeric_scalars_and_rejects_lossy_values() {
        let value = |old, next, value| convert_point_value(old, next, &value);
        assert_eq!(
            value(
                PointDataType::Double,
                PointDataType::Int32,
                PointValue::Double(12.0)
            )
            .unwrap(),
            PointValue::Int32(12)
        );
        assert_eq!(
            value(
                PointDataType::Int64,
                PointDataType::Int32,
                PointValue::Int64(42)
            )
            .unwrap(),
            PointValue::Int32(42)
        );
        assert_eq!(
            value(
                PointDataType::Int32,
                PointDataType::Int64,
                PointValue::Int32(-7)
            )
            .unwrap(),
            PointValue::Int64(-7)
        );
        assert_eq!(
            value(
                PointDataType::Int64,
                PointDataType::Double,
                PointValue::Int64(42)
            )
            .unwrap(),
            PointValue::Double(42.0)
        );
        assert_eq!(
            value(
                PointDataType::Double,
                PointDataType::Int64,
                PointValue::Double(-12.0)
            )
            .unwrap(),
            PointValue::Int64(-12)
        );
        assert_eq!(
            value(
                PointDataType::Int32,
                PointDataType::Enum,
                PointValue::Int32(1)
            )
            .unwrap(),
            PointValue::Int32(1)
        );
        assert_eq!(
            value(
                PointDataType::Enum,
                PointDataType::Double,
                PointValue::Int32(1)
            )
            .unwrap(),
            PointValue::Double(1.0)
        );
        assert!(
            value(
                PointDataType::Double,
                PointDataType::Int32,
                PointValue::Double(12.5)
            )
            .is_err()
        );
        assert!(
            value(
                PointDataType::Int64,
                PointDataType::Int32,
                PointValue::Int64(i64::from(i32::MAX) + 1)
            )
            .is_err()
        );
        assert!(
            value(
                PointDataType::Double,
                PointDataType::Int64,
                PointValue::Double(1.0e20)
            )
            .is_err()
        );
        assert!(!point_data_type_change_supported(
            PointDataType::Boolean,
            PointDataType::String
        ));
        assert!(!point_data_type_change_supported(
            PointDataType::Double,
            PointDataType::DoubleArray
        ));
    }

    #[test]
    fn migrates_store_value_and_restores_on_rollback() {
        let current = config("Reset", "int64");
        let next = config("Reset", "int32");
        let store = PointStore::new(16);
        store.register("Counter", PointValue::Int64(42)).unwrap();

        let backups = convert_point_store_data_types(&current, &next, &store).unwrap();
        assert_eq!(store.get("Counter").unwrap().value, PointValue::Int32(42));
        assert_eq!(backups, vec![("Counter".to_owned(), PointValue::Int64(42))]);

        restore_point_store_values(&store, &backups);
        assert_eq!(store.get("Counter").unwrap().value, PointValue::Int64(42));
    }
}
