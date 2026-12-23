pub(crate) mod authorization;
pub mod client;
pub mod common;
pub(crate) mod data_source;
pub mod lds;
pub mod managed;
pub mod mdns;

/// 点位元数据属性：`Description` / `EngineeringUnits` / `PointKind` / `IoType`，以及模拟量的 `EURange`。
///
/// open62541 0.12 的 Rust 封装没有暴露 Description 属性的写入入口，
/// 因此这些元数据属性统一用标准 `HasProperty` 子节点承载（属性值可读、可被 UaExpert 展示）。
/// `EURange` 是 `AnalogItemType` 的必选组件，值类型为 UA `Range` 结构。
pub const PROPERTY_DESCRIPTION: &str = "Description";
pub const PROPERTY_ENGINEERING_UNITS: &str = "EngineeringUnits";
pub const PROPERTY_POINT_KIND: &str = "PointKind";
/// 工业信号类型属性（`AI` / `AO` / `DI` / `DO`）；仅在点位配置了 `io_type` 时创建。
pub const PROPERTY_IO_TYPE: &str = "IoType";
pub const PROPERTY_EURANGE: &str = "EURange";

/// UNECE CEFACT 单位码命名空间：`EUInformation.namespaceUri` 使用该 URI（`unitId > 0` 时）。
pub const ENGINEERING_UNIT_NAMESPACE_URI: &str = "http://www.opcfoundation.org/UA/units/un/cefact";
pub mod node_mapping;
mod rejected;
pub mod server;
pub use client::run_client;

/// OPC UA 标准地址空间：`Server/NamespaceArray`（`ns=0;i=2255`）。
/// 仅用于把命名空间 URI 解析为命名空间索引。
pub const NAMESPACE_ARRAY_NODE_ID: u32 = 2255;

/// OPC UA 标准地址空间：`Server/ServerStatus/State`（`ns=0;i=2259`）。
/// 用作连接与心跳的活性探测；`NamespaceArray` 仍按标准用于命名空间解析。
pub const SERVER_STATUS_STATE_NODE_ID: u32 = 2259;

/// 端点发现配置随协议层导出，上层不必直接依赖 `comm-config`。
pub use comm_config::{DiscoveryConfig, DiscoveryScanConfig, MdnsConfig};
pub use server::{
    CollectorHandle, CollectorSource, CollectorStats, LdsServer, PointUpdateSink, PointValueSource,
    PointValueUpdate, SourceRuntimeContext, run_server_with_source,
};
pub mod reliability;
pub mod security;

/// 服务端诊断节点所在的对象；该子树不进入业务点位发现/订阅。
pub const DIAGNOSTICS_OBJECT_ID: &str = "server_diagnostics";

/// 服务端维护的「当前会话数」变量节点（命名空间内的字符串 NodeId）。
/// Server 每秒更新一次，TUI/诊断客户端可读取；数值包含监控客户端自身的会话。
pub const SESSION_COUNT_NODE_ID: &str = "server_session_count";

/// 服务端运行秒数（UInt64）。
pub const UPTIME_NODE_ID: &str = "server_uptime_seconds";

/// 服务端业务点位数量（UInt32，不含诊断节点）。
pub const POINT_COUNT_NODE_ID: &str = "server_point_count";

/// 数据源（模拟或正式采集）成功更新 PointStore 的累计次数（UInt64）。
pub const SIMULATION_UPDATES_NODE_ID: &str = "server_simulation_updates";

/// 外部写入成功次数（UInt64）。
pub const EXTERNAL_WRITES_NODE_ID: &str = "server_external_writes";

/// 外部写入被拒绝次数（UInt64，权限/范围/类型等错误）。
pub const WRITE_REJECTS_NODE_ID: &str = "server_write_rejects";
/// 成功执行的方法回调总数（跨连接累计）。
pub const METHOD_CALLS_NODE_ID: &str = "server_method_calls";
/// 被拒绝的方法回调总数（参数错误、权限/可写性/limits 校验失败等）。
pub const METHOD_REJECTS_NODE_ID: &str = "server_method_rejects";
/// 服务端成功触发的 OPC UA 事件总数。
pub const EVENT_TRIGGERS_NODE_ID: &str = "server_event_triggers";
