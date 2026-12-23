//! 统一异步生命周期管理：任务、连接状态机、订阅映射。

pub mod connection_manager;
pub mod subscription_manager;
pub mod task_manager;

pub use connection_manager::{ConnectionManager, ReconnectGuard};
pub use subscription_manager::{
    MonitoredItemKey, SubscriptionEvent, SubscriptionManager, SubscriptionRegistration,
};
pub use task_manager::{TaskManager, TaskOutcome, TaskShutdownReport};
