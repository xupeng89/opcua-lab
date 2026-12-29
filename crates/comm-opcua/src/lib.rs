//! `comm-opcua`：基于 `async-opcua 0.20.1` + Tokio 的 OPC UA 协议适配层。
//!
//! 架构分层：
//! - `runtime`：统一异步生命周期（`TaskManager`、`ConnectionManager`、`SubscriptionManager`）；
//! - `client`：业务层 OPC UA 客户端 facade（不暴露 async-opcua 的 `Session`/`Client`）；
//! - `server`：基于自定义 `NodeManager` 的 OPC UA 服务端（PointStore ↔ AddressSpace）；
//! - `mapping` / `error`：Variant/DataValue/NodeId 映射与错误分类；
//! - `security`：证书、信任目录、安全策略与用户认证；
//! - `managed` / `reliability`：多连接管理、重连策略与心跳语义；
//! - `lds` / `mdns` / `discovery`：发现能力。
//!
//! 约束：`comm-core`、`comm-points`、`comm-mqtt`、`comm-modbus` 不依赖本 crate；
//! TUI 只通过本 crate 的业务 facade 使用功能，不直接接触 async-opcua 类型。

pub mod client;
pub mod discovery_server;
pub mod error;
pub mod lds;
pub mod managed;
pub mod mapping;
pub mod mdns;
pub mod node_mapping;
pub mod reliability;
pub mod runtime;
pub mod security;
pub mod server;
mod structure;

pub use client::POINT_UPDATE_CHANNEL_CAPACITY;
pub use error::{Error, OpcuaError, Result};

/// 协议无关的数据源事件类型由 `comm-core` 提供，经本 crate 重导出供 Server 应用使用。
pub use comm_core::{
    CollectorHandle, CollectorSource, CollectorStats, PointUpdateSink, PointValueSource,
    PointValueUpdate, SourceRuntimeContext,
};
pub use discovery_server::{DiscoveryServer, RegisteredServerEntry};
pub use server::{LdsServer, run_server_with_source, start_server_instance, sync_points_to_store};

pub use comm_config::{DiscoveryConfig, DiscoveryScanConfig, MdnsConfig};

/// 点位元数据属性：`Description` / `EngineeringUnits` / `PointKind` / `IoType` / `StaleAfterMs`，以及 `EURange`。
pub const PROPERTY_DESCRIPTION: &str = "Description";
pub const PROPERTY_ENGINEERING_UNITS: &str = "EngineeringUnits";
pub const PROPERTY_POINT_KIND: &str = "PointKind";
pub const PROPERTY_IO_TYPE: &str = "IoType";
pub const PROPERTY_EURANGE: &str = "EURange";
/// 服务端解析后的逐点有效陈旧阈值（毫秒，`UInt64`）：点位 > 数据源 > 全局 > 默认。
pub const PROPERTY_STALE_AFTER_MS: &str = "StaleAfterMs";

/// UNECE CEFACT 单位码命名空间：`EUInformation.namespaceUri` 使用该 URI。
pub const ENGINEERING_UNIT_NAMESPACE_URI: &str = "http://www.opcfoundation.org/UA/units/un/cefact";

/// OPC UA 标准地址空间：`Server/NamespaceArray`（`ns=0;i=2255`）。
pub const NAMESPACE_ARRAY_NODE_ID: u32 = 2255;
/// `Server/ServerStatus/State`（`ns=0;i=2259`）。
pub const SERVER_STATUS_STATE_NODE_ID: u32 = 2259;

/// 服务端诊断对象与诊断节点标识。
pub const DIAGNOSTICS_OBJECT_ID: &str = "server_diagnostics";
pub const SESSION_COUNT_NODE_ID: &str = "server_session_count";
pub const UPTIME_NODE_ID: &str = "server_uptime_seconds";
pub const POINT_COUNT_NODE_ID: &str = "server_point_count";
pub const SIMULATION_UPDATES_NODE_ID: &str = "server_simulation_updates";
pub const EXTERNAL_WRITES_NODE_ID: &str = "server_external_writes";
pub const WRITE_REJECTS_NODE_ID: &str = "server_write_rejects";
pub const METHOD_CALLS_NODE_ID: &str = "server_method_calls";
pub const METHOD_REJECTS_NODE_ID: &str = "server_method_rejects";
pub const EVENT_TRIGGERS_NODE_ID: &str = "server_event_triggers";
