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

/// 工业点位领域原语由 `comm-points` 统一定义，`comm-core` 重导出供通信适配器使用。
pub use comm_points::{
    AccessLevel, ENGINEERING_UNIT_NAMESPACE_URI, EngineeringRange, EngineeringUnit,
    UserAccessLevel, WriteLimits,
};

pub use crate::event::{PointEvent, RuntimeEvent};
