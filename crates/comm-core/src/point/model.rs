//! 点位模型：身份、值、质量、元数据。
//!
//! 与协议无关——`comm-core` 不感知 open62541 或任何通信协议的存在。

use serde::{Deserialize, Serialize};
use std::time::SystemTime;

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
    pub timestamp: SystemTime,
    pub revision: u64,
}

#[derive(Debug, Clone)]
pub struct PointMetadata {
    pub writable: bool,
    pub min: Option<f64>,
    pub max: Option<f64>,
}
