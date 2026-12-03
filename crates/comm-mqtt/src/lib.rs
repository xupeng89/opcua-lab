//! MQTT 桥接层：把统一的点位模型接到 MQTT 上。
//!
//! 定位与 `comm-opcua` 平级：协议层只认 [`comm_core::PointStore`]，
//! 业务侧不需要知道数据最终走 OPC UA 还是 MQTT。
//!
//! # 用法
//!
//! ```no_run
//! use comm_mqtt::{MqttConnections, spawn};
//! use comm_core::PointStore;
//! use std::sync::Arc;
//!
//! # async fn demo(store: Arc<PointStore>) -> anyhow::Result<()> {
//! let connections = MqttConnections::load(std::path::Path::new("config/server.toml"))?;
//! for connection in connections.iter() {
//!     let handle = spawn(Arc::clone(&store), connection.clone())?;
//!     println!("{} 已启动: {:?}", handle.connection_id, handle.stats());
//! }
//! # Ok(()) }
//! ```
//!
//! # Topic 约定
//!
//! | 方向 | Topic | Payload |
//! |---|---|---|
//! | 上行 | `<prefix>/points/<point_id>` | `{"value":…,"type":…,"quality":…,"ts_ms":…,"revision":…}` |
//! | 下行 | `<prefix>/set/<point_id>` | `{"value":…}` 或裸值 |
//!
//! `<point_id>` 是点位 ID（如 `Process.Motor.Speed`），不允许含 `/`、`+`、`#`。

pub mod bridge;
pub mod config;
pub mod payload;
pub mod tls;
pub mod topic;

pub use bridge::{BridgeHandle, BridgeStats, StatsSnapshot, spawn};
pub use config::{MqttConnection, MqttConnections};
pub use payload::{decode_value, encode};
pub use topic::TopicMap;
