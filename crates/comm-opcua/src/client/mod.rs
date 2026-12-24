//! OPC UA 客户端：连接、发现、读写、订阅与生命周期（async-opcua + Tokio）。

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
pub mod scan;
pub mod structure;
pub mod subscription;
pub mod write;
pub mod write_queue;

pub use crate::mapping::{
    data_type_name, parse_text_for_data_type, status_to_quality, variant_to_string,
};
pub use attributes::{
    EnumValue, PointMetadata, StructFieldKind, StructFieldMeta, StructSchema, read_access_level,
    read_data_type, read_enum_values, read_historizing, read_point_metadata,
    read_point_metadata_with_data_type, read_struct_schema, read_user_access_level,
    read_value_rank,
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
    connect_checked, connect_with_discovery, resolve_namespace, resolve_namespaces,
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
pub use handle::{AsyncClient, ClientHandle};
pub use history::{
    DEFAULT_HISTORY_MAX_VALUES, HistoryAggregate, HistoryAggregateConfiguration,
    HistoryEventOptions, HistoryModificationInfo, HistoryModifiedPage, HistoryModifiedValue,
    HistoryProcessedOptions, HistoryReadError, HistoryReadOptions, HistoryReadPage,
    HistoryUpdateError, HistoryUpdateOutcome, HistoryValue, clear_modified_history,
    continue_history_modified, continue_history_raw, delete_event_history,
    delete_raw_modified_history, history_source_time, read_event_history,
    read_event_history_with_filter, read_history_at_time, read_history_modified,
    read_history_processed, read_history_raw, update_history_data,
};
pub use namespace::{NamespaceBinding, NamespaceScope, strip_namespace_prefix};
pub use node_ref::NodeRef;
pub use read::{
    BatchReadItem, read_typed_value, read_typed_value_with_schema, read_values,
    read_values_with_schemas,
};
pub use scan::{DiscoveredServer, ScanReport, local_ipv4, scan_lan, scan_target_cidr};
pub use structure::{prepare_struct_field_write, struct_field_display_from_json};
pub use subscription::{
    POINT_UPDATE_CHANNEL_CAPACITY, PointUpdate, SubscriptionCleanupReport, SubscriptionOptions,
    SubscriptionSession, SubscriptionStatsSnapshot, TransferResult, transfer_subscriptions,
    unavailable_updates,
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
