use serde::Deserialize;
use std::collections::HashSet;

use crate::domain::{AccessLevel, EngineeringRange, EngineeringUnit, WriteLimits};
use crate::events::{EventConfig, EventTypeConfig};
use crate::methods::MethodConfig;

/// 点位用途分类：工业现场常见的四类语义，用于分组展示与下游映射。
///
/// 对应 PPT 里的 `point_kind`：遥测/设定值/状态/指令。UA 侧以字符串属性
/// `PointKind` 暴露（`Telemetry`/`Setpoint`/`Status`/`Command`）。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PointKind {
    /// 测量值（只读为主）。
    #[default]
    Telemetry,
    /// 设定值（可写）。
    Setpoint,
    /// 状态/标志位。
    Status,
    /// 指令（一次性动作）。
    Command,
}

impl PointKind {
    /// UA 属性值（PascalCase，便于其他系统按字符串匹配）。
    pub const fn label(self) -> &'static str {
        match self {
            Self::Telemetry => "Telemetry",
            Self::Setpoint => "Setpoint",
            Self::Status => "Status",
            Self::Command => "Command",
        }
    }

    /// 中文名，用于文档与 TUI 的辅助展示。
    pub const fn label_zh(self) -> &'static str {
        match self {
            Self::Telemetry => "遥测",
            Self::Setpoint => "设定值",
            Self::Status => "状态",
            Self::Command => "指令",
        }
    }
}

/// 工业信号类型：模拟量输入/输出、开关量输入/输出，与底层通信协议无关。
///
/// UA 侧以字符串属性 `IoType` 暴露（`AI`/`AO`/`DI`/`DO`）；未配置时该属性不创建。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PointIoType {
    /// 模拟量输入（Analog Input）。
    Ai,
    /// 模拟量输出（Analog Output）。
    Ao,
    /// 开关量输入（Digital Input）。
    Di,
    /// 开关量输出（Digital Output）。
    Do,
}

impl PointIoType {
    /// UA 属性值（大写短名，便于 PLC/DCS 与第三方系统匹配）。
    pub const fn label(self) -> &'static str {
        match self {
            Self::Ai => "AI",
            Self::Ao => "AO",
            Self::Di => "DI",
            Self::Do => "DO",
        }
    }

    /// 中文名，用于文档与 TUI 的辅助展示。
    pub const fn label_zh(self) -> &'static str {
        match self {
            Self::Ai => "模拟量输入",
            Self::Ao => "模拟量输出",
            Self::Di => "开关量输入",
            Self::Do => "开关量输出",
        }
    }

    /// 与数据类型的基础兼容矩阵（领域校验的唯一来源）。
    ///
    /// - `AI` / `AO`：数值标量与数值数组，支持合理的工业整数扩展；
    /// - `DI` / `DO`：Boolean、整数（位/字状态）、Int32Array 与 Enum（多态离散量）。
    ///
    /// `String`、`Struct`、`Structure` 不与任何 IoType 兼容。
    /// 若现场需要新的特殊组合，在此矩阵统一扩展并补充测试，不在单点配置中静默放行。
    #[must_use]
    pub const fn accepts_data_type(self, data_type: PointDataType) -> bool {
        match self {
            Self::Ai | Self::Ao => matches!(
                data_type,
                PointDataType::Double
                    | PointDataType::Int32
                    | PointDataType::Int64
                    | PointDataType::DoubleArray
                    | PointDataType::Int32Array
            ),
            Self::Di | Self::Do => matches!(
                data_type,
                PointDataType::Boolean
                    | PointDataType::Int32
                    | PointDataType::Int64
                    | PointDataType::Int32Array
                    | PointDataType::Enum
            ),
        }
    }
}

/// 配置级 Structure DataType 定义（支持标量、配置内枚举与嵌套结构字段）。
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StructTypeConfig {
    pub id: String,
    #[serde(default)]
    pub namespace: Option<String>,
    #[serde(default)]
    pub browse_name: Option<String>,
    pub display_name: String,
    #[serde(default)]
    pub description: Option<String>,
    /// 父类型 NodeId 文本；缺省 Structure（`i=22`）。
    #[serde(default)]
    pub super_type: Option<String>,
    pub fields: Vec<StructTypeFieldConfig>,
}

impl StructTypeConfig {
    /// BrowseName 缺省回退 ID。
    pub fn browse_name(&self) -> &str {
        self.browse_name.as_deref().unwrap_or(&self.id)
    }
}

/// Structure DataType 的字段定义；支持内置标量、配置内枚举与嵌套结构。
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StructTypeFieldConfig {
    pub name: String,
    #[serde(default)]
    pub description: Option<String>,
    /// 支持内置标量/数组（boolean/int32/int64/double/string/double_array/int32_array）、`enum` 及 `structure`。
    pub data_type: PointDataType,
    /// `data_type = "enum"` 时必填，指向配置内 `[[enums]]` 的 id。
    #[serde(default)]
    pub enum_type: Option<String>,
    /// `data_type = "structure"` 时必填，指向配置内 `[[struct_types]]` 的 id。
    #[serde(default)]
    pub struct_type: Option<String>,
    /// 仅 `data_type = "structure"` 时可选：`-1` 标量（默认），`1` 一维结构数组（数组元素为该结构类型）。
    #[serde(default)]
    pub value_rank: Option<i32>,
    /// `true` 时该字段为可选字段（OPC UA `StructureWithOptionalFields`），初始值与 JSON 输入允许省略或写 `null`。
    #[serde(default)]
    pub optional: bool,
}

/// 类型节点的成员变量声明（实例声明模板）：实例化类型时作为 Mandatory 子节点复制到实例。
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TypeMemberConfig {
    /// 成员 BrowseName；实例上复制出的子节点同名。
    pub browse_name: String,
    /// DisplayName；缺省同 `browse_name`。
    #[serde(default)]
    pub display_name: Option<String>,
    #[serde(default)]
    pub description: Option<String>,
    /// 支持内置标量/数组类型（boolean/int32/int64/double/string/*_array）、`enum` 及 `structure`。
    pub data_type: PointDataType,
    /// `data_type = "enum"` 时必填，指向配置内 `[[enums]]` 的 id。
    #[serde(default)]
    pub enum_type: Option<String>,
    /// `data_type = "structure"` 时必填，指向配置内 `[[struct_types]]` 的 id。
    #[serde(default)]
    pub struct_type: Option<String>,
    /// 可选初始值；枚举成员可写变体名或整数，结构成员写与字段一一对应的 TOML 表。
    #[serde(default)]
    pub initial_value: Option<toml::Value>,
    /// 成员节点访问级别；缺省 read_only。
    #[serde(default)]
    pub access: Option<PointAccess>,
    /// `true` 时用 `HasProperty` 引用，缺省 `HasComponent`。
    #[serde(default)]
    pub property: bool,
    #[serde(default)]
    pub engineering_unit: Option<String>,
    #[serde(default)]
    pub engineering_unit_id: Option<i32>,
}

impl TypeMemberConfig {
    /// DisplayName 缺省回退 BrowseName。
    pub fn display_name(&self) -> &str {
        self.display_name.as_deref().unwrap_or(&self.browse_name)
    }
}

/// 配置级 ObjectType 定义；`super_type` 接受 NodeId 文本（如 `i=58`）或配置内同类类型 ID。
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ObjectTypeConfig {
    pub id: String,
    #[serde(default)]
    pub namespace: Option<String>,
    #[serde(default)]
    pub browse_name: Option<String>,
    pub display_name: String,
    #[serde(default)]
    pub description: Option<String>,
    /// 父类型 NodeId 文本；缺省 BaseObjectType（`i=58`）。
    #[serde(default)]
    pub super_type: Option<String>,
    #[serde(default)]
    pub is_abstract: bool,
    /// 成员变量声明（Mandatory 实例声明模板）。
    #[serde(default)]
    pub members: Vec<TypeMemberConfig>,
}

impl ObjectTypeConfig {
    /// BrowseName 缺省回退 ID。
    pub fn browse_name(&self) -> &str {
        self.browse_name.as_deref().unwrap_or(&self.id)
    }
}

/// 配置级 VariableType 定义；`super_type` 只接受 NodeId 文本（如 `i=63`）。
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct VariableTypeConfig {
    pub id: String,
    #[serde(default)]
    pub namespace: Option<String>,
    #[serde(default)]
    pub browse_name: Option<String>,
    pub display_name: String,
    #[serde(default)]
    pub description: Option<String>,
    /// 父类型 NodeId 文本；缺省 BaseDataVariableType（`i=63`）。
    #[serde(default)]
    pub super_type: Option<String>,
    #[serde(default)]
    pub is_abstract: bool,
    /// 该变量类型的 DataType；缺省 BaseDataType（`i=24`，不限类型）。
    /// 支持内置标量/数组、`enum`（需 `enum_type`）与 `structure`（需 `struct_type`）。
    #[serde(default)]
    pub data_type: Option<PointDataType>,
    /// `data_type = "enum"` 时必填，指向配置内 `[[enums]]` 的 id。
    #[serde(default)]
    pub enum_type: Option<String>,
    /// `data_type = "structure"` 时必填，指向配置内 `[[struct_types]]` 的 id。
    #[serde(default)]
    pub struct_type: Option<String>,
    /// 成员变量声明（Mandatory 实例声明模板）。
    #[serde(default)]
    pub members: Vec<TypeMemberConfig>,
}

impl VariableTypeConfig {
    /// BrowseName 缺省回退 ID。
    pub fn browse_name(&self) -> &str {
        self.browse_name.as_deref().unwrap_or(&self.id)
    }

    /// 判断点位的数据类型是否满足该 VariableType 的 DataType 约束。
    ///
    /// `data_type = None` 对应 BaseDataType（不限类型）；内置类型、枚举与结构类型按精确类型匹配。
    pub fn accepts_point(&self, point: &PointConfig) -> bool {
        match self.data_type {
            None => true,
            Some(PointDataType::Enum) => {
                point.data_type == PointDataType::Enum && point.enum_type == self.enum_type
            }
            Some(PointDataType::Structure) => {
                point.data_type == PointDataType::Structure && point.struct_type == self.struct_type
            }
            Some(PointDataType::Struct) => false,
            Some(data_type) => point.data_type == data_type,
        }
    }

    /// 判断子类型的 DataType 是否为父类型 DataType 的兼容收窄（相同或更具体）。
    ///
    /// `data_type = None` 代表 BaseDataType，可接受任意子类型；具体类型按精确类型匹配。
    pub fn accepts_subtype(&self, child: &VariableTypeConfig) -> bool {
        match self.data_type {
            None => true,
            Some(PointDataType::Enum) => {
                child.data_type == Some(PointDataType::Enum) && child.enum_type == self.enum_type
            }
            Some(PointDataType::Structure) => {
                child.data_type == Some(PointDataType::Structure)
                    && child.struct_type == self.struct_type
            }
            Some(PointDataType::Struct) => false,
            Some(data_type) => child.data_type == Some(data_type),
        }
    }
}

/// 配置级枚举类型定义；服务端注册为 `Enumeration` 子类型 DataType 节点。
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EnumConfig {
    pub id: String,
    /// 所属命名空间 URI；缺省取端点主命名空间，必须与使用它的点位同命名空间。
    #[serde(default)]
    pub namespace: Option<String>,
    /// BrowseName；缺省使用 `id`。
    #[serde(default)]
    pub browse_name: Option<String>,
    pub display_name: String,
    #[serde(default)]
    pub description: Option<String>,
    pub variants: Vec<EnumVariantConfig>,
}

impl EnumConfig {
    /// BrowseName 缺省回退 ID。
    pub fn browse_name(&self) -> &str {
        self.browse_name.as_deref().unwrap_or(&self.id)
    }

    /// 把配置值（变体名或枚举整数值）解析成 Int32 枚举值。
    pub fn resolve_value(&self, value: &toml::Value) -> Result<i32, String> {
        if let Some(name) = value.as_str() {
            return self
                .variants
                .iter()
                .find(|variant| variant.name == name)
                .map(|variant| variant.value)
                .ok_or_else(|| format!("枚举 {} 没有名为 {} 的变体", self.id, name));
        }
        if let Some(number) = value.as_integer() {
            let value =
                i32::try_from(number).map_err(|_| format!("枚举值超出 Int32 范围: {number}"))?;
            if self.variants.iter().any(|variant| variant.value == value) {
                return Ok(value);
            }
            return Err(format!("枚举 {} 没有值为 {} 的变体", self.id, value));
        }
        Err(format!(
            "枚举 {} 的初始值必须是变体名（字符串）或变体值（整数）",
            self.id
        ))
    }
}

/// 枚举的一个变体。
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EnumVariantConfig {
    pub name: String,
    pub value: i32,
    /// `EnumStrings` 里展示的文本；缺省与 `name` 相同。
    #[serde(default)]
    pub display_name: Option<String>,
}

pub const DEFAULT_HISTORY_CAPACITY: usize = 1024;
pub const MAX_HISTORY_CAPACITY: usize = 1_000_000;

/// 服务端历史数据配置；缺省开启，保持原有 HistoryRead 行为。
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct HistoryConfig {
    /// 是否记录并暴露历史数据；关闭后不再给节点标记 `Historizing`。
    pub enabled: bool,
    /// 每个点位保留的样本数。
    pub capacity: usize,
    /// 样本保留时长（秒）；缺省不按时间淘汰，仅受容量限制。
    pub retention_secs: Option<u64>,
    /// 采样最小间隔（毫秒）；缺省记录每次更新。
    pub sample_interval_ms: Option<u64>,
    /// SQLite 历史文件；省略时只使用进程内内存，重启丢失。
    pub sqlite_path: Option<String>,
}

impl Default for HistoryConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            capacity: DEFAULT_HISTORY_CAPACITY,
            retention_secs: None,
            sample_interval_ms: None,
            sqlite_path: None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PointsConfig {
    #[serde(default)]
    pub objects: Vec<ObjectConfig>,

    #[serde(default)]
    pub points: Vec<PointConfig>,

    /// OPC UA Methods：挂在对象下的命令节点，v1 由服务端写点位执行。
    #[serde(default)]
    pub methods: Vec<MethodConfig>,

    /// 配置级自定义 EventType：服务端创建 ObjectType 子类型及其字段属性。
    #[serde(default)]
    pub event_types: Vec<EventTypeConfig>,

    /// 事件规则：点位阈值越限时由服务端触发 OPC UA Event。
    #[serde(default)]
    pub events: Vec<EventConfig>,

    /// 自定义 OPC UA View：在标准 Views 文件夹下暴露节点子集。
    #[serde(default)]
    pub views: Vec<ViewConfig>,

    /// 配置级枚举类型：服务端据此创建 `Enumeration` 子类型 DataType 节点。
    #[serde(default)]
    pub enums: Vec<EnumConfig>,

    /// 配置级 ObjectType 定义：服务端创建 `HasSubtype` 子类型节点，可被对象 `type_definition` 引用。
    #[serde(default)]
    pub object_types: Vec<ObjectTypeConfig>,

    /// 配置级 VariableType 定义：服务端创建 `HasSubtype` 子类型节点，可被点位 `type_definition` 引用。
    #[serde(default)]
    pub variable_types: Vec<VariableTypeConfig>,

    /// 配置级 Structure DataType 定义（v1 仅内置标量字段，整值读写）。
    #[serde(default)]
    pub struct_types: Vec<StructTypeConfig>,

    /// 服务端历史数据；缺省开启，容量 1024，不按时间淘汰。
    #[serde(default)]
    pub history: HistoryConfig,
}

impl PointsConfig {
    /// 把 `data_type = "struct"` 的点位展开成「对象 + 子点位」。
    ///
    /// 展开放在配置层完成：地址空间、PointStore、节点授权、仿真与 TUI 都只看到
    /// 普通对象与普通点位，不需要每一层再区分结构体。展开后的配置与原配置不可混用。
    pub fn expand_structs(mut self) -> Result<Self, String> {
        let mut expanded = Vec::with_capacity(self.points.len());

        for point in std::mem::take(&mut self.points) {
            if point.data_type != PointDataType::Struct {
                if point.initial_value.is_none() {
                    return Err(format!("{}: 缺少 initial_value", point.id));
                }
                expanded.push(point);
                continue;
            }

            let Some(config) = &point.struct_fields else {
                return Err(format!(
                    "{}: 结构体必须配置 [points.struct] 的 fields",
                    point.id
                ));
            };
            if config.fields.is_empty() {
                return Err(format!("{}: struct.fields 不能为空", point.id));
            }
            if point.initial_value.is_some() {
                return Err(format!(
                    "{}: 结构体本身不承载值，initial_value 请写在字段上",
                    point.id
                ));
            }
            if point.simulation.is_some() {
                return Err(format!("{}: 结构体不支持 simulation", point.id));
            }
            if point.dtsp.is_some() {
                return Err(format!(
                    "{}: 结构体不支持点位级 dtsp，DTSP 映射请配置在字段上",
                    point.id
                ));
            }

            // 结构体节点本身是 Object，字段是其 HasComponent 子变量。
            self.objects.push(ObjectConfig {
                id: point.id.clone(),
                namespace: point.namespace.clone(),
                parent: Some(point.parent.clone()),
                type_definition: None,
                browse_name: point.browse_name.clone(),
                display_name: point.display_name.clone(),
                description: point.description.clone(),
            });

            let mut seen = HashSet::new();
            for field in &config.fields {
                if field.id.trim().is_empty() {
                    return Err(format!("{}: 字段 ID 不能为空", point.id));
                }
                if !seen.insert(field.id.as_str()) {
                    return Err(format!("{}: 字段 {} 重复", point.id, field.id));
                }
                if field.data_type == PointDataType::Struct {
                    return Err(format!("{}: 字段 {} 不支持嵌套结构体", point.id, field.id));
                }

                // 字段间用 "." 连接；点位 ID 的唯一性由 validate_points 兜底检查。
                expanded.push(PointConfig {
                    id: format!("{}.{}", point.id, field.id),
                    namespace: point.namespace.clone(),
                    parent: point.id.clone(),
                    browse_name: field
                        .browse_name
                        .clone()
                        .unwrap_or_else(|| field.id.clone()),
                    display_name: field
                        .display_name
                        .clone()
                        .unwrap_or_else(|| format!("{} {}", point.display_name, field.id)),
                    description: field.description.clone(),
                    modbus: None,
                    stale_after_ms: field.stale_after_ms,
                    point_kind: field.point_kind,
                    io_type: field.io_type,
                    engineering_unit: field.engineering_unit.clone(),
                    engineering_unit_id: field.engineering_unit_id,
                    data_type: field.data_type,
                    enum_type: field.enum_type.clone(),
                    struct_type: None,
                    type_definition: None,
                    initial_value: Some(field.initial_value.clone()),
                    access: field.access,
                    read_roles: point.read_roles.clone(),
                    write_roles: point.write_roles.clone(),
                    history: point.history,
                    sample_interval_ms: point.sample_interval_ms,
                    deadband: point.deadband,
                    simulation: None,
                    engineering_range: field.engineering_range,
                    write_limits: field.write_limits,
                    limits: field.limits,
                    struct_fields: None,
                    dtsp: field.dtsp.clone(),
                });
            }
        }

        self.points = expanded;
        Ok(self)
    }

    /// 按配置 ID 或字符串 NodeId 文本（如 `ns=2;s=PidParam`）查找配置内 StructType。
    pub fn struct_type_by_reference(&self, reference: &str) -> Option<&StructTypeConfig> {
        self.struct_types
            .iter()
            .find(|struct_type| struct_type.id == reference)
            .or_else(|| {
                node_id_string_identifier(reference).and_then(|identifier| {
                    self.struct_types
                        .iter()
                        .find(|struct_type| struct_type.id == identifier)
                })
            })
    }

    /// 按配置 ID 或字符串 NodeId 文本（如 `ns=2;s=DeviceType`）查找配置内 ObjectType。
    pub fn object_type_by_reference(&self, reference: &str) -> Option<&ObjectTypeConfig> {
        self.object_types
            .iter()
            .find(|object_type| object_type.id == reference)
            .or_else(|| {
                node_id_string_identifier(reference).and_then(|identifier| {
                    self.object_types
                        .iter()
                        .find(|object_type| object_type.id == identifier)
                })
            })
    }

    /// 按配置 ID 或字符串 NodeId 文本（如 `ns=2;s=ProcessAlarm`）查找配置内 EventType。
    pub fn event_type_by_reference(&self, reference: &str) -> Option<&EventTypeConfig> {
        crate::events::event_type_by_reference(&self.event_types, reference)
    }

    /// 按配置 ID 或字符串 NodeId 文本（如 `ns=2;s=TemperatureType`）查找配置内 VariableType。
    pub fn variable_type_by_reference(&self, reference: &str) -> Option<&VariableTypeConfig> {
        self.variable_types
            .iter()
            .find(|variable_type| variable_type.id == reference)
            .or_else(|| {
                node_id_string_identifier(reference).and_then(|identifier| {
                    self.variable_types
                        .iter()
                        .find(|variable_type| variable_type.id == identifier)
                })
            })
    }

    /// 判断点位显式 `type_definition` 引用配置内 VariableType 时，其 DataType 约束是否接受当前 DataType。
    ///
    /// 未显式引用配置内 VariableType（默认类型或内置 NodeId）时返回 true。
    pub fn point_type_definition_accepts(&self, point: &PointConfig) -> bool {
        let Some(reference) = point.type_definition.as_deref() else {
            return true;
        };
        self.variable_type_by_reference(reference)
            .is_none_or(|variable_type| variable_type.accepts_point(point))
    }

    /// 判断类型引用（配置内类型 ID 或字符串 NodeId 文本）是否经 `super_type` 链指向目标 VariableType。
    pub fn variable_type_reference_contains(&self, reference: Option<&str>, target: &str) -> bool {
        variable_type_chain_contains(&self.variable_types, reference, target)
    }

    /// 判断该 VariableType 当前的 DataType 是否与所有继续引用它的子类型与点位实例兼容。
    pub fn variable_type_dependents_compatible(&self, type_id: &str) -> bool {
        let Some(variable_type) = self.variable_types.iter().find(|item| item.id == type_id) else {
            return false;
        };
        let has_incompatible_subtype = self.variable_types.iter().any(|item| {
            item.id != type_id
                && self.variable_type_reference_contains(item.super_type.as_deref(), type_id)
                && !variable_type.accepts_subtype(item)
        });
        if has_incompatible_subtype {
            return false;
        }
        !self.points.iter().any(|point| {
            self.variable_type_reference_contains(point.type_definition.as_deref(), type_id)
                && !variable_type.accepts_point(point)
        })
    }
}

/// 从字符串 NodeId 文本中提取标识符，例如 `ns=2;s=TemperatureType` → `TemperatureType`。
pub(crate) fn node_id_string_identifier(reference: &str) -> Option<&str> {
    let text = reference.trim();
    let identifier = if let Some(identifier) = text.strip_prefix("s=") {
        identifier
    } else {
        let index = text.find(";s=")?;
        &text[index + 3..]
    };
    (!identifier.is_empty()).then_some(identifier)
}

/// 判断 `start` 沿 `super_type` 链是否包含目标类型；链上每个引用都支持配置内类型 ID 或
/// 字符串 NodeId（按 `s=<id>` 映射回配置内类型），超出类型数量即停止，避免异常环无限循环。
fn variable_type_chain_contains(
    types: &[VariableTypeConfig],
    start: Option<&str>,
    target: &str,
) -> bool {
    let mut current = start;
    let mut depth = 0usize;
    while let Some(reference) = current {
        if reference == target {
            return true;
        }
        depth += 1;
        if depth > types.len() + 1 {
            break;
        }
        let definition = types.iter().find(|item| item.id == reference).or_else(|| {
            node_id_string_identifier(reference)
                .and_then(|identifier| types.iter().find(|item| item.id == identifier))
        });
        current = definition.and_then(|item| item.super_type.as_deref());
    }
    false
}

/// 一个自定义 OPC UA View。
///
/// View 只负责组织地址空间，不是数据源；客户端仍然读取它引用的普通节点。
/// `nodes` 里填对象或点位的配置 ID（如 `Process`、`Pressure`、`Motor.Speed`），
/// 服务端会在 View 节点下添加 `Organizes` 引用。
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ViewConfig {
    pub id: String,
    /// 所属命名空间 URI；缺省取端点主命名空间。
    #[serde(default)]
    pub namespace: Option<String>,
    /// View 的 BrowseName；缺省回退 `id`。
    #[serde(default)]
    pub browse_name: Option<String>,
    pub display_name: String,
    #[serde(default)]
    pub description: Option<String>,
    /// View 包含的对象/点位配置 ID；至少一个。
    #[serde(default)]
    pub nodes: Vec<String>,
}

impl ViewConfig {
    /// BrowseName 缺省回退 ID。
    pub fn browse_name(&self) -> &str {
        self.browse_name.as_deref().unwrap_or(&self.id)
    }
}

fn default_history_enabled() -> bool {
    true
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ObjectConfig {
    pub id: String,
    /// 所属命名空间 URI；缺省取端点主命名空间。
    #[serde(default)]
    pub namespace: Option<String>,
    /// 父对象 ID；缺省时挂在标准 ObjectsFolder 下。
    #[serde(default)]
    pub parent: Option<String>,
    /// 类型定义 NodeId（如 `i=58`、`ns=1;i=1000`）；缺省 `BaseObjectType`（i=58）。
    ///
    /// 指向自定义 ObjectType 时，客户端可据类型识别对象语义；类型节点需已存在于地址空间。
    #[serde(default)]
    pub type_definition: Option<String>,
    pub browse_name: String,
    pub display_name: String,
    /// 中文/现场描述，作为 UA 属性 `Description` 暴露。
    #[serde(default)]
    pub description: Option<String>,
}

/// 未在点位、数据源或全局配置中指定时的默认陈旧阈值（毫秒），与 `FreshnessPolicy::DEFAULT` 一致。
pub const DEFAULT_STALE_AFTER_MS: u64 = 10_000;

/// 点位/数据源级 `stale_after_ms` 允许的最大值（7 天），用于拦住明显错误的超大配置。
pub const MAX_STALE_AFTER_MS: u64 = 7 * 24 * 60 * 60 * 1000;

#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PointConfig {
    pub id: String,
    /// 所属命名空间 URI；缺省取端点主命名空间。
    #[serde(default)]
    pub namespace: Option<String>,
    pub parent: String,
    pub browse_name: String,
    pub display_name: String,
    /// 点位描述（中文），作为 UA 属性 `Description` 暴露；缺省回退 `display_name`。
    #[serde(default)]
    pub description: Option<String>,
    /// 点位用途分类；缺省 `telemetry`。
    #[serde(default)]
    pub point_kind: PointKind,
    /// 工业信号类型（AI/AO/DI/DO）；可选，与 `point_kind` 正交，缺省不配置。
    #[serde(default)]
    pub io_type: Option<PointIoType>,
    /// 工程单位（如 `°C`、`bar`、`m³/h`），作为 UA 属性 `EngineeringUnits` 暴露。
    #[serde(default)]
    pub engineering_unit: Option<String>,
    /// 工程单位的 UNECE 码（如 `°C` = 4408652）；缺省为 0（未指定码，只显示单位名称）。
    ///
    /// 必须与 `engineering_unit` 同时配置。
    #[serde(default)]
    pub engineering_unit_id: Option<i32>,
    pub data_type: PointDataType,
    /// 枚举类型 ID；仅 `data_type = "enum"` 时必填。
    #[serde(default)]
    pub enum_type: Option<String>,
    /// 结构体类型 ID；仅 `data_type = "structure"` 时必填。
    #[serde(default)]
    pub struct_type: Option<String>,
    /// 变量类型：NodeId 文本（如 `i=2368`）或配置的 `[[variable_types]]` 的 `id`；
    /// 缺省按数据类型选择（数值标量 + 工程量程/旧 limits 用 AnalogItemType，其余 BaseDataVariableType）。
    #[serde(default)]
    pub type_definition: Option<String>,
    /// 标量/数组的初始值；`data_type = "struct"` 时不使用（值在字段里给出）。
    #[serde(default)]
    pub initial_value: Option<toml::Value>,
    pub access: PointAccess,
    /// 允许读取该点位的角色；缺省表示所有已登录用户可读。
    #[serde(default)]
    pub read_roles: Option<Vec<String>>,
    /// 允许写入该点位的角色；缺省表示所有已登录用户可写（仍受 access=read_only 限制）。
    #[serde(default)]
    pub write_roles: Option<Vec<String>>,
    /// 是否记录该点位的历史；缺省 `true`，全局 `[history].enabled` 关闭时仍不记录。
    #[serde(default = "default_history_enabled")]
    pub history: bool,
    /// 该点位的历史采样最小间隔（毫秒）；缺省继承 `[history].sample_interval_ms`。
    #[serde(default)]
    pub sample_interval_ms: Option<u64>,
    /// 该点位的历史绝对死区；仅数值型标量生效，缺省不启用。
    #[serde(default)]
    pub deadband: Option<f64>,
    /// 陈旧阈值（毫秒）；优先级：点位配置 > 数据源块 > 全局 `reliability.stale_after_ms` > 默认值。
    #[serde(default)]
    pub stale_after_ms: Option<u64>,
    pub simulation: Option<SimulationConfig>,
    /// 工程量程（EU Range）：仅数值标量有效，映射为 OPC UA `EURange`；不参与写入校验。
    #[serde(default)]
    pub engineering_range: Option<EngineeringRange>,
    /// 外部允许写入的数值范围：仅数值标量有效；缺省回退旧 `limits` 与 simulation 区间（兼容旧配置）。
    #[serde(default)]
    pub write_limits: Option<WriteLimits>,
    /// 旧版工艺限值（已弃用，保留兼容加载）：同时映射为 `engineering_range` 与 `write_limits`。
    ///
    /// 不能与 `engineering_range` / `write_limits` 同时配置；建议迁移到两个新字段。
    #[serde(default)]
    pub limits: Option<LimitsConfig>,
    /// 结构体字段；仅 `data_type = "struct"` 时使用，加载时展开为「对象 + 子点位」。
    #[serde(default, rename = "struct")]
    pub struct_fields: Option<StructConfig>,
    /// Modbus 侧地址映射；缺省表示该点位不参与 Modbus 采集。
    #[serde(default)]
    pub modbus: Option<ModbusAddressConfig>,
    /// DTSP 数据源映射；缺省表示该点位不由 DTSP 适配器供值。
    #[serde(default)]
    pub dtsp: Option<DtspPointConfig>,
}

impl PointConfig {
    /// 点位内嵌数据源块的陈旧阈值；多个数据源块同时配置时按 `dtsp > modbus > simulation` 取值。
    pub fn source_stale_after_ms(&self) -> Option<u64> {
        self.dtsp
            .as_ref()
            .and_then(|source| source.stale_after_ms)
            .or_else(|| {
                self.modbus
                    .as_ref()
                    .and_then(|source| source.stale_after_ms)
            })
            .or_else(|| {
                self.simulation
                    .as_ref()
                    .and_then(|source| source.stale_after_ms)
            })
    }

    /// 解析最终陈旧阈值（毫秒）：点位配置 > 数据源配置 > 全局配置 > 默认 10 秒。
    pub fn resolve_stale_after_ms(&self, global_stale_after_ms: Option<u64>) -> u64 {
        self.stale_after_ms
            .or_else(|| self.source_stale_after_ms())
            .or(global_stale_after_ms)
            .unwrap_or(DEFAULT_STALE_AFTER_MS)
    }

    /// 点位允许具备的访问能力（`access` 的领域表达）。
    #[must_use]
    pub const fn access_level(&self) -> AccessLevel {
        AccessLevel::from_point_access(self.access)
    }

    /// 工程单位领域类型：显示名称 + 可选 UNECE 编码（未配置 `engineering_unit_id` 时编码为 0）。
    #[must_use]
    pub fn engineering_unit_domain(&self) -> Option<EngineeringUnit> {
        self.engineering_unit
            .as_deref()
            .map(|name| EngineeringUnit::new(name, self.engineering_unit_id.unwrap_or(0)))
    }

    /// 生效的工程量程：显式 `engineering_range` 优先，其次旧 `limits`（同时映射为量程）。
    #[must_use]
    pub fn effective_engineering_range(&self) -> Option<EngineeringRange> {
        self.engineering_range
            .or_else(|| self.limits.map(LimitsConfig::as_engineering_range))
    }

    /// 生效的外部写入限制：显式 `write_limits` > 旧 `limits` > simulation 的 min/max（兼容旧配置）。
    #[must_use]
    pub fn effective_write_limits(&self) -> Option<WriteLimits> {
        self.write_limits
            .or_else(|| self.limits.map(LimitsConfig::as_write_limits))
            .or_else(|| {
                self.simulation
                    .as_ref()
                    .map(|simulation| WriteLimits::new(simulation.min, simulation.max))
            })
    }

    /// 是否使用了已弃用的旧 `[points.limits]` 配置。
    #[must_use]
    pub const fn uses_legacy_limits(&self) -> bool {
        self.limits.is_some()
    }
}

/// DTSP 数据源侧点位映射。
///
/// `id` 是 DTSP 数据模型里的稳定唯一标识，适配器只把它当作不透明字符串精确匹配，
/// 不解析内部格式；同一份配置内不得重复。
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DtspPointConfig {
    pub id: String,
    /// 数据源级陈旧阈值（毫秒）；点位顶层 `stale_after_ms` 优先。
    #[serde(default)]
    pub stale_after_ms: Option<u64>,
}

/// 点位在 Modbus 侧的地址映射。
///
/// 地址一律「0 起算」：现场手册写的 40001 对应 `address = 0`（holding 区第一点），
/// 混用 1 起算/4xxxx 编号是最常见的错值来源，所以配置里不提供任何自动偏移。
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ModbusAddressConfig {
    /// 从站地址；缺省用连接上的 `unit_id`。
    #[serde(default)]
    pub unit_id: Option<u8>,
    /// 寄存器区；缺省 `holding`。
    #[serde(default)]
    pub register: ModbusRegister,
    /// 起始地址（0 起算）。
    pub address: u16,
    /// 原始编码；缺省按点位 `data_type` 推断。
    #[serde(default)]
    pub raw: Option<ModbusRawType>,
    /// 工程值 = 原始值 × scale + offset；缺省 1 / 0。
    #[serde(default)]
    pub scale: Option<f64>,
    #[serde(default)]
    pub offset: Option<f64>,
    /// 32 位跨两个寄存器时的高低位顺序；缺省 `big`。
    #[serde(default)]
    pub word_order: WordOrder,
    /// 数据源级陈旧阈值（毫秒）；点位顶层 `stale_after_ms` 优先。
    #[serde(default)]
    pub stale_after_ms: Option<u64>,
}

/// Modbus 寄存器区。
#[derive(Debug, Clone, Copy, Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ModbusRegister {
    Coil,
    Discrete,
    #[default]
    Holding,
    Input,
}

impl ModbusRegister {
    pub fn is_bit(self) -> bool {
        matches!(self, Self::Coil | Self::Discrete)
    }
}

/// 寄存器原始编码。
#[derive(Debug, Clone, Copy, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ModbusRawType {
    U16,
    I16,
    U32,
    I32,
    F32,
    /// 仅位区（coil / discrete）可用。
    Bool,
}

impl ModbusRawType {
    /// 占用多少个 16 位寄存器（位区恒为 1）。
    pub const fn register_count(self) -> u16 {
        match self {
            Self::U16 | Self::I16 | Self::Bool => 1,
            Self::U32 | Self::I32 | Self::F32 => 2,
        }
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::U16 => "u16",
            Self::I16 => "i16",
            Self::U32 => "u32",
            Self::I32 => "i32",
            Self::F32 => "f32",
            Self::Bool => "bool",
        }
    }
}

/// 32 位值跨两个寄存器时的拼接顺序。
#[derive(Debug, Clone, Copy, Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum WordOrder {
    /// 高字在前（多数 PLC 的默认）。
    #[default]
    Big,
    /// 低字在前（部分仪表/老设备）。
    Little,
}

/// 结构体点位定义：本身不承载值，展开成 OPC UA 的「Object + HasComponent 子变量」。
///
/// 这是 OPC UA 里表达复合数据的常规做法之一；真正的 Structure DataType 需要自定义
/// DataType 节点与 ExtensionObject 编码，由 `async-opcua` 协议类型与适配层负责。
#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StructConfig {
    #[serde(default)]
    pub fields: Vec<StructFieldConfig>,
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StructFieldConfig {
    /// 字段标识；展开后的点位 ID 为 `<结构体 id>.<字段 id>`。
    pub id: String,
    #[serde(default)]
    pub browse_name: Option<String>,
    #[serde(default)]
    pub display_name: Option<String>,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default)]
    pub point_kind: PointKind,
    #[serde(default)]
    pub io_type: Option<PointIoType>,
    #[serde(default)]
    pub engineering_unit: Option<String>,
    /// 工程单位的 UNECE 码；必须与 `engineering_unit` 同时配置。
    #[serde(default)]
    pub engineering_unit_id: Option<i32>,
    pub data_type: PointDataType,
    /// 枚举类型 ID；仅 `data_type = "enum"` 时必填。
    #[serde(default)]
    pub enum_type: Option<String>,
    pub initial_value: toml::Value,
    pub access: PointAccess,
    /// 工程量程（EU Range）；仅数值标量字段有效。
    #[serde(default)]
    pub engineering_range: Option<EngineeringRange>,
    /// 外部写入限制；仅数值标量字段有效。
    #[serde(default)]
    pub write_limits: Option<WriteLimits>,
    /// 旧版工艺限值（已弃用，保留兼容加载）：同时映射为量程与写入限制。
    #[serde(default)]
    pub limits: Option<LimitsConfig>,
    /// 该字段展开点位的陈旧阈值（毫秒）；优先级与顶层点位配置一致。
    #[serde(default)]
    pub stale_after_ms: Option<u64>,
    /// DTSP 数据源映射；`data_type = "struct"` 的字段展开后成为独立子点位映射。
    #[serde(default)]
    pub dtsp: Option<DtspPointConfig>,
}

impl StructFieldConfig {
    /// 生效的工程量程（显式 `engineering_range` 优先，其次旧 `limits`）。
    #[must_use]
    pub fn effective_engineering_range(&self) -> Option<EngineeringRange> {
        self.engineering_range
            .or_else(|| self.limits.map(LimitsConfig::as_engineering_range))
    }

    /// 生效的写入限制（显式 `write_limits` 优先，其次旧 `limits`）。
    #[must_use]
    pub fn effective_write_limits(&self) -> Option<WriteLimits> {
        self.write_limits
            .or_else(|| self.limits.map(LimitsConfig::as_write_limits))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PointDataType {
    Boolean,
    Int32,
    Int64,
    Double,
    String,
    /// Double 数组，`initial_value = [1.0, 2.0]`。
    DoubleArray,
    /// Int32 数组，`initial_value = [1, 2]`。
    Int32Array,
    /// 结构体：加载时展开为对象与子点位，不产生单值节点。
    Struct,
    /// 配置级枚举：值按 Int32 存储，地址空间 DataType 指向自定义 Enumeration 节点。
    Enum,
    /// 配置级 Structure DataType：整值读写，值存 `StructureValue`。
    Structure,
}

impl PointDataType {
    /// UA 的 ValueRank：标量 -1，数组 1。结构体不注册变量节点，返回 None。
    pub const fn value_rank(self) -> Option<i32> {
        match self {
            Self::Struct => None,
            Self::DoubleArray | Self::Int32Array => Some(1),
            _ => Some(-1),
        }
    }

    /// 是否为受写入限制/工程量程约束的数值标量类型（Double / Int32 / Int64）。
    pub const fn is_numeric_scalar(self) -> bool {
        matches!(self, Self::Double | Self::Int32 | Self::Int64)
    }

    /// 配置文本名（snake_case），用于日志与错误信息。
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Boolean => "boolean",
            Self::Int32 => "int32",
            Self::Int64 => "int64",
            Self::Double => "double",
            Self::String => "string",
            Self::DoubleArray => "double_array",
            Self::Int32Array => "int32_array",
            Self::Struct => "struct",
            Self::Enum => "enum",
            Self::Structure => "structure",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PointAccess {
    ReadOnly,
    ReadWrite,
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SimulationConfig {
    pub enabled: bool,
    pub interval_ms: u64,
    pub mode: SimulationMode,
    pub step: f64,
    pub min: f64,
    pub max: f64,
    /// 数据源级陈旧阈值（毫秒）；点位顶层 `stale_after_ms` 优先。
    #[serde(default)]
    pub stale_after_ms: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SimulationMode {
    Increment,
}

/// 旧版工艺限值（已弃用）：兼容旧配置加载。
///
/// 旧语义同时承担“工程量程（EURange）”与“外部写入校验”两项职责；新配置请改用
/// `[points.engineering_range]` 与 `[points.write_limits]`。旧 `limits` 按
/// **同时映射为工程量程与写入限制**迁移，语义不变。
#[derive(Debug, Clone, Copy, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LimitsConfig {
    pub min: f64,
    pub max: f64,
}

impl LimitsConfig {
    /// 旧 limits 映射出的工程量程。
    #[must_use]
    pub const fn as_engineering_range(self) -> crate::domain::EngineeringRange {
        crate::domain::EngineeringRange::new(self.min, self.max)
    }

    /// 旧 limits 映射出的写入限制。
    #[must_use]
    pub const fn as_write_limits(self) -> crate::domain::WriteLimits {
        crate::domain::WriteLimits::new(self.min, self.max)
    }
}
