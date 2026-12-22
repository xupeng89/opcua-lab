//! 点位注册表同步：热重载时校验兼容性，并把配置落到 `PointStore`。
//!
//! 标量（Boolean/Int32/Int64/Double/Enum/String，字符串按规范文本往返）、数值数组
//! （DoubleArray/Int32Array）与自定义结构点位之间的数据类型切换可在线迁移当前值：标量 ↔ 数组
//! 仅在数组为单元素时双向无损往返（标量展开为单元素数组、单元素数组解包为标量）；结构点位与
//! 非结构类型互转时当前值重置为新配置 `initial_value`，同结构类型布局变化仍按字段名迁移；
//! 其余类型切换优先无损迁移当前值，无法无损表示时也重置为新配置 `initial_value` 并继续增量
//! 更新。其余点位只刷新 metadata、保留当前值，避免重载把业务状态冲掉。Methods 与 Views 节点
//! 支持新增、修改、删除的增量热更新，配置变更随点位重载一起生效。

use anyhow::{Context, Result};
use comm_core::{PointError, PointMetadata, PointStore, PointValue};
use comm_points::{PointConfig, PointDataType, PointsConfig};

use super::values::{migrate_structure_value, point_initial_value, write_limits};

/// 支持在线迁移当前值的数据类型范围：标量（Boolean/Int32/Int64/Double/Enum/String）、
/// 一维数值数组（DoubleArray/Int32Array）与自定义结构点位（Structure）；支持同族切换、
/// 标量 ↔ 单元素数组跨 ValueRank 切换及结构与任意非结构类型互转（重置为新初始值）。
pub(crate) fn point_data_type_change_supported(old: PointDataType, next: PointDataType) -> bool {
    let supported = |data_type| {
        matches!(
            data_type,
            PointDataType::Boolean
                | PointDataType::Int32
                | PointDataType::Int64
                | PointDataType::Double
                | PointDataType::Enum
                | PointDataType::String
                | PointDataType::DoubleArray
                | PointDataType::Int32Array
                | PointDataType::Structure
        )
    };
    supported(old) && supported(next)
}

/// 判断点位显式 `type_definition` 引用配置内 VariableType 时，其 DataType 约束是否接受当前 DataType。
///
/// 未显式引用配置内 VariableType（默认类型或内置 NodeId）时返回 true。
pub(crate) fn point_type_definition_data_type_matches(
    points: &PointsConfig,
    point: &PointConfig,
) -> bool {
    points.point_type_definition_accepts(point)
}

/// open62541 不允许直接修改仍有子类型或实例的 VariableType 的 DataType，在线更新走同 NodeId 重建。
/// 所有继续引用它的子类型（含配置内派生链）与点位实例的数据类型都与新 DataType 兼容时才可安全
/// 重建；存在不兼容实例或子类型时返回 false，由调用方拒绝本次变更。
pub(crate) fn variable_type_data_type_change_is_safe(next: &PointsConfig, type_id: &str) -> bool {
    next.variable_type_dependents_compatible(type_id)
}

/// 已有点位的数据类型变化仅支持可无损迁移的标量数值/枚举切换，且需满足显式类型定义约束；
/// 已配置 VariableType 的数据类型变化还需兼容其全部子类型与点位实例；其余拒绝本次更新并保留旧配置。
pub(crate) fn ensure_compatible_points(current: &PointsConfig, next: &PointsConfig) -> Result<()> {
    for point in &next.points {
        if let Some(old) = current.points.iter().find(|old| old.id == point.id)
            && old.data_type != point.data_type
        {
            if !point_data_type_change_supported(old.data_type, point.data_type) {
                anyhow::bail!(
                    "点位 {} 数据类型变化（{:?} -> {:?}）不受支持，变更被拒绝并继续使用旧配置",
                    point.id,
                    old.data_type,
                    point.data_type
                );
            }
            if !point_type_definition_data_type_matches(next, point) {
                anyhow::bail!(
                    "点位 {} 的数据类型变化与类型定义 {} 不兼容，变更被拒绝并继续使用旧配置",
                    point.id,
                    point.type_definition.as_deref().unwrap_or_default()
                );
            }
        }
    }
    for variable_type in &next.variable_types {
        let Some(old) = current
            .variable_types
            .iter()
            .find(|old| old.id == variable_type.id)
        else {
            continue;
        };
        if (old.data_type != variable_type.data_type
            || old.enum_type != variable_type.enum_type
            || old.struct_type != variable_type.struct_type)
            && !variable_type_data_type_change_is_safe(next, &variable_type.id)
        {
            anyhow::bail!(
                "VariableType {} 数据类型变化与点位实例或子类型不兼容，变更被拒绝并继续使用旧配置",
                variable_type.id
            );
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
    match (old.value_rank(), next.value_rank()) {
        (Some(-1), Some(-1)) => convert_scalar_value(old, next, value),
        (Some(1), Some(1)) => convert_array_value(old, next, value),
        (Some(-1), Some(1)) => convert_scalar_to_array(old, next, value),
        (Some(1), Some(-1)) => convert_array_to_scalar(old, next, value),
        _ => anyhow::bail!("数据类型 {old:?} -> {next:?} 不支持在线迁移"),
    }
}

/// 标量 → 单元素数组：先按标量无损规则转换到数组元素类型，再包装成长度为 1 的数组。
fn convert_scalar_to_array(
    old: PointDataType,
    next: PointDataType,
    value: &PointValue,
) -> Result<PointValue> {
    let element_type = match next {
        PointDataType::DoubleArray => PointDataType::Double,
        PointDataType::Int32Array => PointDataType::Int32,
        _ => anyhow::bail!("不支持的数组目标数据类型 {next:?}"),
    };
    match (next, convert_scalar_value(old, element_type, value)?) {
        (PointDataType::DoubleArray, PointValue::Double(element)) => {
            Ok(PointValue::DoubleArray(vec![element]))
        }
        (PointDataType::Int32Array, PointValue::Int32(element)) => {
            Ok(PointValue::Int32Array(vec![element]))
        }
        _ => anyhow::bail!("标量 {value:?} 无法转换为 {next:?} 的单元素数组"),
    }
}

/// 单元素数组 → 标量：仅长度为 1 时无损解包为元素标量，再按标量规则转换到目标类型。
fn convert_array_to_scalar(
    old: PointDataType,
    next: PointDataType,
    value: &PointValue,
) -> Result<PointValue> {
    let (element_type, element) = match (old, value) {
        (PointDataType::DoubleArray, PointValue::DoubleArray(values)) => {
            anyhow::ensure!(
                values.len() == 1,
                "DoubleArray 当前包含 {} 个元素，仅单元素数组可无损转换为标量",
                values.len()
            );
            (PointDataType::Double, PointValue::Double(values[0]))
        }
        (PointDataType::Int32Array, PointValue::Int32Array(values)) => {
            anyhow::ensure!(
                values.len() == 1,
                "Int32Array 当前包含 {} 个元素，仅单元素数组可无损转换为标量",
                values.len()
            );
            (PointDataType::Int32, PointValue::Int32(values[0]))
        }
        _ => anyhow::bail!("旧数据类型 {old:?} 与当前值 {value:?} 不一致"),
    };
    convert_scalar_value(element_type, next, &element)
}

/// 标量族之间的无损转换（Boolean/Int32/Int64/Double/Enum/String）。
fn convert_scalar_value(
    old: PointDataType,
    next: PointDataType,
    value: &PointValue,
) -> Result<PointValue> {
    if old == PointDataType::String || next == PointDataType::String {
        return convert_string_value(old, next, value);
    }

    enum Numeric {
        Bool(bool),
        I32(i32),
        I64(i64),
        F64(f64),
    }

    let source = match (old, value) {
        (PointDataType::Boolean, PointValue::Boolean(value)) => Numeric::Bool(*value),
        (PointDataType::Int32 | PointDataType::Enum, PointValue::Int32(value)) => {
            Numeric::I32(*value)
        }
        (PointDataType::Int64, PointValue::Int64(value)) => Numeric::I64(*value),
        (PointDataType::Double, PointValue::Double(value)) => Numeric::F64(*value),
        _ => anyhow::bail!("旧数据类型 {old:?} 与当前值 {value:?} 不一致"),
    };

    match next {
        PointDataType::Boolean => match source {
            Numeric::Bool(value) => Ok(PointValue::Boolean(value)),
            Numeric::I32(value) if value == 0 || value == 1 => Ok(PointValue::Boolean(value == 1)),
            Numeric::I64(value) if value == 0 || value == 1 => Ok(PointValue::Boolean(value == 1)),
            Numeric::F64(value) if value == 0.0 || value == 1.0 => {
                Ok(PointValue::Boolean(value == 1.0))
            }
            Numeric::I32(value) => anyhow::bail!("Int32 当前值 {value} 无法无损转换为 Boolean"),
            Numeric::I64(value) => anyhow::bail!("Int64 当前值 {value} 无法无损转换为 Boolean"),
            Numeric::F64(value) => anyhow::bail!("Double 当前值 {value} 无法无损转换为 Boolean"),
        },
        PointDataType::Int32 | PointDataType::Enum => match source {
            Numeric::Bool(value) => Ok(PointValue::Int32(if value { 1 } else { 0 })),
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
            Numeric::Bool(value) => Ok(PointValue::Int64(if value { 1 } else { 0 })),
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
            Numeric::Bool(value) => Ok(PointValue::Double(if value { 1.0 } else { 0.0 })),
            Numeric::I32(value) => Ok(PointValue::Double(f64::from(value))),
            Numeric::I64(value) => {
                let converted = value as f64;
                // 超过 2^53 的整数未必能被 f64 精确表示，回转校验拒绝精度丢失；
                // f64→i64 的 `as` 在 2^63 处饱和，需额外排除上边界误判。
                if converted as i64 != value || converted >= 9_223_372_036_854_775_808.0 {
                    anyhow::bail!("Int64 当前值 {value} 无法无损转换为 Double");
                }
                Ok(PointValue::Double(converted))
            }
            Numeric::F64(value) => Ok(PointValue::Double(value)),
        },
        _ => anyhow::bail!("不支持的目标数据类型 {next:?}"),
    }
}

/// 在 String 与其他标量类型之间按规范文本无损转换：
/// Boolean 使用 `"true"`/`"false"`；整数/枚举与 Double 使用对应类型 `to_string()` 的规范十进制文本，
/// 反向解析后必须能还原为同一规范文本，带前导零、正号或多余小数位的输入会被拒绝。
fn convert_string_value(
    old: PointDataType,
    next: PointDataType,
    value: &PointValue,
) -> Result<PointValue> {
    if old == PointDataType::String {
        let PointValue::String(text) = value else {
            anyhow::bail!("旧数据类型 String 与当前值 {value:?} 不一致");
        };
        return match next {
            PointDataType::Boolean => match text.as_str() {
                "true" => Ok(PointValue::Boolean(true)),
                "false" => Ok(PointValue::Boolean(false)),
                _ => anyhow::bail!("String 当前值 {text:?} 无法无损转换为 Boolean"),
            },
            PointDataType::Int32 | PointDataType::Enum => {
                let parsed = text
                    .parse::<i32>()
                    .map_err(|_| anyhow::anyhow!("String 当前值 {text:?} 无法解析为 Int32"))?;
                if parsed.to_string() != *text {
                    anyhow::bail!("String 当前值 {text:?} 不是规范的 Int32 文本");
                }
                Ok(PointValue::Int32(parsed))
            }
            PointDataType::Int64 => {
                let parsed = text
                    .parse::<i64>()
                    .map_err(|_| anyhow::anyhow!("String 当前值 {text:?} 无法解析为 Int64"))?;
                if parsed.to_string() != *text {
                    anyhow::bail!("String 当前值 {text:?} 不是规范的 Int64 文本");
                }
                Ok(PointValue::Int64(parsed))
            }
            PointDataType::Double => {
                let parsed = text
                    .parse::<f64>()
                    .map_err(|_| anyhow::anyhow!("String 当前值 {text:?} 无法解析为 Double"))?;
                if !parsed.is_finite() || parsed.to_string() != *text {
                    anyhow::bail!("String 当前值 {text:?} 不是有限且规范的 Double 文本");
                }
                Ok(PointValue::Double(parsed))
            }
            _ => anyhow::bail!("不支持从 String 转换到 {next:?}"),
        };
    }

    debug_assert_eq!(next, PointDataType::String);
    let text = match old {
        PointDataType::Boolean => match value {
            PointValue::Boolean(value) => value.to_string(),
            _ => anyhow::bail!("旧数据类型 Boolean 与当前值 {value:?} 不一致"),
        },
        PointDataType::Int32 | PointDataType::Enum => match value {
            PointValue::Int32(value) => value.to_string(),
            _ => anyhow::bail!("旧数据类型 {old:?} 与当前值 {value:?} 不一致"),
        },
        PointDataType::Int64 => match value {
            PointValue::Int64(value) => value.to_string(),
            _ => anyhow::bail!("旧数据类型 Int64 与当前值 {value:?} 不一致"),
        },
        PointDataType::Double => match value {
            PointValue::Double(value) if value.is_finite() => value.to_string(),
            PointValue::Double(value) => {
                anyhow::bail!("Double 当前值 {value} 非有限值，无法无损转换为 String")
            }
            _ => anyhow::bail!("旧数据类型 Double 与当前值 {value:?} 不一致"),
        },
        _ => anyhow::bail!("不支持从 {old:?} 转换到 String"),
    };
    Ok(PointValue::String(text))
}

/// 在 DoubleArray 与 Int32Array 之间逐元素无损转换；Int32→Double 精确可表示，
/// Double→Int32 要求每个元素有限、无小数部分且落在 Int32 范围内。
fn convert_array_value(
    old: PointDataType,
    next: PointDataType,
    value: &PointValue,
) -> Result<PointValue> {
    enum ArrayNumeric {
        I32(Vec<i32>),
        F64(Vec<f64>),
    }

    let source = match (old, value) {
        (PointDataType::DoubleArray, PointValue::DoubleArray(values)) => {
            ArrayNumeric::F64(values.clone())
        }
        (PointDataType::Int32Array, PointValue::Int32Array(values)) => {
            ArrayNumeric::I32(values.clone())
        }
        _ => anyhow::bail!("旧数据类型 {old:?} 与当前值 {value:?} 不一致"),
    };

    match next {
        PointDataType::Int32Array => match source {
            ArrayNumeric::I32(values) => Ok(PointValue::Int32Array(values)),
            ArrayNumeric::F64(values) => {
                let mut converted = Vec::with_capacity(values.len());
                for (index, value) in values.into_iter().enumerate() {
                    if !value.is_finite()
                        || value.fract() != 0.0
                        || value < f64::from(i32::MIN)
                        || value > f64::from(i32::MAX)
                    {
                        anyhow::bail!("DoubleArray 第 {index} 个元素 {value} 无法无损转换为 Int32");
                    }
                    converted.push(value as i32);
                }
                Ok(PointValue::Int32Array(converted))
            }
        },
        PointDataType::DoubleArray => match source {
            ArrayNumeric::I32(values) => Ok(PointValue::DoubleArray(
                values.into_iter().map(f64::from).collect(),
            )),
            ArrayNumeric::F64(values) => Ok(PointValue::DoubleArray(values)),
        },
        _ => anyhow::bail!("不支持的数组目标数据类型 {next:?}"),
    }
}

/// 把结构点位的当前值从旧结构布局迁移到新结构布局，新字段优先取新配置的初始值；
/// 结构类型引用未变化且字段定义也未变化时返回 `None`。
fn convert_structure_point_value(
    old: &PointConfig,
    next: &PointConfig,
    current: &PointsConfig,
    points: &PointsConfig,
    value: &PointValue,
) -> Result<Option<PointValue>> {
    let PointValue::Structure(structure) = value else {
        anyhow::bail!("点位 {} 当前值不是结构体", next.id);
    };
    let old_struct_id = old
        .struct_type
        .as_deref()
        .with_context(|| format!("结构点位 {} 缺少 struct_type", old.id))?;
    let new_struct_id = next
        .struct_type
        .as_deref()
        .with_context(|| format!("结构点位 {} 缺少 struct_type", next.id))?;
    let old_struct = current
        .struct_types
        .iter()
        .find(|item| item.id == old_struct_id)
        .with_context(|| format!("找不到旧结构类型 {old_struct_id}"))?;
    let new_struct = points
        .struct_types
        .iter()
        .find(|item| item.id == new_struct_id)
        .with_context(|| format!("找不到新结构类型 {new_struct_id}"))?;
    if old_struct_id == new_struct_id && old_struct.fields == new_struct.fields {
        return Ok(None);
    }
    let default = point_initial_value(next, &points.enums, &points.struct_types)
        .with_context(|| format!("点位 {} 新初始值错误", next.id))?;
    let PointValue::Structure(default_value) = default else {
        anyhow::bail!("点位 {} 初始值不是结构体", next.id);
    };
    let migrated = migrate_structure_value(
        &old_struct.fields,
        &new_struct.fields,
        structure,
        &default_value,
    );
    Ok(Some(PointValue::Structure(migrated)))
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
        let converted = if old.data_type != point.data_type {
            if !point_data_type_change_supported(old.data_type, point.data_type) {
                anyhow::bail!(
                    "点位 {} 数据类型变化（{:?} -> {:?}）不受支持，变更被拒绝并继续使用旧配置",
                    point.id,
                    old.data_type,
                    point.data_type
                );
            }
            if old.data_type == PointDataType::Structure
                || point.data_type == PointDataType::Structure
            {
                // 结构与非结构表示之间无法逐字段映射，当前值重置为新配置初始值。
                let initial = point_initial_value(point, &next.enums, &next.struct_types)
                    .with_context(|| format!("点位 {} 新初始值错误", point.id))?;
                comm_core::log_out!(
                    "[ConfigReload] 点位 {} 数据类型 {:?} -> {:?} 无法逐字段映射，当前值重置为新初始值 {:?}",
                    point.id,
                    old.data_type,
                    point.data_type,
                    initial
                );
                Some(initial)
            } else {
                let state = store
                    .get(&point.id)
                    .with_context(|| format!("读取点位 {} 当前值失败", point.id))?;
                match convert_point_value(old.data_type, point.data_type, &state.value) {
                    Ok(converted) => Some(converted),
                    Err(error) => {
                        let initial = point_initial_value(point, &next.enums, &next.struct_types)
                            .with_context(|| format!("点位 {} 新初始值错误", point.id))?;
                        comm_core::log_out!(
                            "[ConfigReload] 点位 {} 当前值 {:?} 无法无损迁移（{:?} -> {:?}）：{error:#}；已重置为新初始值 {:?}",
                            point.id,
                            state.value,
                            old.data_type,
                            point.data_type,
                            initial
                        );
                        Some(initial)
                    }
                }
            }
        } else if old.data_type == PointDataType::Structure
            && point.data_type == PointDataType::Structure
        {
            let state = store
                .get(&point.id)
                .with_context(|| format!("读取点位 {} 当前值失败", point.id))?;
            convert_structure_point_value(old, point, current, next, &state.value)
                .with_context(|| format!("点位 {} 结构值无法迁移到新结构布局", point.id))?
        } else {
            None
        };
        let Some(converted) = converted else {
            continue;
        };
        let state = store
            .get(&point.id)
            .with_context(|| format!("读取点位 {} 当前值失败", point.id))?;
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

        store.register_metadata(
            point.id.clone(),
            PointMetadata {
                access: point.access_level(),
                engineering_unit: point.engineering_unit_domain(),
                engineering_range: point.effective_engineering_range(),
                write_limits: write_limits(point),
            },
        )?;
    }

    Ok(())
}

/// 清理配置中已删除点位的存储条目，确保后续同 ID 重新加入时按新初始值注册而不继承旧值。
pub(crate) fn unregister_removed_points_store(
    store: &PointStore,
    current: &PointsConfig,
    next: &PointsConfig,
) -> Result<()> {
    for old in &current.points {
        if next.points.iter().any(|point| point.id == old.id) {
            continue;
        }
        store
            .unregister(&old.id)
            .with_context(|| format!("注销已移除点位 {} 的存储失败", old.id))?;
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
        let next = config("Reset", "struct");
        let err = ensure_compatible_points(&current, &next)
            .expect_err("加载期展开的 struct 语法糖不产生变量节点，必须拒绝");
        assert!(err.to_string().contains("数据类型变化"));
    }

    #[test]
    fn cross_value_rank_point_type_changes_are_allowed() {
        for (old, next) in [
            ("double", "double_array"),
            ("double_array", "double"),
            ("boolean", "int32_array"),
            ("int32_array", "string"),
        ] {
            let current = config("Reset", old);
            let next_config = config("Reset", next);
            ensure_compatible_points(&current, &next_config)
                .unwrap_or_else(|error| panic!("{old} -> {next} 应允许热重载: {error}"));
        }
        assert!(point_data_type_change_supported(
            PointDataType::Structure,
            PointDataType::Double
        ));
        assert!(point_data_type_change_supported(
            PointDataType::Int32Array,
            PointDataType::Structure
        ));
        assert!(!point_data_type_change_supported(
            PointDataType::Structure,
            PointDataType::Struct
        ));
    }

    #[test]
    fn int64_to_double_conversion_rejects_precision_loss() {
        let to_double = |value: i64| {
            convert_point_value(
                PointDataType::Int64,
                PointDataType::Double,
                &PointValue::Int64(value),
            )
        };
        assert_eq!(to_double(42).unwrap(), PointValue::Double(42.0));
        // 2^53+2 是偶数，可被 f64 精确表示；2^53+1 不可。
        assert_eq!(
            to_double((1i64 << 53) + 2).unwrap(),
            PointValue::Double(((1i64 << 53) + 2) as f64)
        );
        assert!(to_double((1i64 << 53) + 1).is_err());
        assert!(to_double(i64::MAX).is_err(), "2^63 饱和边界不应误判为无损");
        assert_eq!(
            to_double(i64::MIN).unwrap(),
            PointValue::Double(-9_223_372_036_854_775_808.0),
            "i64::MIN 可被 f64 精确表示"
        );
        // 标量→单元素数组走同一转换规则。
        assert!(
            convert_point_value(
                PointDataType::Int64,
                PointDataType::DoubleArray,
                &PointValue::Int64((1i64 << 53) + 1)
            )
            .is_err()
        );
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
        assert!(point_data_type_change_supported(
            PointDataType::Boolean,
            PointDataType::String
        ));
        assert!(point_data_type_change_supported(
            PointDataType::Double,
            PointDataType::DoubleArray
        ));
        assert!(point_data_type_change_supported(
            PointDataType::Int32Array,
            PointDataType::String
        ));
        assert!(point_data_type_change_supported(
            PointDataType::DoubleArray,
            PointDataType::Int32Array
        ));
        assert!(point_data_type_change_supported(
            PointDataType::Int32Array,
            PointDataType::DoubleArray
        ));
        assert!(point_data_type_change_supported(
            PointDataType::Boolean,
            PointDataType::Double
        ));
        assert!(point_data_type_change_supported(
            PointDataType::String,
            PointDataType::Int64
        ));
        assert!(point_data_type_change_supported(
            PointDataType::Boolean,
            PointDataType::Int32Array
        ));
        assert!(point_data_type_change_supported(
            PointDataType::Boolean,
            PointDataType::Structure
        ));
        assert!(!point_data_type_change_supported(
            PointDataType::Boolean,
            PointDataType::Struct
        ));
    }

    #[test]
    fn converts_boolean_and_canonical_strings_losslessly() {
        let value = |old, next, value| convert_point_value(old, next, &value);
        assert_eq!(
            value(
                PointDataType::Boolean,
                PointDataType::Int32,
                PointValue::Boolean(true)
            )
            .unwrap(),
            PointValue::Int32(1)
        );
        assert_eq!(
            value(
                PointDataType::Double,
                PointDataType::Boolean,
                PointValue::Double(0.0)
            )
            .unwrap(),
            PointValue::Boolean(false)
        );
        assert_eq!(
            value(
                PointDataType::Boolean,
                PointDataType::String,
                PointValue::Boolean(true)
            )
            .unwrap(),
            PointValue::String("true".to_owned())
        );
        assert_eq!(
            value(
                PointDataType::String,
                PointDataType::Boolean,
                PointValue::String("false".to_owned())
            )
            .unwrap(),
            PointValue::Boolean(false)
        );
        assert_eq!(
            value(
                PointDataType::String,
                PointDataType::Int32,
                PointValue::String("-42".to_owned())
            )
            .unwrap(),
            PointValue::Int32(-42)
        );
        assert_eq!(
            value(
                PointDataType::Int64,
                PointDataType::String,
                PointValue::Int64(42)
            )
            .unwrap(),
            PointValue::String("42".to_owned())
        );
        assert_eq!(
            value(
                PointDataType::Double,
                PointDataType::String,
                PointValue::Double(1.5)
            )
            .unwrap(),
            PointValue::String("1.5".to_owned())
        );
        assert_eq!(
            value(
                PointDataType::String,
                PointDataType::Double,
                PointValue::String("1.5".to_owned())
            )
            .unwrap(),
            PointValue::Double(1.5)
        );
        assert!(
            value(
                PointDataType::Int32,
                PointDataType::Boolean,
                PointValue::Int32(2)
            )
            .is_err()
        );
        assert!(
            value(
                PointDataType::String,
                PointDataType::Int32,
                PointValue::String("01".to_owned())
            )
            .is_err()
        );
        assert!(
            value(
                PointDataType::String,
                PointDataType::Double,
                PointValue::String("1.0".to_owned())
            )
            .is_err()
        );
        assert!(
            value(
                PointDataType::String,
                PointDataType::Boolean,
                PointValue::String("TRUE".to_owned())
            )
            .is_err()
        );
        assert!(
            value(
                PointDataType::Boolean,
                PointDataType::String,
                PointValue::Boolean(true)
            )
            .is_ok()
        );
    }

    #[test]
    fn converts_numeric_arrays_and_rejects_lossy_elements() {
        let double_to_int = convert_point_value(
            PointDataType::DoubleArray,
            PointDataType::Int32Array,
            &PointValue::DoubleArray(vec![1.0, -2.0, 3.0]),
        )
        .unwrap();
        assert_eq!(double_to_int, PointValue::Int32Array(vec![1, -2, 3]));

        let int_to_double = convert_point_value(
            PointDataType::Int32Array,
            PointDataType::DoubleArray,
            &PointValue::Int32Array(vec![5, -6]),
        )
        .unwrap();
        assert_eq!(int_to_double, PointValue::DoubleArray(vec![5.0, -6.0]));

        for (old, next, value) in [
            (
                PointDataType::DoubleArray,
                PointDataType::Int32Array,
                PointValue::DoubleArray(vec![1.0, 2.5]),
            ),
            (
                PointDataType::DoubleArray,
                PointDataType::Int32Array,
                PointValue::DoubleArray(vec![f64::from(i32::MAX) + 1.0]),
            ),
            (
                PointDataType::DoubleArray,
                PointDataType::Int32Array,
                PointValue::DoubleArray(vec![f64::NAN]),
            ),
        ] {
            assert!(
                convert_point_value(old, next, &value).is_err(),
                "{value:?} 不应被无损转换"
            );
        }
    }

    #[test]
    fn converts_scalar_and_single_element_arrays_losslessly() {
        let value = |old, next, value| convert_point_value(old, next, &value);
        assert_eq!(
            value(
                PointDataType::Double,
                PointDataType::DoubleArray,
                PointValue::Double(1.5)
            )
            .unwrap(),
            PointValue::DoubleArray(vec![1.5])
        );
        assert_eq!(
            value(
                PointDataType::DoubleArray,
                PointDataType::Double,
                PointValue::DoubleArray(vec![1.5])
            )
            .unwrap(),
            PointValue::Double(1.5)
        );
        assert_eq!(
            value(
                PointDataType::Double,
                PointDataType::Int32Array,
                PointValue::Double(2.0)
            )
            .unwrap(),
            PointValue::Int32Array(vec![2])
        );
        assert_eq!(
            value(
                PointDataType::Int32Array,
                PointDataType::Boolean,
                PointValue::Int32Array(vec![1])
            )
            .unwrap(),
            PointValue::Boolean(true)
        );
        assert_eq!(
            value(
                PointDataType::Boolean,
                PointDataType::Int32Array,
                PointValue::Boolean(true)
            )
            .unwrap(),
            PointValue::Int32Array(vec![1])
        );
        assert_eq!(
            value(
                PointDataType::String,
                PointDataType::DoubleArray,
                PointValue::String("1.5".to_owned())
            )
            .unwrap(),
            PointValue::DoubleArray(vec![1.5])
        );
        assert_eq!(
            value(
                PointDataType::DoubleArray,
                PointDataType::String,
                PointValue::DoubleArray(vec![1.5])
            )
            .unwrap(),
            PointValue::String("1.5".to_owned())
        );
        assert_eq!(
            value(
                PointDataType::Int64,
                PointDataType::DoubleArray,
                PointValue::Int64(7)
            )
            .unwrap(),
            PointValue::DoubleArray(vec![7.0])
        );
        assert_eq!(
            value(
                PointDataType::DoubleArray,
                PointDataType::Int64,
                PointValue::DoubleArray(vec![7.0])
            )
            .unwrap(),
            PointValue::Int64(7)
        );

        for (old, next, current) in [
            (
                PointDataType::Double,
                PointDataType::Int32Array,
                PointValue::Double(2.5),
            ),
            (
                PointDataType::DoubleArray,
                PointDataType::Double,
                PointValue::DoubleArray(vec![1.0, 2.0]),
            ),
            (
                PointDataType::Int32Array,
                PointDataType::Boolean,
                PointValue::Int32Array(vec![2]),
            ),
            (
                PointDataType::String,
                PointDataType::DoubleArray,
                PointValue::String("hello".to_owned()),
            ),
            (
                PointDataType::Int32Array,
                PointDataType::String,
                PointValue::Int32Array(Vec::new()),
            ),
        ] {
            let result = value(old, next, current.clone());
            assert!(
                result.is_err(),
                "{old:?} -> {next:?} 的 {current:?} 不应被无损转换"
            );
        }
    }

    #[test]
    fn variable_type_data_type_changes_are_compatibility_checked() {
        let typed = |base_type: &str, child_type: &str| -> PointsConfig {
            toml::from_str(&format!(
                r#"
[[objects]]
id = "Process"
browse_name = "Process"
display_name = "Process"

[[variable_types]]
id = "BaseTempType"
browse_name = "BaseTempType"
display_name = "基础温度类型"
{base_type}
[[variable_types]]
id = "ChildTempType"
browse_name = "ChildTempType"
display_name = "子温度类型"
super_type = "BaseTempType"
{child_type}
[[points]]
id = "TypedTemp"
parent = "Process"
browse_name = "TypedTemp"
display_name = "类型化温度"
data_type = "double"
access = "read_only"
type_definition = "ChildTempType"
"#
            ))
            .expect("测试配置应可解析")
        };
        let base = typed("", "");
        let compatible = typed("data_type = \"double\"\n", "data_type = \"double\"\n");
        ensure_compatible_points(&base, &compatible).expect("父子类型同步切换应兼容");
        let incompatible = typed("data_type = \"double\"\n", "");
        let err = ensure_compatible_points(&base, &incompatible)
            .expect_err("子类型 DataType 不兼容时必须拒绝");
        assert!(err.to_string().contains("VariableType"));
    }

    #[test]
    fn resets_structure_point_values_to_new_initial_value() {
        let configs = |run_info: &str, scalar: &str| -> PointsConfig {
            toml::from_str(&format!(
                r#"
[[objects]]
id = "Process"
browse_name = "Process"
display_name = "Process"

[[struct_types]]
id = "RunInfo"
display_name = "运行信息"
fields = [ {{ name = "Label", data_type = "string" }} ]

[[points]]
id = "RunInfoPoint"
parent = "Process"
browse_name = "RunInfoPoint"
display_name = "运行信息点"
{run_info}
access = "read_write"

[[points]]
id = "ScalarPoint"
parent = "Process"
browse_name = "ScalarPoint"
display_name = "数值点"
{scalar}
access = "read_write"
"#
            ))
            .expect("测试配置应可解析")
        };
        let current = configs(
            "data_type = \"structure\"\nstruct_type = \"RunInfo\"\ninitial_value = { Label = \"old\" }",
            "data_type = \"double\"\ninitial_value = 2.5",
        );
        let next = configs(
            "data_type = \"double\"\ninitial_value = 7.5",
            "data_type = \"structure\"\nstruct_type = \"RunInfo\"\ninitial_value = { Label = \"seed\" }",
        );
        let store = PointStore::new(16);
        store
            .register(
                "RunInfoPoint",
                PointValue::Structure(comm_core::StructureValue {
                    fields: vec![comm_core::StructureField {
                        name: "Label".to_owned(),
                        value: comm_core::StructureFieldValue::String("live".to_owned()),
                    }],
                }),
            )
            .unwrap();
        store
            .register("ScalarPoint", PointValue::Double(2.5))
            .unwrap();

        let backups = convert_point_store_data_types(&current, &next, &store).unwrap();
        assert_eq!(
            store.get("RunInfoPoint").unwrap().value,
            PointValue::Double(7.5)
        );
        let migrated = store.get("ScalarPoint").unwrap().value.clone();
        let PointValue::Structure(structure) = migrated else {
            panic!("ScalarPoint 应重置为新配置结构初始值");
        };
        assert_eq!(structure.fields.len(), 1);
        assert_eq!(structure.fields[0].name, "Label");
        assert_eq!(
            structure.fields[0].value,
            comm_core::StructureFieldValue::String("seed".to_owned())
        );
        assert_eq!(backups.len(), 2);

        restore_point_store_values(&store, &backups);
        assert_eq!(
            store.get("ScalarPoint").unwrap().value,
            PointValue::Double(2.5)
        );
        assert!(matches!(
            store.get("RunInfoPoint").unwrap().value,
            PointValue::Structure(_)
        ));
    }

    #[test]
    fn resets_unconvertible_point_values_to_new_initial_value() {
        let configs = |values: [&str; 5]| -> PointsConfig {
            let [fraction, text, flag, packed, exact] = values;
            toml::from_str(&format!(
                r#"
[[objects]]
id = "Process"
browse_name = "Process"
display_name = "Process"

[[points]]
id = "Fraction"
parent = "Process"
browse_name = "Fraction"
display_name = "Fraction"
{fraction}
access = "read_write"

[[points]]
id = "Text"
parent = "Process"
browse_name = "Text"
display_name = "Text"
{text}
access = "read_write"

[[points]]
id = "Flag"
parent = "Process"
browse_name = "Flag"
display_name = "Flag"
{flag}
access = "read_write"

[[points]]
id = "Packed"
parent = "Process"
browse_name = "Packed"
display_name = "Packed"
{packed}
access = "read_write"

[[points]]
id = "Exact"
parent = "Process"
browse_name = "Exact"
display_name = "Exact"
{exact}
access = "read_write"
"#
            ))
            .expect("测试配置应可解析")
        };
        let current = configs([
            "data_type = \"double\"\ninitial_value = 1.0",
            "data_type = \"string\"\ninitial_value = \"init\"",
            "data_type = \"int32\"\ninitial_value = 0",
            "data_type = \"int32_array\"\ninitial_value = [1, 2]",
            "data_type = \"double\"\ninitial_value = 1.0",
        ]);
        let next = configs([
            "data_type = \"int32\"\ninitial_value = 3",
            "data_type = \"int32\"\ninitial_value = 5",
            "data_type = \"boolean\"\ninitial_value = true",
            "data_type = \"int32\"\ninitial_value = 9",
            "data_type = \"int32\"\ninitial_value = 99",
        ]);
        let store = PointStore::new(16);
        store
            .register("Fraction", PointValue::Double(12.5))
            .unwrap();
        store
            .register("Text", PointValue::String("01".to_owned()))
            .unwrap();
        store.register("Flag", PointValue::Int32(2)).unwrap();
        store
            .register("Packed", PointValue::Int32Array(vec![1, 2]))
            .unwrap();
        store.register("Exact", PointValue::Double(12.0)).unwrap();

        let backups = convert_point_store_data_types(&current, &next, &store).unwrap();
        assert_eq!(store.get("Fraction").unwrap().value, PointValue::Int32(3));
        assert_eq!(store.get("Text").unwrap().value, PointValue::Int32(5));
        assert_eq!(store.get("Flag").unwrap().value, PointValue::Boolean(true));
        assert_eq!(store.get("Packed").unwrap().value, PointValue::Int32(9));
        assert_eq!(
            store.get("Exact").unwrap().value,
            PointValue::Int32(12),
            "可无损转换的值应继续迁移而不是重置"
        );
        assert_eq!(backups.len(), 5);

        restore_point_store_values(&store, &backups);
        assert_eq!(
            store.get("Fraction").unwrap().value,
            PointValue::Double(12.5)
        );
        assert_eq!(
            store.get("Packed").unwrap().value,
            PointValue::Int32Array(vec![1, 2])
        );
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
