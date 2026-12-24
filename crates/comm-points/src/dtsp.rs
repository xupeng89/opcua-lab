//! DTSP 配置与映射契约。
//!
//! 本模块只负责把 [`PointsConfig`] 中的 `dtsp` 声明汇总为只读、可跨线程共享的
//! 映射规格（`dtsp_id ↔ point_id`、类型规格、权限与写入限制），不持有运行期句柄、
//! 线程、队列或值缓存；值获取、写回与生命周期由 `comm-simulation` 实现。
//!
//! ## 类型边界（DTSP 映射 v1）
//!
//! - 顶层支持标量（Boolean / Int32 / Int64 / Double / String）、配置内枚举、
//!   一维 `DoubleArray` / `Int32Array`（长度固定为点位 `initial_value` 数组长度且非空）
//!   与自定义 `Structure`。
//! - `Structure` 字段支持标量、枚举、一维数值数组、嵌套结构、一维结构数组
//!   （`value_rank = 1`）以及可选字段（`optional = true`）。嵌套结构/结构数组按
//!   结构类型递归展开为规格；结构字段的数值数组与结构数组没有类型级固定长度，
//!   由样本校验按一维、非空等契约规则检查。
//! - `Union` 不在当前配置类型模型与协议类型能力内，因此不提供映射规格；配置层也
//!   不会接受该类型。
//! - `data_type = "struct"` 语法糖需先由 [`PointsConfig::expand_structs`] 展开，字段级
//!   `dtsp` 已复制到展开后的子点位；映射构建阶段遇到未展开的 `Struct` 点位会直接报错。

use crate::domain::{AccessLevel, WriteLimits};
use crate::points::{
    PointAccess, PointConfig, PointDataType, PointKind, PointsConfig, StructTypeConfig,
};
use std::collections::{BTreeSet, HashMap, HashSet};
use std::fmt;
use std::sync::Arc;

/// DTSP 映射规格构建错误。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DtspMappingError {
    /// 出错点位 ID；配置级错误时为 `None`。
    pub point_id: Option<String>,
    /// 不含点位前缀的具体原因。
    pub message: String,
}

impl DtspMappingError {
    fn for_point(point_id: &str, message: impl Into<String>) -> Self {
        Self {
            point_id: Some(point_id.to_owned()),
            message: message.into(),
        }
    }

    fn config(message: impl Into<String>) -> Self {
        Self {
            point_id: None,
            message: message.into(),
        }
    }
}

impl fmt::Display for DtspMappingError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.point_id {
            Some(point_id) => write!(formatter, "{point_id}: {}", self.message),
            None => formatter.write_str(&self.message),
        }
    }
}

impl std::error::Error for DtspMappingError {}

/// 枚举类型规格：类型 ID 与允许的枚举整数值集合。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DtspEnumSpec {
    pub enum_type: String,
    pub values: BTreeSet<i32>,
}

/// 自定义 Structure 类型规格（字段顺序与类型定义一致）。
#[derive(Debug, Clone, PartialEq)]
pub struct DtspStructureSpec {
    pub struct_type: String,
    pub fields: Vec<DtspFieldSpec>,
}

/// 结构字段规格。
#[derive(Debug, Clone, PartialEq)]
pub struct DtspFieldSpec {
    pub name: String,
    /// 可选字段允许 `StructureFieldValue::Null`；必填字段不允许。
    pub optional: bool,
    pub value: DtspFieldValueSpec,
}

/// 结构字段值类型规格。
#[derive(Debug, Clone, PartialEq)]
pub enum DtspFieldValueSpec {
    Boolean,
    Int32,
    Int64,
    Double,
    String,
    /// 一维 Double 数组字段；没有类型级固定长度，样本须一维非空且元素有限。
    DoubleArray,
    /// 一维 Int32 数组字段；没有类型级固定长度，样本须一维非空。
    Int32Array,
    Enum(DtspEnumSpec),
    Structure(Box<DtspStructureSpec>),
    /// 一维结构数组字段（`value_rank = 1`）；样本须为结构数组。
    StructureArray(Box<DtspStructureSpec>),
}

/// 顶层 DTSP 点位值类型规格。
#[derive(Debug, Clone, PartialEq)]
pub enum DtspValueSpec {
    Boolean,
    Int32,
    Int64,
    Double,
    String,
    /// 一维 Double 数组；长度固定为配置 `initial_value` 的非空数组长度。
    DoubleArray {
        len: usize,
    },
    /// 一维 Int32 数组；长度固定为配置 `initial_value` 的非空数组长度。
    Int32Array {
        len: usize,
    },
    Enum(DtspEnumSpec),
    Structure(DtspStructureSpec),
}

/// 单个 DTSP 映射点位的只读规格。
#[derive(Debug, Clone, PartialEq)]
pub struct DtspPointSpec {
    pub point_id: String,
    pub dtsp_id: String,
    pub access: AccessLevel,
    /// 是否允许外部写入（等价于 `access.can_write()`）。
    pub writable: bool,
    /// 生效的外部写入限制（与 `PointStore::write_external` 共用同一领域规则）。
    pub write_limits: Option<WriteLimits>,
    pub value: DtspValueSpec,
}

impl DtspPointSpec {
    /// 是否允许外部写入。
    #[must_use]
    pub const fn is_writable(&self) -> bool {
        self.writable
    }
}

/// DTSP 映射快照：按 `dtsp_id` 与 `point_id` 双向索引。
///
/// 内部使用 [`Arc`] 保存点位规格，运行期可按 ID 克隆轻量句柄用于单次样本/写回校验，
/// 不持有可变状态；配置变化时由上层构建新的映射快照并原子替换。
#[derive(Debug, Clone, PartialEq)]
pub struct DtspMapping {
    specs: Vec<Arc<DtspPointSpec>>,
    by_dtsp: HashMap<String, Arc<DtspPointSpec>>,
    by_point: HashMap<String, Arc<DtspPointSpec>>,
}

impl DtspMapping {
    /// 从（通常已经展开并校验的）点位配置构建 DTSP 映射快照。
    ///
    /// 未配置 `dtsp` 的点位会被忽略。构建失败返回带点位上下文的
    /// [`DtspMappingError`]，调用方应拒绝该配置而不是发布部分映射。
    pub fn from_points(config: &PointsConfig) -> Result<Self, DtspMappingError> {
        let mut specs = Vec::new();
        let mut by_dtsp = HashMap::new();
        let mut by_point = HashMap::new();
        let mut seen_dtsp_ids = HashSet::new();
        let mut seen_point_ids = HashSet::new();

        for point in &config.points {
            let Some(dtsp) = &point.dtsp else {
                continue;
            };
            if dtsp.id.contains('\0') {
                return Err(DtspMappingError::for_point(
                    &point.id,
                    "dtsp.id 不能包含 NUL 字符",
                ));
            }
            if dtsp.id.trim().is_empty() {
                return Err(DtspMappingError::for_point(&point.id, "dtsp.id 不能为空"));
            }
            if !seen_dtsp_ids.insert(dtsp.id.as_str()) {
                return Err(DtspMappingError::for_point(
                    &point.id,
                    format!("DTSP 点位 ID 重复: {}", dtsp.id),
                ));
            }
            if !seen_point_ids.insert(point.id.as_str()) {
                return Err(DtspMappingError::config(format!(
                    "DTSP 映射点位 ID 重复: {}",
                    point.id
                )));
            }
            if matches!(point.point_kind, PointKind::Telemetry | PointKind::Status)
                && point.access == PointAccess::ReadWrite
            {
                return Err(DtspMappingError::for_point(
                    &point.id,
                    "dtsp 映射的 telemetry/status 点位必须为 read_only",
                ));
            }

            let value = build_value_spec(point, config)
                .map_err(|message| DtspMappingError::for_point(&point.id, message))?;
            let access = point.access_level();
            let spec = Arc::new(DtspPointSpec {
                point_id: point.id.clone(),
                dtsp_id: dtsp.id.clone(),
                access,
                writable: access.can_write(),
                write_limits: point.effective_write_limits(),
                value,
            });
            by_dtsp.insert(dtsp.id.clone(), Arc::clone(&spec));
            by_point.insert(point.id.clone(), Arc::clone(&spec));
            specs.push(spec);
        }

        Ok(Self {
            specs,
            by_dtsp,
            by_point,
        })
    }

    /// 映射的 DTSP 点位数量。
    #[must_use]
    pub fn len(&self) -> usize {
        self.specs.len()
    }

    /// 是否没有任何 DTSP 映射点位。
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.specs.is_empty()
    }

    /// 按配置顺序遍历全部映射规格。
    pub fn iter(&self) -> impl Iterator<Item = &DtspPointSpec> {
        self.specs.iter().map(Arc::as_ref)
    }

    /// 按 DTSP ID 查找映射规格（返回共享句柄）。
    #[must_use]
    pub fn get_by_dtsp_id(&self, dtsp_id: &str) -> Option<Arc<DtspPointSpec>> {
        self.by_dtsp.get(dtsp_id).cloned()
    }

    /// 按点位 ID 查找映射规格（返回共享句柄）。
    #[must_use]
    pub fn get_by_point_id(&self, point_id: &str) -> Option<Arc<DtspPointSpec>> {
        self.by_point.get(point_id).cloned()
    }
}

fn build_value_spec(point: &PointConfig, config: &PointsConfig) -> Result<DtspValueSpec, String> {
    let spec = match point.data_type {
        PointDataType::Boolean => DtspValueSpec::Boolean,
        PointDataType::Int32 => DtspValueSpec::Int32,
        PointDataType::Int64 => DtspValueSpec::Int64,
        PointDataType::Double => DtspValueSpec::Double,
        PointDataType::String => DtspValueSpec::String,
        PointDataType::DoubleArray => DtspValueSpec::DoubleArray {
            len: initial_array_len(point)?,
        },
        PointDataType::Int32Array => DtspValueSpec::Int32Array {
            len: initial_array_len(point)?,
        },
        PointDataType::Enum => {
            let enum_type = point
                .enum_type
                .as_deref()
                .ok_or_else(|| "枚举点位缺少 enum_type".to_owned())?;
            DtspValueSpec::Enum(build_enum_spec(config, enum_type)?)
        }
        PointDataType::Structure => {
            let struct_type = point
                .struct_type
                .as_deref()
                .ok_or_else(|| "结构点位缺少 struct_type".to_owned())?;
            DtspValueSpec::Structure(build_struct_spec(config, struct_type, &mut Vec::new())?)
        }
        PointDataType::Struct => {
            return Err("data_type = \"struct\" 应在配置展开后成为子点位，不能直接映射".to_owned());
        }
    };
    Ok(spec)
}

fn build_enum_spec(config: &PointsConfig, enum_type: &str) -> Result<DtspEnumSpec, String> {
    let enum_config = config
        .enums
        .iter()
        .find(|item| item.id == enum_type)
        .ok_or_else(|| format!("找不到枚举类型 {enum_type}"))?;
    if enum_config.variants.is_empty() {
        return Err(format!("枚举 {enum_type} 没有变体"));
    }
    Ok(DtspEnumSpec {
        enum_type: enum_type.to_owned(),
        values: enum_config.variants.iter().map(|v| v.value).collect(),
    })
}

fn build_struct_spec(
    config: &PointsConfig,
    struct_type_id: &str,
    stack: &mut Vec<String>,
) -> Result<DtspStructureSpec, String> {
    let struct_type = find_struct_type(config, struct_type_id)
        .ok_or_else(|| format!("找不到结构类型 {struct_type_id}"))?;
    if stack.iter().any(|id| id == struct_type_id) {
        return Err(format!("结构类型 {struct_type_id} 存在嵌套循环引用"));
    }
    stack.push(struct_type_id.to_owned());
    let result = build_struct_fields(config, struct_type, stack);
    stack.pop();
    let fields = result?;
    Ok(DtspStructureSpec {
        struct_type: struct_type_id.to_owned(),
        fields,
    })
}

fn build_struct_fields(
    config: &PointsConfig,
    struct_type: &StructTypeConfig,
    stack: &mut Vec<String>,
) -> Result<Vec<DtspFieldSpec>, String> {
    let mut fields = Vec::with_capacity(struct_type.fields.len());
    for field in &struct_type.fields {
        let value = build_struct_field_value(config, &struct_type.id, field, stack)
            .map_err(|message| format!("结构字段 {}: {message}", field.name))?;
        fields.push(DtspFieldSpec {
            name: field.name.clone(),
            optional: field.optional,
            value,
        });
    }
    Ok(fields)
}

fn build_struct_field_value(
    config: &PointsConfig,
    struct_type_id: &str,
    field: &crate::points::StructTypeFieldConfig,
    stack: &mut Vec<String>,
) -> Result<DtspFieldValueSpec, String> {
    let value = match field.data_type {
        PointDataType::Boolean => DtspFieldValueSpec::Boolean,
        PointDataType::Int32 => DtspFieldValueSpec::Int32,
        PointDataType::Int64 => DtspFieldValueSpec::Int64,
        PointDataType::Double => DtspFieldValueSpec::Double,
        PointDataType::String => DtspFieldValueSpec::String,
        PointDataType::DoubleArray => DtspFieldValueSpec::DoubleArray,
        PointDataType::Int32Array => DtspFieldValueSpec::Int32Array,
        PointDataType::Enum => {
            let enum_type = field
                .enum_type
                .as_deref()
                .ok_or_else(|| format!("{struct_type_id}: 枚举字段缺少 enum_type"))?;
            DtspFieldValueSpec::Enum(build_enum_spec(config, enum_type)?)
        }
        PointDataType::Structure => {
            let nested_type = field
                .struct_type
                .as_deref()
                .ok_or_else(|| format!("{struct_type_id}: 结构字段缺少 struct_type"))?;
            let nested = build_struct_spec(config, nested_type, stack)?;
            match field.value_rank {
                Some(1) => DtspFieldValueSpec::StructureArray(Box::new(nested)),
                None | Some(-1) => DtspFieldValueSpec::Structure(Box::new(nested)),
                Some(other) => {
                    return Err(format!(
                        "{struct_type_id}: 结构字段 value_rank 仅支持 -1 或 1（当前 {other}）"
                    ));
                }
            }
        }
        PointDataType::Struct => {
            return Err(format!(
                "{struct_type_id}: 结构字段不支持 data_type = \"struct\""
            ));
        }
    };
    Ok(value)
}

fn find_struct_type<'a>(
    config: &'a PointsConfig,
    struct_type_id: &str,
) -> Option<&'a StructTypeConfig> {
    config
        .struct_types
        .iter()
        .find(|item| item.id == struct_type_id)
}

fn initial_array_len(point: &PointConfig) -> Result<usize, String> {
    let values = point
        .initial_value
        .as_ref()
        .and_then(toml::Value::as_array)
        .ok_or_else(|| "数组点位缺少数组 initial_value".to_owned())?;
    if values.is_empty() {
        return Err("数组 initial_value 不能为空".to_owned());
    }
    Ok(values.len())
}
