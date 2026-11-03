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
pub struct PointEvent {
    pub id: String,
    pub state: PointState,
}

#[derive(Debug, Clone)]
pub enum RuntimeEvent {
    PointChanged(PointEvent),
    Shutdown,
}

#[derive(Debug, Clone)]
pub struct PointMetadata {
    pub writable: bool,
    pub min: Option<f64>,
    pub max: Option<f64>,
}
