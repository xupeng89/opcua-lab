//! DTSP 数据模型 → OPC UA 点位配置的映射与值校验。
//!
//! 适配器只依赖 `comm-points` 的配置模型与 `comm-core` 的领域值类型，不感知
//! open62541 或 DTSP 业务模块；映射规则见 `docs/DTSP-点位映射契约.md`。

use comm_core::{PointValue, StructureFieldValue, WriteLimits};
use comm_points::{PointAccess, PointConfig, PointDataType, PointKind, PointsConfig};
use std::collections::{HashMap, HashSet};
use std::sync::Arc;

#[derive(Debug, Clone)]
pub(crate) enum FieldSpec {
    Boolean,
    Int32,
    Int64,
    Double,
    String,
    Enum { values: HashSet<i32> },
}

impl FieldSpec {
    fn validate(&self, value: &StructureFieldValue) -> Result<(), String> {
        match (self, value) {
            (Self::Boolean, StructureFieldValue::Boolean(_))
            | (Self::Int32, StructureFieldValue::Int32(_))
            | (Self::Int64, StructureFieldValue::Int64(_)) => Ok(()),
            (Self::Double, StructureFieldValue::Double(number)) => {
                if number.is_finite() {
                    Ok(())
                } else {
                    Err("Double 字段不能是 NaN/Infinity".into())
                }
            }
            (Self::String, StructureFieldValue::String(text)) => {
                if text.contains('\0') {
                    Err("String 字段不能包含 NUL".into())
                } else {
                    Ok(())
                }
            }
            (Self::Enum { values }, StructureFieldValue::Int32(code)) => {
                if values.contains(code) {
                    Ok(())
                } else {
                    Err(format!("未知枚举值 {code}"))
                }
            }
            _ => Err(format!("结构字段类型不匹配，期望 {self:?}")),
        }
    }
}

#[derive(Debug, Clone)]
pub(crate) struct StructureFieldSpec {
    pub(crate) name: String,
    pub(crate) kind: FieldSpec,
}

#[derive(Debug, Clone)]
pub(crate) struct StructureSpec {
    pub(crate) fields: Vec<StructureFieldSpec>,
}

#[derive(Debug, Clone)]
pub(crate) enum ValueSpec {
    Boolean,
    Int32,
    Int64,
    Double,
    String,
    DoubleArray { len: usize },
    Int32Array { len: usize },
    Enum { values: HashSet<i32> },
    Structure(StructureSpec),
}

impl ValueSpec {
    pub(crate) fn from_point(point: &PointConfig, config: &PointsConfig) -> Result<Self, String> {
        let spec = match point.data_type {
            PointDataType::Boolean => Self::Boolean,
            PointDataType::Int32 => Self::Int32,
            PointDataType::Int64 => Self::Int64,
            PointDataType::Double => Self::Double,
            PointDataType::String => Self::String,
            PointDataType::DoubleArray => Self::DoubleArray {
                len: initial_array_len(point)?,
            },
            PointDataType::Int32Array => Self::Int32Array {
                len: initial_array_len(point)?,
            },
            PointDataType::Enum => {
                let name = point
                    .enum_type
                    .as_deref()
                    .ok_or_else(|| format!("{}: 枚举点位缺少 enum_type", point.id))?;
                let values = enum_values(config, name)?;
                Self::Enum { values }
            }
            PointDataType::Structure => {
                let name = point
                    .struct_type
                    .as_deref()
                    .ok_or_else(|| format!("{}: 结构点位缺少 struct_type", point.id))?;
                let struct_type = config
                    .struct_types
                    .iter()
                    .find(|item| item.id == name)
                    .ok_or_else(|| format!("{}: 找不到结构类型 {name}", point.id))?;
                let mut fields = Vec::with_capacity(struct_type.fields.len());
                for field in &struct_type.fields {
                    let kind = match field.data_type {
                        PointDataType::Boolean => FieldSpec::Boolean,
                        PointDataType::Int32 => FieldSpec::Int32,
                        PointDataType::Int64 => FieldSpec::Int64,
                        PointDataType::Double => FieldSpec::Double,
                        PointDataType::String => FieldSpec::String,
                        PointDataType::Enum => {
                            let enum_name = field.enum_type.as_deref().ok_or_else(|| {
                                format!("{}.{}: 枚举字段缺少 enum_type", struct_type.id, field.name)
                            })?;
                            FieldSpec::Enum {
                                values: enum_values(config, enum_name)?,
                            }
                        }
                        other => {
                            return Err(format!(
                                "{}: 结构字段 {} 类型 {other:?} 不支持 DTSP 映射",
                                struct_type.id, field.name
                            ));
                        }
                    };
                    fields.push(StructureFieldSpec {
                        name: field.name.clone(),
                        kind,
                    });
                }
                Self::Structure(StructureSpec { fields })
            }
            PointDataType::Struct => {
                return Err(format!(
                    "{}: data_type = \"struct\" 应在配置展开后成为子点位，不能直接映射",
                    point.id
                ));
            }
        };
        Ok(spec)
    }

    pub(crate) fn validate(&self, value: &PointValue) -> Result<(), String> {
        match (self, value) {
            (Self::Boolean, PointValue::Boolean(_))
            | (Self::Int32, PointValue::Int32(_))
            | (Self::Int64, PointValue::Int64(_)) => Ok(()),
            (Self::Double, PointValue::Double(number)) => {
                if number.is_finite() {
                    Ok(())
                } else {
                    Err("Double 不能是 NaN/Infinity".into())
                }
            }
            (Self::String, PointValue::String(text)) => {
                if text.contains('\0') {
                    Err("String 不能包含 NUL".into())
                } else {
                    Ok(())
                }
            }
            (Self::DoubleArray { len }, PointValue::DoubleArray(values)) => {
                if values.is_empty() {
                    return Err("DoubleArray 不能为空".into());
                }
                if values.len() != *len {
                    return Err(format!(
                        "DoubleArray 长度不匹配：期望 {len}，实际 {}",
                        values.len()
                    ));
                }
                if values.iter().any(|number| !number.is_finite()) {
                    return Err("DoubleArray 不能包含 NaN/Infinity".into());
                }
                Ok(())
            }
            (Self::Int32Array { len }, PointValue::Int32Array(values)) => {
                if values.is_empty() {
                    return Err("Int32Array 不能为空".into());
                }
                if values.len() != *len {
                    return Err(format!(
                        "Int32Array 长度不匹配：期望 {len}，实际 {}",
                        values.len()
                    ));
                }
                Ok(())
            }
            (Self::Enum { values }, PointValue::Int32(code)) => {
                if values.contains(code) {
                    Ok(())
                } else {
                    Err(format!("未知枚举值 {code}"))
                }
            }
            (Self::Structure(spec), PointValue::Structure(structure)) => {
                if structure.fields.len() != spec.fields.len() {
                    return Err(format!(
                        "结构字段数量不匹配：期望 {}，实际 {}",
                        spec.fields.len(),
                        structure.fields.len()
                    ));
                }
                for (expected, actual) in spec.fields.iter().zip(&structure.fields) {
                    if expected.name != actual.name {
                        return Err(format!(
                            "结构字段顺序/名称不匹配：期望 {}，实际 {}",
                            expected.name, actual.name
                        ));
                    }
                    expected
                        .kind
                        .validate(&actual.value)
                        .map_err(|error| format!("字段 {}: {error}", expected.name))?;
                }
                Ok(())
            }
            _ => Err(format!("PointValue 类型与配置不匹配，期望 {self:?}")),
        }
    }
}

fn initial_array_len(point: &PointConfig) -> Result<usize, String> {
    let values = point
        .initial_value
        .as_ref()
        .and_then(|value| value.as_array())
        .ok_or_else(|| format!("{}: 数组点位缺少数组 initial_value", point.id))?;
    if values.is_empty() {
        return Err(format!("{}: 数组 initial_value 不能为空", point.id));
    }
    Ok(values.len())
}

fn enum_values(config: &PointsConfig, name: &str) -> Result<HashSet<i32>, String> {
    let enum_config = config
        .enums
        .iter()
        .find(|item| item.id == name)
        .ok_or_else(|| format!("找不到枚举类型 {name}"))?;
    if enum_config.variants.is_empty() {
        return Err(format!("枚举 {name} 没有变体"));
    }
    Ok(enum_config.variants.iter().map(|v| v.value).collect())
}

#[derive(Debug)]
pub(crate) struct MappedPoint {
    pub(crate) point_id: String,
    pub(crate) dtsp_id: String,
    pub(crate) writable: bool,
    /// 生效的外部写入限制（与 PointStore 共用同一领域规则）。
    pub(crate) write_limits: Option<WriteLimits>,
    pub(crate) spec: ValueSpec,
}

impl MappedPoint {
    pub(crate) fn validate(&self, value: &PointValue) -> Result<(), String> {
        self.spec.validate(value)
    }

    /// 写回校验：类型规格 + 写入限制（仅对数值标量生效）。
    ///
    /// 与 `PointStore::write_external` 使用同一个 [`WriteLimits`] 领域类型与判定规则，
    /// 防止 DTSP 回写路径绕过范围约束。
    pub(crate) fn validate_write(&self, value: &PointValue) -> Result<(), String> {
        self.validate(value)?;
        let Some(limits) = self.write_limits else {
            return Ok(());
        };
        let numeric = match value {
            PointValue::Double(number) => Some(*number),
            PointValue::Int32(number) => Some(f64::from(*number)),
            PointValue::Int64(number) => Some(*number as f64),
            _ => None,
        };
        if let Some(number) = numeric
            && !limits.allows(number)
        {
            return Err(format!(
                "写入值 {number} 超出写入限制 [{}, {}]",
                limits.min, limits.max
            ));
        }
        Ok(())
    }
}

#[derive(Debug)]
pub(crate) struct Mapping {
    pub(crate) generation: u64,
    pub(crate) applied: bool,
    pub(crate) by_dtsp: HashMap<String, Arc<MappedPoint>>,
    pub(crate) by_point: HashMap<String, Arc<MappedPoint>>,
}

impl Mapping {
    pub(crate) fn pending() -> Self {
        Self {
            generation: 0,
            applied: false,
            by_dtsp: HashMap::new(),
            by_point: HashMap::new(),
        }
    }

    pub(crate) fn empty(generation: u64) -> Self {
        Self {
            generation,
            applied: true,
            by_dtsp: HashMap::new(),
            by_point: HashMap::new(),
        }
    }
}

pub(crate) fn build_mapping(generation: u64, config: &PointsConfig) -> Result<Mapping, String> {
    let mut by_dtsp = HashMap::new();
    let mut by_point = HashMap::new();

    for point in &config.points {
        let Some(dtsp) = &point.dtsp else {
            continue;
        };
        if dtsp.id.contains('\0') || dtsp.id.trim().is_empty() {
            return Err(format!("{}: dtsp.id 不能为空或包含 NUL", point.id));
        }
        if matches!(point.point_kind, PointKind::Telemetry | PointKind::Status)
            && point.access == PointAccess::ReadWrite
        {
            return Err(format!(
                "{}: dtsp 映射的 telemetry/status 点位必须为 read_only",
                point.id
            ));
        }
        let spec = ValueSpec::from_point(point, config)
            .map_err(|error| format!("{}: {error}", point.id))?;
        let mapped = Arc::new(MappedPoint {
            point_id: point.id.clone(),
            dtsp_id: dtsp.id.clone(),
            writable: point.access_level().can_write(),
            write_limits: point.effective_write_limits(),
            spec,
        });
        if by_dtsp
            .insert(dtsp.id.clone(), Arc::clone(&mapped))
            .is_some()
        {
            return Err(format!("DTSP 点位 ID 重复: {}", dtsp.id));
        }
        by_point.insert(point.id.clone(), mapped);
    }

    Ok(Mapping {
        generation,
        applied: true,
        by_dtsp,
        by_point,
    })
}
