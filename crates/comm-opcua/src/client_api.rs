//! 兼容层：原 `client_api.rs` 的内容已按职责拆入 [`crate::client`] 与 [`crate::common::conversion`]。
//!
//! 本模块只做 re-export，保证既有 `comm_opcua::client_api::...` 调用路径不变；
//! 新代码请直接从 `comm_opcua::client::*` / `comm_opcua::common::conversion::*` 取用。

pub use crate::client::{
    BatchReadItem, BatchWriteItem, BrowseNode, DEFAULT_CALL_TIMEOUT, DiscoveredServer,
    AggregateOptions, EndpointInfo, EndpointPreference, EventNotification, EventOptions,
    EventSession, HistoryUpdateMode, MAX_BROWSE_DEPTH, MethodArgument, MethodCallError, MethodCallFailure,
    ModifiedHistoryEntry, ModifiedHistoryUpdateType, PointMetadata, PointUpdate, ResolvedEndpoint,
    ScanReport, SubscriptionOptions, SubscriptionSession, SubscriptionSnapshot, TransferResult,
    browse_objects,
    browse_tree, call_method, call_method_with_default_timeout, connect_checked, connect_sync,
    connect_with_discovery, delete_event_history, delete_raw_modified_history,
    discover_endpoints,
    discover_event_sources, event_history_filter, parse_method_arguments, read_access_level,
    read_at_time_history, read_at_time_history_with_bounds, read_data_type, read_event_history,
    read_event_history_with_filter, read_method_arguments,
    read_modified_history,
    read_modified_history_entries, read_point_metadata, read_processed_average_history,
    read_processed_history, read_processed_history_with_options, read_raw_history,
    read_typed_value, read_user_access_level,
    read_value_rank, read_values, resolve_endpoint, resolve_namespace, scan_lan, scan_target_cidr,
    select_endpoint, transfer_subscriptions, unavailable_updates, update_history_data,
    write_typed_value, write_values,
};
pub use crate::common::conversion::{
    data_type_name, parse_write_variant, status_to_quality, variant_to_string,
};
