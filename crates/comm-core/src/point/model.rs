//! 点位模型：身份、值、质量、元数据。
//!
//! 与协议无关——`comm-core` 不感知任何具体通信协议库的存在。

use comm_points::{AccessLevel, EngineeringRange, EngineeringUnit, WriteLimits};
use serde::{Deserialize, Serialize};
use std::time::{Instant, SystemTime};

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", content = "value", rename_all = "snake_case")]
pub enum PointValue {
    Boolean(bool),
    Int32(i32),
    Int64(i64),
    Double(f64),
    String(String),
    /// Double 数组；对应 UA 的 ValueRank = 1 变量。
    DoubleArray(Vec<f64>),
    /// Int32 数组；对应 UA 的 ValueRank = 1 变量。
    Int32Array(Vec<i32>),
    /// 自定义 Structure DataType 的整值（支持标量、枚举与嵌套结构字段）。
    Structure(StructureValue),
}

/// 结构体字段值：内置标量/数组、枚举（以 Int32 存储）或嵌套结构。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", content = "value", rename_all = "snake_case")]
pub enum StructureFieldValue {
    Boolean(bool),
    Int32(i32),
    Int64(i64),
    Double(f64),
    String(String),
    /// Double 数组字段（ValueRank = 1）。
    DoubleArray(Vec<f64>),
    /// Int32 数组字段（ValueRank = 1）。
    Int32Array(Vec<i32>),
    Structure(Box<StructureValue>),
    /// 嵌套结构一维数组字段（ValueRank = 1）。
    StructureArray(Vec<StructureValue>),
    /// 可选字段未提供（OPC UA 可选字段掩码未置位，JSON 表示为 `null`）。
    Null,
}

/// 结构体字段（名字 + 值），顺序与类型定义一致。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct StructureField {
    pub name: String,
    pub value: StructureFieldValue,
}

/// 结构体整值。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct StructureValue {
    pub fields: Vec<StructureField>,
}

impl StructureValue {
    /// 按字段名取值；不存在返回 `None`。
    #[must_use]
    pub fn field(&self, name: &str) -> Option<&StructureFieldValue> {
        self.fields
            .iter()
            .find(|field| field.name == name)
            .map(|field| &field.value)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PointQuality {
    Good,
    Uncertain,
    Bad,
}

#[derive(Debug, Clone)]
pub struct PointState {
    pub id: String,
    pub value: PointValue,
    pub quality: PointQuality,
    /// 有效源时间：优先设备采样时间，缺失时为本地接收墙钟；对外映射为 OPC UA SourceTimestamp。
    pub timestamp: SystemTime,
    /// 本进程收到该样本的单调时钟时刻；陈旧判定只用它，不受设备时钟漂移/回拨影响。
    pub received_at_mono: Instant,
    /// 本进程收到该样本的墙钟时刻；用于展示/审计及源时间缺失时的回退。
    pub received_at_wall: SystemTime,
    pub revision: u64,
}

/// 点位运行时元数据（协议无关）。
///
/// - `access`：点位允许具备的访问能力（由配置 `access` 决定，对应 UA `AccessLevel`）；
///   当前用户的有效访问能力由授权层按角色裁剪（`UserAccessLevel`），不存放在这里。
/// - `engineering_unit` / `engineering_range`：工程元数据，仅用于展示与协议映射，
///   不参与写入校验；`engineering_range` 对应 UA `EURange`。
/// - `write_limits`：外部允许写入的数值范围，仅约束数值标量（Double/Int32/Int64），
///   与工程量程分离。
#[derive(Debug, Clone, Default, PartialEq)]
pub struct PointMetadata {
    pub access: AccessLevel,
    pub engineering_unit: Option<EngineeringUnit>,
    pub engineering_range: Option<EngineeringRange>,
    pub write_limits: Option<WriteLimits>,
}

impl PointMetadata {
    /// 点位是否允许外部写入（访问能力包含写位）。
    #[must_use]
    pub const fn is_writable(&self) -> bool {
        self.access.can_write()
    }
}
