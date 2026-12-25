//! 订阅：监控项创建、数据变化回调与生命周期管理（async-opcua + Tokio）。

use anyhow::{Context, Result};
use comm_config::{SubscriptionConfig, SubscriptionDeadbandType};
use comm_core::PointQuality;
use opcua::client::{MonitoredItem, OnSubscriptionNotification};
use opcua::types::{
    AttributeId, BrowsePath, DataChangeFilter, DataChangeTrigger, DataTypeId, DataValue,
    DeadbandType, ExtensionObject, Identifier, MonitoredItemCreateRequest,
    MonitoredItemModifyRequest, MonitoredItemModifyResult, MonitoringMode, MonitoringParameters,
    Range, ReadValueId, ReferenceTypeId, RelativePath, RelativePathElement, StatusCode,
    TimestampsToReturn, Variant,
};
use std::collections::{BTreeMap, HashMap};
use std::num::NonZeroU32;
use std::sync::{
    Arc, Mutex, MutexGuard, RwLock,
    atomic::{AtomicBool, AtomicU64, Ordering},
};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::sync::{Notify, mpsc};

/// PointUpdate 通道推荐容量（有界队列，满时丢弃并计数）。
pub const POINT_UPDATE_CHANNEL_CAPACITY: usize = 4096;
/// 单个 CreateMonitoredItems 请求的最大监控项数量。
///
/// async-opcua 服务端默认 max_message_size 约 320KB，1 万点位一次创建会超过该上限
/// （`BadRequestTooLarge`）；按 1000 项/请求分片可在默认服务端限制下创建大订阅。
const CREATE_MONITORED_ITEMS_CHUNK_SIZE: usize = 1000;

use crate::client::attributes::StructSchema;
use crate::client::diagnostics::{
    ActionAvailability, DiagnosticError, MonitoredItemActionAvailability, MonitoredItemSnapshot,
    MonitoringModeState, SubscriptionCapabilities, SubscriptionDiagnosticsSnapshot,
    SubscriptionLifecycleState, SubscriptionSnapshot, SubscriptionTotals, monotonic_now_ms,
    wall_clock_rfc3339,
};
use crate::client::handle::ClientHandle;
use crate::client::node_ref::NodeRef;
use crate::mapping::{datetime_to_system_time, status_to_quality, variant_to_string_with_schema};

/// 一条点位更新：由订阅回调产出，经通道交给上层。
#[derive(Debug, Clone)]
pub struct PointUpdate {
    pub point_id: String,
    pub value: Option<String>,
    pub quality: PointQuality,
    pub source_time: Option<SystemTime>,
}

/// 订阅与监控项参数。
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SubscriptionOptions {
    pub publishing_interval: Duration,
    pub sampling_interval: Option<Duration>,
    pub queue_size: u32,
    pub discard_oldest: bool,
    pub lifetime_count: u32,
    pub max_keep_alive_count: NonZeroU32,
    pub deadband: Option<f64>,
    pub deadband_type: SubscriptionDeadbandType,
}

impl Default for SubscriptionOptions {
    fn default() -> Self {
        Self {
            publishing_interval: Duration::from_millis(500),
            sampling_interval: None,
            queue_size: 1,
            discard_oldest: true,
            lifetime_count: 10_000,
            max_keep_alive_count: NonZeroU32::new(10).expect("10 非零"),
            deadband: None,
            deadband_type: SubscriptionDeadbandType::Absolute,
        }
    }
}

impl SubscriptionOptions {
    pub fn from_config(config: Option<&SubscriptionConfig>) -> Result<Self> {
        let Some(config) = config else {
            return Ok(Self::default());
        };
        anyhow::ensure!(
            config.publishing_interval_ms > 0,
            "subscription.publishing_interval_ms 必须大于 0"
        );
        anyhow::ensure!(config.queue_size > 0, "subscription.queue_size 必须大于 0");
        let max_keep_alive_count = NonZeroU32::new(config.max_keep_alive_count)
            .context("subscription.max_keep_alive_count 必须大于 0")?;
        if let Some(deadband) = config.deadband {
            match config.deadband_type {
                SubscriptionDeadbandType::Absolute => anyhow::ensure!(
                    deadband.is_finite() && deadband >= 0.0,
                    "subscription.deadband 必须是 >= 0 的有限数"
                ),
                SubscriptionDeadbandType::Percent => anyhow::ensure!(
                    deadband.is_finite() && (0.0..=100.0).contains(&deadband),
                    "subscription.deadband 在 percent 类型下必须是 0–100 的有限数"
                ),
            }
        }
        Ok(Self {
            publishing_interval: Duration::from_millis(config.publishing_interval_ms),
            sampling_interval: config.sampling_interval_ms.map(Duration::from_millis),
            queue_size: config.queue_size,
            discard_oldest: config.discard_oldest,
            lifetime_count: config.lifetime_count,
            max_keep_alive_count,
            deadband: config.deadband,
            deadband_type: config.deadband_type,
        })
    }
}

#[derive(Debug, Default)]
struct SubscriptionCounters {
    notifications: AtomicU64,
    bad_notifications: AtomicU64,
    last_notification_unix_millis: AtomicU64,
}

impl SubscriptionCounters {
    fn record(&self, quality: PointQuality) {
        self.notifications.fetch_add(1, Ordering::Relaxed);
        if quality == PointQuality::Bad {
            self.bad_notifications.fetch_add(1, Ordering::Relaxed);
        }
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |elapsed| elapsed.as_millis() as u64);
        self.last_notification_unix_millis
            .store(now, Ordering::Relaxed);
    }
}

/// 订阅统计快照。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SubscriptionStatsSnapshot {
    pub monitored_items: usize,
    pub publishing_interval: Duration,
    pub sampling_interval: Option<Duration>,
    pub queue_size: u32,
    pub notifications: u64,
    pub bad_notifications: u64,
    pub last_notification: Option<SystemTime>,
}

#[derive(Debug, Clone)]
struct MonitoredItemRuntime {
    monitored_item_id: u32,
    client_handle: u32,
    node_ref: NodeRef,
    node_id_text: String,
    namespace_uri: Option<String>,
    point_path: Option<String>,
    sampling_interval_ms: u64,
    queue_size: u32,
    discard_oldest: bool,
    filter: ExtensionObject,
    monitoring_mode: MonitoringModeState,
    last_status_code: u32,
    last_status_name: String,
    notification_count: u64,
    last_error: Option<DiagnosticError>,
}

impl MonitoredItemRuntime {
    /// 以当前监控项参数为基础构造 ModifyMonitoredItems 请求，仅替换采样间隔与过滤器。
    fn modify_request(
        &self,
        sampling_interval_ms: u64,
        filter: ExtensionObject,
    ) -> MonitoredItemModifyRequest {
        MonitoredItemModifyRequest {
            monitored_item_id: self.monitored_item_id,
            requested_parameters: MonitoringParameters {
                client_handle: self.client_handle,
                sampling_interval: sampling_interval_ms as f64,
                filter,
                queue_size: self.queue_size,
                discard_oldest: self.discard_oldest,
            },
        }
    }
}

#[derive(Debug)]
struct SubscriptionRuntime {
    subscription_id: u32,
    publishing_interval_ms: u64,
    lifetime_count: Option<u32>,
    max_keep_alive_count: Option<u32>,
    publishing_enabled: bool,
    lifecycle_state: SubscriptionLifecycleState,
    notification_count: u64,
    dropped_notifications: u64,
    last_notification_mono_ms: Option<u64>,
    last_notification_wall_rfc3339: Option<String>,
    last_error: Option<DiagnosticError>,
    items: BTreeMap<u32, MonitoredItemRuntime>,
    session_errors: Vec<DiagnosticError>,
}

fn lock_runtime(runtime: &Mutex<SubscriptionRuntime>) -> MutexGuard<'_, SubscriptionRuntime> {
    runtime
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

fn item_action_availability(
    lifecycle: SubscriptionLifecycleState,
    mode: MonitoringModeState,
) -> MonitoredItemActionAvailability {
    let lifecycle_reason = match lifecycle {
        SubscriptionLifecycleState::Active
        | SubscriptionLifecycleState::Suspended
        | SubscriptionLifecycleState::Reattaching => None,
        SubscriptionLifecycleState::Creating => Some("subscription is not ready"),
        SubscriptionLifecycleState::Closing | SubscriptionLifecycleState::Closed => {
            Some("subscription is closed")
        }
        SubscriptionLifecycleState::Failed => Some("subscription has failed"),
    };
    let toggle_pause = match (lifecycle_reason, mode) {
        (Some(reason), _) => ActionAvailability::disabled(reason),
        (None, MonitoringModeState::Unknown) => {
            ActionAvailability::disabled("monitoring mode unknown")
        }
        (None, _) => ActionAvailability::available(),
    };
    let remove = match lifecycle_reason {
        Some(reason) => ActionAvailability::disabled(reason),
        None => ActionAvailability::available(),
    };
    MonitoredItemActionAvailability {
        toggle_pause,
        remove,
    }
}

/// 链路中断时的补齐批次：为每个已订阅点位产出一条 Bad。
pub fn unavailable_updates<T>(points: &[(String, T)]) -> Vec<PointUpdate> {
    points
        .iter()
        .map(|(point_id, _)| PointUpdate {
            point_id: point_id.clone(),
            value: None,
            quality: PointQuality::Bad,
            source_time: None,
        })
        .collect()
}

/// 构造数值型标量监控项的死区 `DataChangeFilter`；未配置死区返回空过滤器。
fn deadband_filter(
    deadband: Option<f64>,
    deadband_type: SubscriptionDeadbandType,
) -> ExtensionObject {
    match deadband {
        Some(value) => ExtensionObject::from_message(DataChangeFilter {
            trigger: DataChangeTrigger::StatusValue,
            deadband_type: match deadband_type {
                SubscriptionDeadbandType::Absolute => DeadbandType::Absolute as u32,
                SubscriptionDeadbandType::Percent => DeadbandType::Percent as u32,
            },
            deadband_value: value,
        }),
        None => ExtensionObject::null(),
    }
}

/// 校验运行期动态修改死区参数；`None` 表示清除过滤器，不校验死区类型。
fn validate_deadband_value(
    deadband: Option<f64>,
    deadband_type: SubscriptionDeadbandType,
) -> Result<()> {
    let Some(value) = deadband else {
        return Ok(());
    };
    match deadband_type {
        SubscriptionDeadbandType::Absolute => anyhow::ensure!(
            value.is_finite() && value >= 0.0,
            "absolute 死区必须是 >= 0 的有限数"
        ),
        SubscriptionDeadbandType::Percent => anyhow::ensure!(
            value.is_finite() && (0.0..=100.0).contains(&value),
            "percent 死区必须是 0–100 的有限数"
        ),
    }
    Ok(())
}

/// 将 ModifyMonitoredItems 的批量响应对照请求逐项校验；任一 Bad 或数量不匹配均视为失败。
fn modify_results_failure(
    requests: &[MonitoredItemModifyRequest],
    results: &[MonitoredItemModifyResult],
) -> Option<String> {
    if results.len() != requests.len() {
        return Some(format!(
            "ModifyMonitoredItems 返回结果数量不匹配（请求 {}，响应 {}）",
            requests.len(),
            results.len()
        ));
    }
    let failures = requests
        .iter()
        .zip(results)
        .filter(|(_, result)| result.status_code.is_bad())
        .map(|(request, result)| {
            format!(
                "monitored_item={} status={}",
                request.monitored_item_id, result.status_code
            )
        })
        .collect::<Vec<_>>();
    (!failures.is_empty()).then(|| format!("ModifyMonitoredItems 被拒绝: {}", failures.join("; ")))
}

/// 批量读取监控项的 DataType 与 ValueRank 属性并为每个点位决定是否挂载死区过滤器。
///
/// 读取失败或非数值标量（数组、Boolean、String、枚举、结构等）均回退为空过滤器，
/// 不影响订阅创建。百分比死区还会预先查询每个点位的 `EURange`：只有具备有效
/// `low < high` 量程的点位才挂载 `Percent` 过滤器，避免整个 CreateMonitoredItems
/// 因单个点位缺少 `EURange` 而失败。
async fn resolve_deadband_filters(
    session: &opcua::client::Session,
    points: &[(String, NodeRef)],
    deadband: Option<f64>,
    deadband_type: SubscriptionDeadbandType,
) -> Result<Vec<ExtensionObject>> {
    let Some(deadband) = deadband else {
        return Ok(vec![ExtensionObject::null(); points.len()]);
    };
    let mut reads = Vec::with_capacity(points.len() * 2);
    for (_, node_id) in points {
        reads.push(ReadValueId {
            node_id: node_id.to_ua_node_id(),
            attribute_id: AttributeId::DataType as u32,
            ..Default::default()
        });
        reads.push(ReadValueId {
            node_id: node_id.to_ua_node_id(),
            attribute_id: AttributeId::ValueRank as u32,
            ..Default::default()
        });
    }
    let attributes = session
        .read(&reads, TimestampsToReturn::Both, 0.0)
        .await
        .context("读取监控项 DataType/ValueRank 失败")?;
    let mut filters = Vec::with_capacity(points.len());
    let mut percent_candidates = Vec::new();
    for (index, (_, _)) in points.iter().enumerate() {
        let attribute = |offset: usize| {
            attributes
                .get(index * 2 + offset)
                .filter(|value| value.status.is_none_or(|status| !status.is_bad()))
                .and_then(|value| value.value.as_ref())
        };
        let numeric_scalar = is_numeric_scalar(attribute(0), attribute(1));
        if numeric_scalar && deadband_type == SubscriptionDeadbandType::Percent {
            percent_candidates.push(index);
        }
        filters.push(numeric_scalar);
    }
    let ranges = if percent_candidates.is_empty() {
        HashMap::new()
    } else {
        let candidates = percent_candidates
            .iter()
            .map(|&index| (index, &points[index].1))
            .collect::<Vec<_>>();
        resolve_percent_eu_ranges(session, &candidates).await
    };
    Ok(points
        .iter()
        .enumerate()
        .map(|(index, (point_id, node_id))| {
            let numeric_scalar = filters[index];
            if !numeric_scalar {
                tracing::debug!(
                    point_id = %point_id,
                    node_id = %node_id,
                    "非数值标量点位跳过订阅死区过滤器"
                );
                return ExtensionObject::null();
            }
            if deadband_type == SubscriptionDeadbandType::Percent && !ranges.contains_key(&index) {
                tracing::debug!(
                    point_id = %point_id,
                    node_id = %node_id,
                    "点位缺少有效 EURange，跳过百分比订阅死区过滤器"
                );
                return ExtensionObject::null();
            }
            deadband_filter(Some(deadband), deadband_type)
        })
        .collect())
}

fn is_numeric_scalar(data_type: Option<&Variant>, value_rank: Option<&Variant>) -> bool {
    let numeric = data_type.is_some_and(|value| {
        let Variant::NodeId(node_id) = value else {
            return false;
        };
        node_id.namespace == 0
            && matches!(
                node_id.identifier,
                Identifier::Numeric(id)
                    if id == DataTypeId::Double as u32
                        || id == DataTypeId::Int32 as u32
                        || id == DataTypeId::Int64 as u32
            )
    });
    numeric && matches!(value_rank, Some(Variant::Int32(-1)))
}

/// 批量翻译并读取候选点位的 `EURange` 属性；无有效量程的点位不进入返回表。
async fn resolve_percent_eu_ranges(
    session: &opcua::client::Session,
    candidates: &[(usize, &NodeRef)],
) -> HashMap<usize, (f64, f64)> {
    let mut ranges = HashMap::new();
    let paths = candidates
        .iter()
        .map(|(_, node_id)| BrowsePath {
            starting_node: node_id.to_ua_node_id(),
            relative_path: RelativePath {
                elements: Some(vec![RelativePathElement {
                    reference_type_id: ReferenceTypeId::HasProperty.into(),
                    is_inverse: false,
                    include_subtypes: true,
                    target_name: "EURange".into(),
                }]),
            },
        })
        .collect::<Vec<_>>();
    let results = match session.translate_browse_paths_to_node_ids(&paths).await {
        Ok(results) => results,
        Err(error) => {
            tracing::warn!(%error, "查询 EURange 路径失败，百分比死区回退为无过滤器");
            return ranges;
        }
    };
    let mut targets = Vec::new();
    for ((index, _), result) in candidates.iter().zip(results) {
        if result.status_code.is_bad() {
            continue;
        }
        let Some(target) = result.targets.as_ref().and_then(|targets| targets.first()) else {
            continue;
        };
        if !target.target_id.namespace_uri.is_empty() || target.target_id.server_index != 0 {
            continue;
        }
        targets.push((*index, target.target_id.node_id.clone()));
    }
    if targets.is_empty() {
        return ranges;
    }
    let reads = targets
        .iter()
        .map(|(_, node_id)| ReadValueId {
            node_id: node_id.clone(),
            attribute_id: AttributeId::Value as u32,
            ..Default::default()
        })
        .collect::<Vec<_>>();
    let values = match session.read(&reads, TimestampsToReturn::Both, 0.0).await {
        Ok(values) => values,
        Err(error) => {
            tracing::warn!(%error, "读取 EURange 失败，百分比死区回退为无过滤器");
            return ranges;
        }
    };
    for ((index, _), value) in targets.iter().zip(values) {
        if value.status.is_some_and(|status| status.is_bad()) {
            continue;
        }
        let Some(Variant::ExtensionObject(object)) = value.value.as_ref() else {
            continue;
        };
        let Some(range) = object.inner_as::<Range>() else {
            continue;
        };
        if range.low.is_finite() && range.high.is_finite() && range.low < range.high {
            ranges.insert(*index, (range.low, range.high));
        }
    }
    ranges
}

/// 会话关闭后的本地清理校验结果。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SubscriptionCleanupReport {
    pub subscription_id: u32,
    pub remaining_monitored_items: usize,
    pub remaining_active_handles: usize,
}

impl SubscriptionCleanupReport {
    #[must_use]
    pub const fn is_clean(&self) -> bool {
        self.remaining_monitored_items == 0 && self.remaining_active_handles == 0
    }
}

/// 回调上下文：把监控项本地句柄映射到业务 PointId 并送出更新。
struct NotificationSink {
    tx: mpsc::Sender<PointUpdate>,
    handles: Arc<RwLock<HashMap<u32, String>>>,
    runtime: Arc<Mutex<SubscriptionRuntime>>,
    counters: Arc<SubscriptionCounters>,
    schemas: Arc<HashMap<String, StructSchema>>,
}

impl OnSubscriptionNotification for NotificationSink {
    fn on_data_value(&mut self, notification: DataValue, item: &MonitoredItem) {
        let Some(point_id) = self
            .handles
            .read()
            .ok()
            .and_then(|handles| handles.get(&item.client_handle()).cloned())
        else {
            return;
        };
        let status = notification.status;
        let quality = status_to_quality(status);
        self.counters.record(quality);
        let (status_code, status_name) = match status {
            Some(code) => (code.bits(), code.to_string()),
            None => (0, "Good".to_owned()),
        };
        {
            let mut state = lock_runtime(&self.runtime);
            state.notification_count = state.notification_count.saturating_add(1);
            state.last_notification_mono_ms = Some(monotonic_now_ms());
            state.last_notification_wall_rfc3339 = wall_clock_rfc3339();
            for runtime_item in state.items.values_mut() {
                if runtime_item.client_handle == item.client_handle() {
                    runtime_item.notification_count =
                        runtime_item.notification_count.saturating_add(1);
                    runtime_item.last_status_code = status_code;
                    runtime_item.last_status_name = status_name.clone();
                    break;
                }
            }
        }
        let schema = self.schemas.get(&point_id);
        let update = PointUpdate {
            point_id,
            value: notification
                .value
                .as_ref()
                .map(|variant| variant_to_string_with_schema(variant, schema)),
            quality,
            source_time: notification
                .source_timestamp
                .as_ref()
                .and_then(datetime_to_system_time),
        };
        match self.tx.try_send(update) {
            Ok(()) => {}
            Err(mpsc::error::TrySendError::Full(_)) => {
                let mut state = lock_runtime(&self.runtime);
                state.dropped_notifications = state.dropped_notifications.saturating_add(1);
            }
            Err(mpsc::error::TrySendError::Closed(_)) => {}
        }
    }
}

/// 一次连接会话内的 Subscription 及全部 MonitoredItem。
pub struct SubscriptionSession {
    session: Arc<opcua::client::Session>,
    subscription_id: u32,
    counters: Arc<SubscriptionCounters>,
    options: SubscriptionOptions,
    runtime: Arc<Mutex<SubscriptionRuntime>>,
    handles: Arc<RwLock<HashMap<u32, String>>>,
    closed: Arc<AtomicBool>,
    notify: Arc<Notify>,
}

impl SubscriptionSession {
    pub fn snapshot(&self) -> SubscriptionStatsSnapshot {
        let last_notification_unix_millis = self
            .counters
            .last_notification_unix_millis
            .load(Ordering::Relaxed);
        let monitored_items = {
            let runtime = lock_runtime(&self.runtime);
            runtime.items.len()
        };
        SubscriptionStatsSnapshot {
            monitored_items,
            publishing_interval: self.options.publishing_interval,
            sampling_interval: self.options.sampling_interval,
            queue_size: self.options.queue_size,
            notifications: self.counters.notifications.load(Ordering::Relaxed),
            bad_notifications: self.counters.bad_notifications.load(Ordering::Relaxed),
            last_notification: (last_notification_unix_millis > 0)
                .then(|| UNIX_EPOCH + Duration::from_millis(last_notification_unix_millis)),
        }
    }

    pub fn diagnostics(
        &self,
        session_generation: u64,
        server_endpoint: impl Into<String>,
        server_application_uri: Option<String>,
    ) -> SubscriptionDiagnosticsSnapshot {
        let runtime = lock_runtime(&self.runtime);
        let now = monotonic_now_ms();
        let items = runtime
            .items
            .values()
            .map(|item| MonitoredItemSnapshot {
                monitored_item_id: item.monitored_item_id,
                node_id_text: item.node_id_text.clone(),
                namespace_uri: item.namespace_uri.clone(),
                point_path: item.point_path.clone(),
                sampling_interval_ms: item.sampling_interval_ms,
                queue_size: item.queue_size,
                monitoring_mode: item.monitoring_mode,
                last_status_code: item.last_status_code,
                last_status_name: item.last_status_name.clone(),
                notification_count: item.notification_count,
                last_error: item.last_error.clone(),
                actions: item_action_availability(runtime.lifecycle_state, item.monitoring_mode),
            })
            .collect::<Vec<_>>();
        let active = items
            .iter()
            .filter(|item| item.monitoring_mode == MonitoringModeState::Reporting)
            .count();
        let paused = items
            .iter()
            .filter(|item| item.monitoring_mode == MonitoringModeState::Disabled)
            .count();
        let faulted = items.iter().filter(|item| item.is_faulted()).count();
        SubscriptionDiagnosticsSnapshot {
            session_generation,
            server_endpoint: server_endpoint.into(),
            server_application_uri,
            captured_at_mono_ms: now,
            captured_at_wall_rfc3339: wall_clock_rfc3339(),
            capabilities: SubscriptionCapabilities {
                exposes_timing_params: true,
                supports_set_monitoring_mode: true,
                supports_delete_monitored_items: true,
            },
            totals: SubscriptionTotals {
                subscription_count: 1,
                monitored_item_count: items.len(),
                active_item_count: active,
                paused_item_count: paused,
                faulted_item_count: faulted,
                total_notifications: runtime.notification_count,
            },
            session_errors: runtime.session_errors.clone(),
            subscriptions: vec![SubscriptionSnapshot {
                subscription_id: runtime.subscription_id,
                publishing_interval_ms: runtime.publishing_interval_ms,
                lifetime_count: runtime.lifetime_count,
                max_keep_alive_count: runtime.max_keep_alive_count,
                publishing_enabled: runtime.publishing_enabled,
                lifecycle_state: runtime.lifecycle_state,
                notification_count: runtime.notification_count,
                dropped_notifications: runtime.dropped_notifications,
                last_notification_elapsed_ms: runtime
                    .last_notification_mono_ms
                    .map(|at| now.saturating_sub(at)),
                last_notification_wall_rfc3339: runtime.last_notification_wall_rfc3339.clone(),
                last_error: runtime.last_error.clone(),
                items,
            }],
        }
    }

    /// 暂停/恢复单个监控项（按服务端 MonitoredItemId）。
    pub async fn set_item_paused(&mut self, monitored_item_id: u32, paused: bool) -> Result<()> {
        let mode = if paused {
            MonitoringMode::Disabled
        } else {
            MonitoringMode::Reporting
        };
        let results = self
            .session
            .set_monitoring_mode(self.subscription_id, mode, &[monitored_item_id])
            .await
            .context("SetMonitoringMode 请求失败")?;
        let status = results.first().copied().unwrap_or(StatusCode::Good);
        if status.is_bad() {
            anyhow::bail!("SetMonitoringMode 被拒绝: {status}");
        }
        let mut runtime = lock_runtime(&self.runtime);
        if let Some(item) = runtime.items.get_mut(&monitored_item_id) {
            item.monitoring_mode = if paused {
                MonitoringModeState::Disabled
            } else {
                MonitoringModeState::Reporting
            };
        }
        Ok(())
    }

    /// 移除单个监控项。
    pub async fn remove_item(&mut self, monitored_item_id: u32) -> Result<()> {
        let results = self
            .session
            .delete_monitored_items(self.subscription_id, &[monitored_item_id])
            .await
            .context("DeleteMonitoredItems 请求失败")?;
        let status = results.first().copied().unwrap_or(StatusCode::Good);
        if status.is_bad() {
            anyhow::bail!("DeleteMonitoredItems 被拒绝: {status}");
        }
        let mut runtime = lock_runtime(&self.runtime);
        if let Some(item) = runtime.items.remove(&monitored_item_id)
            && let Ok(mut handles) = self.handles.write()
        {
            handles.remove(&item.client_handle);
        }
        Ok(())
    }

    /// 批量发送 ModifyMonitoredItems；任一结果失败或请求错误时，按修改前参数尝试服务端回滚。
    ///
    /// 调用方在成功后自行更新本地运行时与 `options`；失败时本地状态保持不变。
    async fn modify_monitored_items_transactional(
        &mut self,
        requests: Vec<MonitoredItemModifyRequest>,
        rollback_requests: Vec<MonitoredItemModifyRequest>,
    ) -> Result<()> {
        if requests.is_empty() {
            return Ok(());
        }
        anyhow::ensure!(
            requests.len() == rollback_requests.len(),
            "ModifyMonitoredItems 回滚请求数量不匹配"
        );
        let outcome = self
            .session
            .modify_monitored_items(self.subscription_id, TimestampsToReturn::Both, &requests)
            .await;
        let reason = match outcome {
            Ok(results) => modify_results_failure(&requests, &results),
            Err(error) => Some(format!("ModifyMonitoredItems 请求失败: {error}")),
        };
        let Some(reason) = reason else {
            return Ok(());
        };
        let rollback = self
            .session
            .modify_monitored_items(
                self.subscription_id,
                TimestampsToReturn::Both,
                &rollback_requests,
            )
            .await;
        let rollback_detail = match rollback {
            Ok(results) => match modify_results_failure(&rollback_requests, &results) {
                None => format!("服务端已回滚 {} 个监控项", rollback_requests.len()),
                Some(error) => format!("回滚请求被部分拒绝: {error}"),
            },
            Err(error) => format!("回滚请求失败: {error}"),
        };
        anyhow::bail!("{reason}；{rollback_detail}")
    }

    /// 修改发布间隔（毫秒）与采样间隔（毫秒）。
    ///
    /// 修改采样间隔时会先修改发布间隔，再批量修改全部监控项；若监控项修改失败，
    /// 会把已修改的监控项与发布间隔回滚到修改前的值，本地运行时与统计快照保持不变。
    pub async fn modify_intervals(
        &mut self,
        publishing_interval_ms: u64,
        sampling_interval_ms: Option<u64>,
    ) -> Result<()> {
        let publishing_ms = publishing_interval_ms.max(1);
        let publishing = Duration::from_millis(publishing_ms);
        let old_publishing_ms = lock_runtime(&self.runtime).publishing_interval_ms.max(1);
        if let Err(error) = self.modify_publishing_interval_request(publishing_ms).await {
            let rollback = match self
                .modify_publishing_interval_request(old_publishing_ms)
                .await
            {
                Ok(()) => "发布间隔已回滚".to_owned(),
                Err(rollback_error) => format!("发布间隔回滚失败: {rollback_error}"),
            };
            anyhow::bail!("{error}；{rollback}");
        }
        if let Some(interval) = sampling_interval_ms {
            let (requests, rollback_requests) = {
                let runtime = lock_runtime(&self.runtime);
                let mut requests = Vec::with_capacity(runtime.items.len());
                let mut rollback_requests = Vec::with_capacity(runtime.items.len());
                for item in runtime.items.values() {
                    rollback_requests
                        .push(item.modify_request(item.sampling_interval_ms, item.filter.clone()));
                    requests.push(item.modify_request(interval, item.filter.clone()));
                }
                (requests, rollback_requests)
            };
            if let Err(error) = self
                .modify_monitored_items_transactional(requests, rollback_requests)
                .await
            {
                let rollback = match self
                    .modify_publishing_interval_request(old_publishing_ms)
                    .await
                {
                    Ok(()) => "发布间隔已回滚".to_owned(),
                    Err(rollback_error) => format!("发布间隔回滚失败: {rollback_error}"),
                };
                anyhow::bail!("{error}；{rollback}");
            }
        }
        {
            let mut runtime = lock_runtime(&self.runtime);
            runtime.publishing_interval_ms = publishing_ms;
            if let Some(interval) = sampling_interval_ms {
                for item in runtime.items.values_mut() {
                    item.sampling_interval_ms = interval;
                }
            }
        }
        self.options.publishing_interval = publishing;
        if let Some(interval) = sampling_interval_ms {
            self.options.sampling_interval = Some(Duration::from_millis(interval));
        }
        Ok(())
    }

    /// 发送 ModifySubscription 请求并提交发布间隔（保持当前生命周期/保活参数）。
    async fn modify_publishing_interval_request(&self, publishing_interval_ms: u64) -> Result<()> {
        self.session
            .modify_subscription(
                self.subscription_id,
                Duration::from_millis(publishing_interval_ms.max(1)),
                self.options.lifetime_count,
                self.options.max_keep_alive_count.get(),
                0,
                0,
            )
            .await
            .context("ModifySubscription 请求失败")?;
        Ok(())
    }

    /// 针对指定目标动态修改 DataChangeFilter（死区过滤器）。
    ///
    /// `targets` 为 `Some(id)` 时只修改该监控项，为 `None` 时修改全部监控项；布尔、字符串、
    /// 数组等非数值标量自动回退为空过滤器，百分比死区在缺少有效 `EURange` 时同样回退为空。
    /// 任一监控项被拒绝时按修改前参数回滚全部目标，本地过滤状态与 `options` 保持不变。
    async fn modify_deadband_filter(
        &mut self,
        target_id: Option<u32>,
        deadband: Option<f64>,
        deadband_type: SubscriptionDeadbandType,
    ) -> Result<()> {
        validate_deadband_value(deadband, deadband_type)?;
        let targets = {
            let runtime = lock_runtime(&self.runtime);
            let snapshot = |id: u32, item: &MonitoredItemRuntime| {
                (
                    id,
                    item.point_path
                        .clone()
                        .unwrap_or_else(|| item.node_id_text.clone()),
                    item.node_ref.clone(),
                    item.modify_request(item.sampling_interval_ms, item.filter.clone()),
                )
            };
            match target_id {
                Some(id) => {
                    let item = runtime
                        .items
                        .get(&id)
                        .with_context(|| format!("未知监控项 id {id}"))?;
                    vec![snapshot(id, item)]
                }
                None => runtime
                    .items
                    .iter()
                    .map(|(id, item)| snapshot(*id, item))
                    .collect(),
            }
        };
        if targets.is_empty() {
            if target_id.is_none() {
                self.options.deadband = deadband;
                self.options.deadband_type = deadband_type;
            }
            return Ok(());
        }
        let resolve_points = targets
            .iter()
            .map(|(_, point_id, node_ref, _)| (point_id.clone(), node_ref.clone()))
            .collect::<Vec<_>>();
        let old_requests = targets
            .iter()
            .map(|(_, _, _, request)| request.clone())
            .collect::<Vec<_>>();
        let filters =
            resolve_deadband_filters(&self.session, &resolve_points, deadband, deadband_type)
                .await?;
        let mut requests = Vec::with_capacity(old_requests.len());
        for (old_request, filter) in old_requests.iter().zip(filters.iter()) {
            let mut request = old_request.clone();
            request.requested_parameters.filter = filter.clone();
            requests.push(request);
        }
        self.modify_monitored_items_transactional(requests, old_requests)
            .await?;
        {
            let mut runtime = lock_runtime(&self.runtime);
            for ((id, _, _, _), filter) in targets.into_iter().zip(filters) {
                if let Some(item) = runtime.items.get_mut(&id) {
                    item.filter = filter;
                }
            }
        }
        if target_id.is_none() {
            self.options.deadband = deadband;
            self.options.deadband_type = deadband_type;
        }
        Ok(())
    }

    /// 动态修改订阅内全部监控项的 DataChangeFilter（死区过滤器）。
    ///
    /// `deadband = None` 表示清除过滤器；非法死区值（非有限数、负绝对死区、超出 0–100 的百分比）
    /// 在发请求前被拒绝。服务端逐项拒绝或请求失败时自动回滚，本地订阅状态保持不变。
    pub async fn modify_deadband(
        &mut self,
        deadband: Option<f64>,
        deadband_type: SubscriptionDeadbandType,
    ) -> Result<()> {
        self.modify_deadband_filter(None, deadband, deadband_type)
            .await
    }

    /// 动态修改单个监控项的 DataChangeFilter（死区过滤器）。
    ///
    /// 仅影响指定 `monitored_item_id`，失败回滚与校验语义同 [`Self::modify_deadband`]。
    pub async fn modify_item_deadband(
        &mut self,
        monitored_item_id: u32,
        deadband: Option<f64>,
        deadband_type: SubscriptionDeadbandType,
    ) -> Result<()> {
        self.modify_deadband_filter(Some(monitored_item_id), deadband, deadband_type)
            .await
    }

    /// 关闭订阅：向服务端删除订阅并标记本地状态。
    pub async fn shutdown(self) -> SubscriptionCleanupReport {
        self.closed.store(true, Ordering::Release);
        let _ = self.session.delete_subscription(self.subscription_id).await;
        self.notify.notify_waiters();
        let mut runtime = lock_runtime(&self.runtime);
        runtime.lifecycle_state = SubscriptionLifecycleState::Closed;
        let remaining = runtime.items.len();
        SubscriptionCleanupReport {
            subscription_id: self.subscription_id,
            remaining_monitored_items: remaining,
            remaining_active_handles: remaining,
        }
    }

    pub async fn join_next(&mut self) -> Option<std::result::Result<(), tokio::task::JoinError>> {
        if self.closed.load(Ordering::Acquire) {
            return None;
        }
        self.notify.notified().await;
        None
    }

    pub async fn create(
        client: &ClientHandle,
        points: &[(String, NodeRef)],
        tx: mpsc::Sender<PointUpdate>,
        options: SubscriptionOptions,
        schemas: Arc<HashMap<String, StructSchema>>,
    ) -> Result<Self> {
        for schema in schemas.values() {
            crate::structure::install_schema_loader(client, schema)?;
        }
        let session = Arc::clone(client.session());
        let handles: Arc<RwLock<HashMap<u32, String>>> = Arc::new(RwLock::new(HashMap::new()));
        let counters = Arc::new(SubscriptionCounters::default());
        let runtime = Arc::new(Mutex::new(SubscriptionRuntime {
            subscription_id: 0,
            publishing_interval_ms: u64::try_from(options.publishing_interval.as_millis())
                .unwrap_or(u64::MAX),
            lifetime_count: Some(options.lifetime_count),
            max_keep_alive_count: Some(options.max_keep_alive_count.get()),
            publishing_enabled: true,
            lifecycle_state: SubscriptionLifecycleState::Creating,
            notification_count: 0,
            dropped_notifications: 0,
            last_notification_mono_ms: None,
            last_notification_wall_rfc3339: None,
            last_error: None,
            items: BTreeMap::new(),
            session_errors: Vec::new(),
        }));
        let sink = NotificationSink {
            tx: tx.clone(),
            handles: Arc::clone(&handles),
            runtime: Arc::clone(&runtime),
            counters: Arc::clone(&counters),
            schemas: Arc::clone(&schemas),
        };
        let subscription_id = session
            .create_subscription(
                options.publishing_interval,
                options.lifetime_count,
                options.max_keep_alive_count.get(),
                0,
                0,
                true,
                sink,
            )
            .await
            .context("CreateSubscription 失败")?;
        lock_runtime(&runtime).subscription_id = subscription_id;

        if !points.is_empty() {
            let filters =
                resolve_deadband_filters(&session, points, options.deadband, options.deadband_type)
                    .await?;
            let mut requests = Vec::with_capacity(points.len());
            let mut local_entries = Vec::with_capacity(points.len());
            for (index, ((point_id, node_id), filter)) in points.iter().zip(filters).enumerate() {
                let client_handle = u32::try_from(index + 1).context("监控项数量超过 u32")?;
                handles
                    .write()
                    .unwrap_or_else(|e| e.into_inner())
                    .insert(client_handle, point_id.clone());
                requests.push(MonitoredItemCreateRequest {
                    item_to_monitor: ReadValueId {
                        node_id: node_id.to_ua_node_id(),
                        attribute_id: AttributeId::Value as u32,
                        ..Default::default()
                    },
                    monitoring_mode: MonitoringMode::Reporting,
                    requested_parameters: MonitoringParameters {
                        client_handle,
                        sampling_interval: options
                            .sampling_interval
                            .unwrap_or(options.publishing_interval)
                            .as_millis() as f64,
                        filter: filter.clone(),
                        queue_size: options.queue_size,
                        discard_oldest: options.discard_oldest,
                    },
                });
                local_entries.push((client_handle, point_id.clone(), node_id.clone(), filter));
            }
            let mut created = Vec::with_capacity(requests.len());
            for start in (0..requests.len()).step_by(CREATE_MONITORED_ITEMS_CHUNK_SIZE) {
                let end = (start + CREATE_MONITORED_ITEMS_CHUNK_SIZE).min(requests.len());
                let batch = requests[start..end].to_vec();
                let expected = batch.len();
                let batch_created = session
                    .create_monitored_items(subscription_id, TimestampsToReturn::Both, batch)
                    .await
                    .context("CreateMonitoredItems 失败")?;
                anyhow::ensure!(
                    batch_created.len() == expected,
                    "CreateMonitoredItems 返回结果数量不匹配（请求 {expected}，响应 {}）",
                    batch_created.len()
                );
                created.extend(batch_created);
            }
            anyhow::ensure!(
                created.len() == local_entries.len(),
                "CreateMonitoredItems 返回结果数量不匹配"
            );
            let mut first_error = None;
            for ((client_handle, point_id, node_id, filter), item) in
                local_entries.into_iter().zip(created)
            {
                let status = item.result.status_code;
                if status.is_bad() {
                    first_error.get_or_insert_with(|| {
                        format!("创建监控项 {point_id}（{node_id}）失败: {status}")
                    });
                    continue;
                }
                let monitored_item_id = item.result.monitored_item_id;
                let sampling_interval_ms = if item.result.revised_sampling_interval > 0.0 {
                    item.result.revised_sampling_interval as u64
                } else {
                    options
                        .sampling_interval
                        .unwrap_or(options.publishing_interval)
                        .as_millis() as u64
                };
                let queue_size = if item.result.revised_queue_size > 0 {
                    item.result.revised_queue_size
                } else {
                    options.queue_size
                };
                lock_runtime(&runtime).items.insert(
                    monitored_item_id,
                    MonitoredItemRuntime {
                        monitored_item_id,
                        client_handle,
                        node_ref: node_id.clone(),
                        node_id_text: node_id.to_string(),
                        namespace_uri: None,
                        point_path: Some(point_id),
                        sampling_interval_ms,
                        queue_size,
                        discard_oldest: options.discard_oldest,
                        filter,
                        monitoring_mode: MonitoringModeState::Reporting,
                        last_status_code: 0,
                        last_status_name: "Good".to_owned(),
                        notification_count: 0,
                        last_error: None,
                    },
                );
            }
            if let Some(error) = first_error {
                let _ = session.delete_subscription(subscription_id).await;
                anyhow::bail!(error);
            }
        }
        {
            let mut runtime = lock_runtime(&runtime);
            runtime.lifecycle_state = SubscriptionLifecycleState::Active;
            if let Some(Some(interval)) = Some(options.sampling_interval) {
                let _ = interval;
            }
        }
        Ok(Self {
            session,
            subscription_id,
            counters,
            options,
            runtime,
            handles,
            closed: Arc::new(AtomicBool::new(false)),
            notify: Arc::new(Notify::new()),
        })
    }

    /// 按「本地点位 ID + 节点引用」显式配对订阅。
    pub async fn start<N>(
        client: &ClientHandle,
        points: &[(String, N)],
        tx: mpsc::Sender<PointUpdate>,
        options: SubscriptionOptions,
    ) -> Result<Self>
    where
        for<'a> &'a N: Into<NodeRef>,
    {
        let targets = points
            .iter()
            .map(|(name, node_id)| (name.clone(), node_id.into()))
            .collect::<Vec<(String, NodeRef)>>();
        Self::create(client, &targets, tx, options, Arc::new(HashMap::new())).await
    }

    pub async fn start_with_schemas<N>(
        client: &ClientHandle,
        points: &[(String, N)],
        tx: mpsc::Sender<PointUpdate>,
        options: SubscriptionOptions,
        schemas: HashMap<String, StructSchema>,
    ) -> Result<Self>
    where
        for<'a> &'a N: Into<NodeRef>,
    {
        let targets = points
            .iter()
            .map(|(name, node_id)| (name.clone(), node_id.into()))
            .collect::<Vec<(String, NodeRef)>>();
        Self::create(client, &targets, tx, options, Arc::new(schemas)).await
    }

    pub async fn start_mapped<N>(
        client: &ClientHandle,
        node_ids: &[N],
        mapper: &crate::node_mapping::NodeMapper,
        mapping: &comm_core::PointRegistry,
        tx: mpsc::Sender<PointUpdate>,
        options: SubscriptionOptions,
    ) -> Result<Self>
    where
        for<'a> &'a N: Into<NodeRef>,
    {
        let node_refs = node_ids
            .iter()
            .map(|node_id| node_id.into())
            .collect::<Vec<NodeRef>>();
        let mut targets = Vec::with_capacity(node_refs.len());
        for node_id in &node_refs {
            let identity = mapper.identity(node_id.as_ua_node_id())?;
            let local_id = mapping
                .local_for(&identity)
                .with_context(|| format!("外部节点 {identity} 未映射到任何本地点位"))?;
            targets.push((local_id.to_owned(), node_id.clone()));
        }
        Self::create(client, &targets, tx, options, Arc::new(HashMap::new())).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use opcua::types::NodeId;

    fn node_id_variant(data_type: DataTypeId) -> Variant {
        Variant::NodeId(Box::new(NodeId::from(data_type)))
    }

    #[test]
    fn deadband_filter_uses_status_value_absolute_or_percent_semantics() {
        let filter = deadband_filter(Some(1.25), SubscriptionDeadbandType::Absolute);
        let parsed = filter
            .inner_as::<DataChangeFilter>()
            .expect("应生成 DataChangeFilter");
        assert_eq!(parsed.trigger, DataChangeTrigger::StatusValue);
        assert_eq!(parsed.deadband_type, DeadbandType::Absolute as u32);
        assert_eq!(parsed.deadband_value, 1.25);

        let percent = deadband_filter(Some(5.0), SubscriptionDeadbandType::Percent);
        let parsed = percent
            .inner_as::<DataChangeFilter>()
            .expect("应生成百分比 DataChangeFilter");
        assert_eq!(parsed.trigger, DataChangeTrigger::StatusValue);
        assert_eq!(parsed.deadband_type, DeadbandType::Percent as u32);
        assert_eq!(parsed.deadband_value, 5.0);
        assert!(deadband_filter(None, SubscriptionDeadbandType::Percent).is_null());
    }

    #[test]
    fn deadband_filter_only_applies_to_numeric_scalars() {
        let scalar = Variant::Int32(-1);
        for data_type in [DataTypeId::Double, DataTypeId::Int32, DataTypeId::Int64] {
            assert!(is_numeric_scalar(
                Some(&node_id_variant(data_type)),
                Some(&scalar)
            ));
            let filter = deadband_filter(Some(1.0), SubscriptionDeadbandType::Absolute);
            let parsed = filter
                .inner_as::<DataChangeFilter>()
                .expect("数值标量应挂载过滤器");
            assert_eq!(parsed.deadband_value, 1.0);
            let percent = deadband_filter(Some(5.0), SubscriptionDeadbandType::Percent);
            let parsed = percent
                .inner_as::<DataChangeFilter>()
                .expect("数值标量应挂载百分比过滤器");
            assert_eq!(parsed.deadband_type, DeadbandType::Percent as u32);
        }

        let array_rank = Variant::Int32(1);
        let non_numeric = [
            node_id_variant(DataTypeId::Boolean),
            node_id_variant(DataTypeId::String),
            node_id_variant(DataTypeId::Structure),
            Variant::Double(1.0),
            Variant::Array(Box::new(
                opcua::types::Array::new(
                    opcua::types::VariantScalarTypeId::Double,
                    vec![Variant::Double(1.0)],
                )
                .unwrap(),
            )),
        ];
        for value in &non_numeric {
            assert!(
                !is_numeric_scalar(Some(value), Some(&scalar)),
                "{value:?} 不应视为数值标量"
            );
        }

        // 同一个 Double DataType 在 ValueRank = 1 时是数组，不应挂绝对死区。
        let double_node = Variant::NodeId(Box::new(NodeId::from(DataTypeId::Double)));
        assert!(!is_numeric_scalar(Some(&double_node), Some(&array_rank)));
        assert!(!is_numeric_scalar(Some(&double_node), None));
        assert!(!is_numeric_scalar(None, Some(&scalar)));
    }

    #[test]
    fn validate_deadband_value_rejects_invalid_runtime_values() {
        assert!(validate_deadband_value(None, SubscriptionDeadbandType::Percent).is_ok());
        assert!(validate_deadband_value(Some(0.0), SubscriptionDeadbandType::Absolute).is_ok());
        assert!(validate_deadband_value(Some(100.0), SubscriptionDeadbandType::Percent).is_ok());
        for (value, kind) in [
            (-0.1, SubscriptionDeadbandType::Absolute),
            (f64::NAN, SubscriptionDeadbandType::Absolute),
            (f64::INFINITY, SubscriptionDeadbandType::Absolute),
            (-0.1, SubscriptionDeadbandType::Percent),
            (100.1, SubscriptionDeadbandType::Percent),
            (f64::NAN, SubscriptionDeadbandType::Percent),
        ] {
            assert!(
                validate_deadband_value(Some(value), kind).is_err(),
                "{value} / {kind:?} 应被拒绝"
            );
        }
    }

    #[test]
    fn modify_results_failure_checks_count_and_each_status() {
        let request = |id| MonitoredItemModifyRequest {
            monitored_item_id: id,
            requested_parameters: MonitoringParameters::default(),
        };
        let result = |status| MonitoredItemModifyResult {
            status_code: status,
            revised_sampling_interval: 0.0,
            revised_queue_size: 0,
            filter_result: ExtensionObject::null(),
        };
        let requests = vec![request(1), request(2)];
        assert!(
            modify_results_failure(
                &requests,
                &[result(StatusCode::Good), result(StatusCode::Good)]
            )
            .is_none()
        );
        let failure = modify_results_failure(
            &requests,
            &[
                result(StatusCode::Good),
                result(StatusCode::BadFilterNotAllowed),
            ],
        )
        .expect("任一 Bad 必须失败");
        assert!(failure.contains("monitored_item=2"), "{failure}");
        assert!(
            modify_results_failure(&requests, &[result(StatusCode::Good)])
                .expect("数量不匹配必须失败")
                .contains("数量不匹配")
        );
    }

    #[tokio::test]
    async fn partial_modify_failure_rolls_back_server_filters_and_keeps_runtime() {
        use crate::security::SecuritySettings;
        use crate::server::{start_server_instance, sync_points_to_store};
        use comm_config::OpcuaConfig;
        use comm_core::PointStore;
        use comm_points::PointsConfig;
        use tokio_util::sync::CancellationToken;

        const POINTS: &str = r#"
[[objects]]
id = "plant"
browse_name = "Plant"
display_name = "Plant"

[[points]]
id = "temp"
parent = "plant"
browse_name = "Temperature"
display_name = "Temperature"
data_type = "double"
initial_value = 10.0
access = "read_write"

[[points]]
id = "temp_range"
parent = "plant"
browse_name = "TemperatureRange"
display_name = "TemperatureRange"
data_type = "double"
initial_value = 50.0
access = "read_write"
engineering_range = { low = 0.0, high = 100.0 }
"#;
        let port = std::net::TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        let config = OpcuaConfig {
            endpoint: format!("opc.tcp://127.0.0.1:{port}/opcua-lab"),
            application_uri: "urn:opcua-lab:subscription-modify-rollback-test".to_owned(),
            namespace_uris: vec!["urn:opcua-lab:subscription-modify-rollback".to_owned()],
            namespace_aliases: HashMap::new(),
            security_policy: "None".to_owned(),
            security_mode: "None".to_owned(),
            subscription: None,
            reliability: None,
            security: None,
            discovery: None,
            events: None,
            lds_server: None,
            mapping_cache_path: None,
        };
        let points: PointsConfig = toml::from_str(POINTS).unwrap();
        let store = PointStore::new(64);
        sync_points_to_store(&store, &points).unwrap();
        let cancel = CancellationToken::new();
        let server = start_server_instance(&config, &points, store.clone(), cancel.child_token())
            .await
            .expect("start server");
        tokio::time::sleep(Duration::from_millis(150)).await;
        let security = SecuritySettings::from_config(&config).unwrap();
        let client = ClientHandle::connect(&config, &security)
            .await
            .expect("connect client");
        let ns = *server
            .shared()
            .namespaces
            .read()
            .unwrap()
            .get("urn:opcua-lab:subscription-modify-rollback")
            .expect("namespace registered");
        let (tx, mut rx) = mpsc::channel(64);
        let mut subscription = SubscriptionSession::start(
            &client,
            &[
                ("temp".to_owned(), NodeRef::string(ns, "temp")),
                ("temp_range".to_owned(), NodeRef::string(ns, "temp_range")),
            ],
            tx,
            SubscriptionOptions {
                publishing_interval: Duration::from_millis(40),
                sampling_interval: Some(Duration::from_millis(20)),
                ..SubscriptionOptions::default()
            },
        )
        .await
        .expect("start subscription");

        // 构造“一项合法 + 一项服务端拒绝”的原始请求：temp 无 EURange，挂 Percent 必被拒绝；
        // temp_range 先被改成 Absolute(10)，随后失败触发回滚，必须恢复为无过滤器。
        let (requests, rollback_requests) = {
            let runtime = lock_runtime(&subscription.runtime);
            let range = runtime
                .items
                .values()
                .find(|item| item.point_path.as_deref() == Some("temp_range"))
                .expect("temp_range item");
            let temp = runtime
                .items
                .values()
                .find(|item| item.point_path.as_deref() == Some("temp"))
                .expect("temp item");
            assert!(range.filter.is_null() && temp.filter.is_null());
            let valid = range.modify_request(
                range.sampling_interval_ms,
                deadband_filter(Some(10.0), SubscriptionDeadbandType::Absolute),
            );
            let invalid = temp.modify_request(
                temp.sampling_interval_ms,
                deadband_filter(Some(5.0), SubscriptionDeadbandType::Percent),
            );
            (
                vec![valid.clone(), invalid],
                vec![
                    range.modify_request(range.sampling_interval_ms, range.filter.clone()),
                    temp.modify_request(temp.sampling_interval_ms, temp.filter.clone()),
                ],
            )
        };
        let error = subscription
            .modify_monitored_items_transactional(requests, rollback_requests)
            .await
            .expect_err("应检测到部分监控项被拒绝");
        let message = error.to_string();
        assert!(message.contains("BadDeadbandFilterInvalid"), "{message}");
        assert!(message.contains("服务端已回滚 2 个监控项"), "{message}");
        {
            let runtime = lock_runtime(&subscription.runtime);
            assert!(
                runtime.items.values().all(|item| item.filter.is_null()),
                "本地过滤状态在失败后必须保持不变"
            );
        }
        // 若服务端回滚成功，temp_range 应已恢复无过滤器，+1 的变化必须立即上报；
        // 若残留 Absolute(10)，则该变化会被抑制并导致等待超时。
        store
            .update_with_quality(
                "temp_range",
                comm_core::PointValue::Double(51.0),
                comm_core::PointQuality::Good,
            )
            .unwrap();
        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        loop {
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            match tokio::time::timeout(remaining, rx.recv()).await {
                Ok(Some(update))
                    if update.point_id == "temp_range" && update.value.as_deref() == Some("51") =>
                {
                    break;
                }
                Ok(Some(_)) => continue,
                other => panic!("回滚后应收到 temp_range=51 上报: {other:?}"),
            }
        }

        subscription.shutdown().await;
        client.disconnect().await.expect("disconnect");
        server.shutdown().await.expect("server shutdown");
    }

    #[test]
    fn from_config_validates_percent_and_absolute_deadbands() {
        let absolute: SubscriptionConfig =
            toml::from_str("deadband = 1.5\n").expect("absolute config");
        let options = SubscriptionOptions::from_config(Some(&absolute)).unwrap();
        assert_eq!(options.deadband, Some(1.5));
        assert_eq!(options.deadband_type, SubscriptionDeadbandType::Absolute);

        let percent: SubscriptionConfig =
            toml::from_str("deadband = 100.0\ndeadband_type = \"percent\"\n").unwrap();
        let options = SubscriptionOptions::from_config(Some(&percent)).unwrap();
        assert_eq!(options.deadband, Some(100.0));
        assert_eq!(options.deadband_type, SubscriptionDeadbandType::Percent);

        let invalid_percent: SubscriptionConfig =
            toml::from_str("deadband = 100.1\ndeadband_type = \"percent\"\n").unwrap();
        assert!(SubscriptionOptions::from_config(Some(&invalid_percent)).is_err());
        let negative_percent: SubscriptionConfig =
            toml::from_str("deadband = -0.1\ndeadband_type = \"percent\"\n").unwrap();
        assert!(SubscriptionOptions::from_config(Some(&negative_percent)).is_err());
        let invalid_absolute: SubscriptionConfig = toml::from_str("deadband = -1.0\n").unwrap();
        assert!(SubscriptionOptions::from_config(Some(&invalid_absolute)).is_err());
    }
}
