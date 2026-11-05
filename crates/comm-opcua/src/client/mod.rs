//! OPC UA 客户端：连接、发现、读写、订阅与生命周期。
//!
//! - [`connection`]：建连与命名空间解析
//! - [`attributes`]：节点属性读取
//! - [`browse`]：地址空间浏览与点位发现
//! - [`read`] / [`write`]：单点与批量读写
//! - [`subscription`]：订阅与监控项
//! - [`run`]：`run_client` 完整生命周期
//!
//! 对外统一从本模块取子模块或 re-export 的类型/函数；`crate::client_api` 是兼容薄壳。

pub mod attributes;
pub mod browse;
pub mod connection;
pub mod read;
pub mod run;
pub mod subscription;
pub mod write;

pub use attributes::{read_access_level, read_data_type, read_user_access_level, read_value_rank};
pub use browse::{BrowseNode, browse_objects, browse_tree};
pub use connection::{connect_checked, resolve_namespace};
pub use read::{BatchReadItem, read_typed_value, read_values};
pub use run::run_client;
pub use subscription::{PointUpdate, SubscriptionOptions, SubscriptionSession};
pub use write::{BatchWriteItem, write_typed_value, write_values};
