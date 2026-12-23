//! OPC UA 客户端：连接、发现、读写、订阅与生命周期。
//!
//! - [`connection`]：建连与命名空间解析
//! - [`discovery`]：端点发现与选择
//! - [`scan`]：局域网探测发现（按网段探端口 + GetEndpoints）
//! - [`attributes`]：节点属性读取
//! - [`browse`]：地址空间浏览与点位发现
//! - [`call`]：Methods 调用、超时与错误码归类
//! - [`read`] / [`write`]：单点与批量读写、写入失败分类
//! - [`write_queue`]：可安全重放的写入队列（重连后补发）
//! - [`subscription`]：订阅与监控项
//! - [`run`]：`run_client` 完整生命周期
//!
//! 对外统一从本模块取子模块或 re-export 的类型/函数。

pub mod attributes;
pub mod browse;
pub mod call;
pub mod connection;
pub mod diagnostics;
pub mod discovery;
pub mod events;
mod handle;
pub mod history;
pub mod namespace;
mod node_ref;
pub mod read;
pub mod run;
pub mod scan;
mod structure;
pub use structure::{
    prepare_struct_field_write, read_struct_field, struct_field_display_from_json,
};
pub mod subscription;
pub mod write;
pub mod write_queue;

pub use crate::common::conversion::{
    data_type_name, parse_write_variant, status_to_quality, variant_to_string,
};
pub use attributes::{
    EnumValue, PointMetadata, StructFieldKind, StructFieldMeta, StructSchema, read_access_level,
    read_data_type, read_enum_values, read_point_metadata, read_point_metadata_with_data_type,
    read_struct_schema, read_user_access_level, read_value_rank,
};
pub use browse::{
    BrowseNode, MAX_BROWSE_DEPTH, NodeClass, browse_objects, browse_objects_scoped, browse_tree,
    browse_tree_scoped,
};
pub use call::{
    DEFAULT_CALL_TIMEOUT, MethodArgument, MethodCallError, MethodCallFailure, MethodOutputs,
    MethodValues, call_method, call_method_with_default_timeout, parse_method_arguments,
    read_method_arguments,
};
pub use connection::{
    connect_checked, connect_sync, connect_with_discovery, resolve_namespace, resolve_namespaces,
};
pub use diagnostics::{
    ActionAvailability, DiagnosticError, MonitoredItemActionAvailability, MonitoredItemSnapshot,
    MonitoringModeState, ServerMetrics, SubscriptionCapabilities, SubscriptionCommand,
    SubscriptionDiagnosticsSnapshot, SubscriptionLifecycleState, SubscriptionSnapshot,
    SubscriptionTotals, read_server_metrics, snapshot_clock, status_code_is_bad,
};
pub use discovery::{
    EndpointInfo, EndpointPreference, ResolvedEndpoint, discover_endpoints,
    fetch_server_certificate, resolve_endpoint, select_endpoint,
};
pub use events::{
    EventNotification, EventOptions, EventSession, discover_event_sources,
    event_filter_with_min_severity,
};
pub use handle::ClientHandle;
pub use history::{
    AggregateOptions, HistoryUpdateMode, ModifiedHistoryEntry, ModifiedHistoryUpdateType,
    delete_event_history, delete_raw_modified_history, event_history_filter,
    event_history_filter_with_fields, read_at_time_history, read_at_time_history_with_bounds,
    read_event_history, read_event_history_with_fields, read_event_history_with_filter,
    read_event_history_with_filter_and_fields, read_modified_history,
    read_modified_history_entries, read_processed_average_history, read_processed_history,
    read_processed_history_with_options, read_raw_history, update_history_data,
};
pub use namespace::{NamespaceBinding, NamespaceScope, strip_namespace_prefix};
pub use node_ref::NodeRef;
pub use read::{
    BatchReadItem, read_typed_value, read_typed_value_with_schema, read_values,
    read_values_with_schemas,
};
pub use run::run_client;
pub use scan::{DiscoveredServer, ScanReport, scan_lan, scan_target_cidr};
pub use subscription::{
    PointUpdate, SubscriptionCleanupReport, SubscriptionOptions, SubscriptionSession,
    SubscriptionStatsSnapshot, TransferResult, transfer_subscriptions, unavailable_updates,
};
pub use write::{
    BatchWriteItem, PreparedWrite, WriteFailureKind, classify_write_error, prepare_typed_write,
    write_failure_kind, write_prepared, write_typed_value, write_values,
};
pub use write_queue::{
    DEFAULT_WRITE_QUEUE_CAPACITY, DEFAULT_WRITE_QUEUE_MAX_AGE, NodeIdentifierType, QueuedWrite,
    ReplayPolicy, ServerIdentity, WriteQueue, WriteQueueOutcome, WriteQueueState, WriteTarget,
    flush_one, resolve_replay_target,
};
