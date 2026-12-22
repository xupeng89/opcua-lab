//! 点位模型：身份、值、质量、元数据。
//!
//! 与协议无关——`comm-core` 不感知 open62541 或任何通信协议的存在。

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
    /// 自定义 Structure DataType 的整值（v1 仅内置标量字段）。
    Structure(StructureValue),
}

/// 结构体字段的标量值（v1 仅内置标量类型）。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", content = "value", rename_all = "snake_case")]
pub enum StructureFieldValue {
    Boolean(bool),
    Int32(i32),
    Int64(i64),
    Double(f64),
    String(String),
}

/// 结构体字段（名字 + 标量值），顺序与类型定义一致。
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

#[derive(Debug, Clone)]
pub struct PointMetadata {
    pub writable: bool,
    pub min: Option<f64>,
    pub max: Option<f64>,
}
