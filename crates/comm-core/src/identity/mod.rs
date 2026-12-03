//! 身份模块：内部点位与外部系统节点的身份表达。
//!
//! [`external`]：远程系统节点身份（endpoint + namespace URI + identifier）与本地点位映射。

pub mod external;
mod registry;

pub use external::{ExternalIdentity, RemotePointMapping};
pub use registry::PointRegistry;
