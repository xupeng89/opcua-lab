//! `comm-core`：统一通信数据模型。
//!
//! 与协议无关：不依赖具体协议库，也不依赖任何配置格式。
//!
//! - [`point`]：点位身份、值、质量、新鲜度、元数据
//! - [`event`]：点位变化事件
//! - [`store`]：内存点位存储
//! - [`identity`]：外部系统节点身份与本地点位映射
//! - [`error`]：点位错误
//!
//! 顶层 re-export 与目录拆分前完全一致，`comm_core::{PointStore, PointState, ...}` 可直接使用。

pub mod comm;
pub mod error;
pub mod event;
pub mod identity;
pub mod log;
pub mod point;
pub mod store;

pub use comm::{
    CommunicationEvent, ConnectionState, ConnectionStatus, DataSource, DataSourceError,
    HealthStatus, PointTimestamp, unix_millis,
};
pub use error::PointError;
pub use event::{PointEvent, RuntimeEvent};
pub use identity::{ExternalIdentity, PointRegistry, RemotePointMapping};
pub use point::{
    AccessLevel, DataFreshness, ENGINEERING_UNIT_NAMESPACE_URI, EngineeringRange, EngineeringUnit,
    FreshnessPolicy, PointMetadata, PointQuality, PointState, PointValue, StructureField,
    StructureFieldValue, StructureValue, UserAccessLevel, WriteLimits,
};
pub mod source;
pub mod write_back;
pub use source::{
    CollectorHandle, CollectorSource, CollectorStats, MultiSource, PointUpdateSink,
    PointValueSource, PointValueUpdate, SourceRuntimeContext,
};
pub use store::PointStore;
pub use write_back::{PointWriteRequest, WriteBackQueue};
