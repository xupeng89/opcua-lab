//! 点位模块入口。
//!
//! 公开 API 与拆分前一致：`comm_core::point::{PointValue, PointQuality, PointState, PointMetadata}`。
//! 事件类型已移入 [`crate::event`]，此处保留 re-export 以兼容旧路径
//! `comm_core::point::{PointEvent, RuntimeEvent}`。

mod freshness;
mod model;

pub use freshness::{DataFreshness, FreshnessPolicy};
pub use model::{
    PointMetadata, PointQuality, PointState, PointValue, StructureField, StructureFieldValue,
    StructureValue,
};

pub use crate::event::{PointEvent, RuntimeEvent};
