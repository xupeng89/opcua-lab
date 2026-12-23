//! 订阅：监控项创建、事件通道与生命周期管理。

use anyhow::{Context, Result};
use comm_config::SubscriptionConfig;
use comm_core::PointQuality;
use open62541::{
    AsyncMonitoredItem, AsyncSubscription, DataType as _, MonitoredItemCreateRequestBuilder,
    SubscriptionBuilder, ua,
};
use open62541_sys::{UA_DataChangeTrigger, UA_DeadbandType};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::num::NonZeroU32;
use std::sync::{
    Arc, Mutex, MutexGuard,
    atomic::{AtomicU64, Ordering},
};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::sync::{mpsc, oneshot};
use tokio::task::JoinSet;

use crate::client::attributes::StructSchema;
use crate::client::attributes::{read_data_type, read_value_rank};
use crate::client::diagnostics::{
    ActionAvailability, DiagnosticError, MonitoredItemActionAvailability, MonitoredItemSnapshot,
    MonitoringModeState, SubscriptionCapabilities, SubscriptionDiagnosticsSnapshot,
    SubscriptionLifecycleState, SubscriptionSnapshot, SubscriptionTotals, monotonic_now_ms,
    wall_clock_rfc3339,
};
use crate::client::handle::ClientHandle;
use crate::client::node_ref::NodeRef;
use crate::common::conversion::{status_to_quality, ua_datetime_to_systemtime, variant_to_string};
use crate::node_mapping::NodeMapper;
use comm_core::PointRegistry;

/// 一条点位更新：由监控项任务产出，经通道交给上层。
#[derive(Debug, Clone)]
pub struct PointUpdate {
    pub point_id: String,
    pub value: Option<String>,
    pub quality: PointQuality,
    /// 服务端数据源时间戳；缺失（如 Bad 状态）时为 None。
    pub source_time: Option<SystemTime>,
}

/// 订阅与监控项参数。默认值取自 OPC UA 规范默认值，显式暴露以便按采样率、
/// 网络带宽和点位数调整。
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SubscriptionOptions {
    pub publishing_interval: Duration,
    /// `None` 表示跟随发布间隔（UA 的 samplingInterval = -1）。
    pub sampling_interval: Option<Duration>,
    pub queue_size: u32,
    pub discard_oldest: bool,
    pub lifetime_count: u32,
    pub max_keep_alive_count: NonZeroU32,
    /// 数值型标量监控项的绝对死区；`None` 表示不过滤。
    pub deadband: Option<f64>,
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
        }
    }
}

impl SubscriptionOptions {
    /// 从 `config/client.toml` 的 `[connections.opcua.subscription]` 构建。
    /// 缺省段使用默认值；非法的零值直接报错，不静默回退。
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
            anyhow::ensure!(
                deadband.is_finite() && deadband >= 0.0,
                "subscription.deadband 必须是 >= 0 的有限数"
            );
        }

        Ok(Self {
            publishing_interval: Duration::from_millis(config.publishing_interval_ms),
            sampling_interval: config.sampling_interval_ms.map(Duration::from_millis),
            queue_size: config.queue_size,
            discard_oldest: config.discard_oldest,
            lifetime_count: config.lifetime_count,
            max_keep_alive_count,
            deadband: config.deadband,
        })
    }
}

/// 构造 Absolute 死区过滤器。
///
/// open62541-rs 只导出 `DataChangeFilter` 包装，没有字段构造器；这里在
/// `DataType::init()` 之后通过受控 unsafe 写入三个 POD 字段。
fn absolute_deadband_filter(deadband: f64) -> ua::DataChangeFilter {
    let mut filter = ua::DataChangeFilter::init();
    // SAFETY: `init()` 已完成 UA_DataChangeFilter 初始化；三个字段都是 POD，
    // 不持有堆内存，写入不会与包装类型的 Drop 冲突。
    let raw = unsafe { filter.as_mut() };
    raw.trigger = UA_DataChangeTrigger::UA_DATACHANGETRIGGER_STATUSVALUE;
    raw.deadbandType = UA_DeadbandType::UA_DEADBANDTYPE_ABSOLUTE.0;
    raw.deadbandValue = deadband;
    filter
}

/// 只有数值型标量点位支持 Absolute 死区；数组与 Boolean/String 跳过过滤器。
async fn supports_absolute_deadband(client: &ClientHandle, node_id: &NodeRef) -> bool {
    let Ok(data_type) = read_data_type(client, node_id).await else {
        return false;
    };
    let numeric = data_type == ua::NodeId::numeric(0, open62541_sys::UA_NS0ID_DOUBLE)
        || data_type == ua::NodeId::numeric(0, open62541_sys::UA_NS0ID_INT32)
        || data_type == ua::NodeId::numeric(0, open62541_sys::UA_NS0ID_INT64);

    numeric && matches!(read_value_rank(client, node_id).await, Ok(-1))
}

/// 订阅运行期计数：由监控项任务逐条累加，供上层做可观测性展示。
///
/// 跨任务共享，用原子量而不是锁：每条通知都会累加，不能成为热路径瓶颈。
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

/// 订阅统计快照，构造后不再变化。
///
/// 说明：`discard_oldest`、队列深度由服务端队列实现决定，客户端协议层看不到；
/// 这里只统计本端真正收到的通知，避免把"以为丢了"当成"确实丢了"。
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

/// 单个监控项的诊断运行态；由监控项任务更新，后端在生成快照时读取。
#[derive(Debug, Clone)]
struct MonitoredItemRuntime {
    monitored_item_id: u32,
    node_id_text: String,
    namespace_uri: Option<String>,
    point_path: Option<String>,
    sampling_interval_ms: u64,
    queue_size: u32,
    monitoring_mode: MonitoringModeState,
    last_status_code: u32,
    last_status_name: String,
    notification_count: u64,
    last_error: Option<DiagnosticError>,
}

/// 单个订阅的诊断运行态（后端共享，渲染线程只拿克隆后的纯数据快照）。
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
    /// 活跃的监控项句柄数（句柄 guard 持有期间计数，用于清理不变量校验）。
    active_handles: usize,
    session_errors: Vec<DiagnosticError>,
}

enum ItemCommand {
    Remove { reply: oneshot::Sender<Result<()>> },
}

/// 监控项任务存活期间持有一个活跃句柄计数；任务退出/被取消时自动归零并移除条目。
struct ItemHandleGuard {
    runtime: Arc<Mutex<SubscriptionRuntime>>,
    monitored_item_id: u32,
}

impl Drop for ItemHandleGuard {
    fn drop(&mut self) {
        let mut runtime = lock_runtime(&self.runtime);
        runtime.items.remove(&self.monitored_item_id);
        runtime.active_handles = runtime.active_handles.saturating_sub(1);
    }
}

/// 会话关闭后的本地清理校验结果。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SubscriptionCleanupReport {
    pub subscription_id: u32,
    pub remaining_monitored_items: usize,
    pub remaining_active_handles: usize,
}

impl SubscriptionCleanupReport {
    /// 本地监控项条目与活跃句柄都已归零。
    #[must_use]
    pub const fn is_clean(&self) -> bool {
        self.remaining_monitored_items == 0 && self.remaining_active_handles == 0
    }
}

fn lock_runtime(runtime: &Mutex<SubscriptionRuntime>) -> MutexGuard<'_, SubscriptionRuntime> {
    runtime
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

fn lifecycle_allows_item_controls(state: SubscriptionLifecycleState) -> bool {
    matches!(
        state,
        SubscriptionLifecycleState::Active
            | SubscriptionLifecycleState::Suspended
            | SubscriptionLifecycleState::Reattaching
    )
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

/// 链路中断时的补齐批次：为每个已订阅点位产出一条 Bad（值置空）。
///
/// 断线后服务端不再推送，若不补发，上层会继续展示断线前的 Good 值。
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

/// 一次连接会话内的 Subscription 及其全部监控项后台任务。
/// 在 LocalSet 中创建使用：
/// - 创建订阅或任一监控项失败时返回 `Err`，已建订阅随 drop 自动删除，调用方应重连；
/// - 根 `tx` 不被长期持有：监控项全部移除/结束后通道自动关闭，接收端 `recv() == None` 可信；
/// - 单个监控项支持暂停/恢复（SetMonitoringMode）与移除（DeleteMonitoredItems）；
/// - 会话结束前应调用 [`Self::shutdown()`] 标记 Closing/Closed 并校验本地计数归零；
///   直接 Drop 时 [`JoinSet`] 取消全部监控项任务，[`AsyncSubscription`] 的 Drop 会
///   best-effort 向服务端发送 DeleteSubscriptions。
///
/// 注意：open62541 0.12 在断线时监控项数据流通常静默挂起、既不结束也不报错，
/// 因此上层仍必须靠心跳主动判定断线，不能只等 [`Self::join_next()`]。
pub struct SubscriptionSession {
    /// 持有以在关闭/Drop 时发送 DeleteSubscriptions；shutdown() 会显式取出并释放。
    subscription: Option<AsyncSubscription>,
    /// `true` 表示监控项任务因显式移除而正常退出，不算断线。
    tasks: JoinSet<bool>,
    /// 保持事件通道存活：空订阅（0 个监控项）时任务侧没有 sender，
    /// 否则接收端会立刻收到 None 被误判成断线。仅靠 Drop 释放，不读取。
    #[allow(dead_code)]
    keepalive_tx: mpsc::UnboundedSender<PointUpdate>,
    counters: Arc<SubscriptionCounters>,
    options: SubscriptionOptions,
    runtime: Arc<Mutex<SubscriptionRuntime>>,
    item_controls: HashMap<u32, mpsc::UnboundedSender<ItemCommand>>,
}

impl SubscriptionSession {
    /// 运行期统计快照；可在会话存活期间随时读取。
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

    /// 当前会话的订阅管理诊断快照（T7.1）。
    ///
    /// 返回值是纯数据拷贝，调用方可在任意线程/渲染帧中持有，不接触内部锁或句柄。
    pub fn diagnostics(
        &self,
        session_generation: u64,
        server_endpoint: &str,
        server_application_uri: Option<String>,
    ) -> SubscriptionDiagnosticsSnapshot {
        let now_mono_ms = monotonic_now_ms();
        let runtime = lock_runtime(&self.runtime);
        let items: Vec<MonitoredItemSnapshot> = runtime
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
            .collect();
        let paused_item_count = items
            .iter()
            .filter(|item| item.monitoring_mode == MonitoringModeState::Disabled)
            .count();
        let active_item_count = items
            .iter()
            .filter(|item| {
                matches!(
                    item.monitoring_mode,
                    MonitoringModeState::Sampling | MonitoringModeState::Reporting
                )
            })
            .count();
        let faulted_item_count = items.iter().filter(|item| item.is_faulted()).count();
        let monitored_item_count = items.len();

        let subscription = SubscriptionSnapshot {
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
                .map(|last| now_mono_ms.saturating_sub(last)),
            last_notification_wall_rfc3339: runtime.last_notification_wall_rfc3339.clone(),
            last_error: runtime.last_error.clone(),
            items,
        };

        SubscriptionDiagnosticsSnapshot {
            session_generation,
            server_endpoint: server_endpoint.to_owned(),
            server_application_uri,
            captured_at_mono_ms: now_mono_ms,
            captured_at_wall_rfc3339: wall_clock_rfc3339(),
            capabilities: SubscriptionCapabilities::FULL,
            totals: SubscriptionTotals {
                subscription_count: 1,
                monitored_item_count,
                active_item_count,
                paused_item_count,
                faulted_item_count,
                total_notifications: runtime.notification_count,
            },
            session_errors: runtime.session_errors.clone(),
            subscriptions: vec![subscription],
        }
    }

    /// 暂停/恢复单个监控项（`SetMonitoringMode`：Disabled / Reporting）。
    pub async fn set_item_paused(&mut self, monitored_item_id: u32, paused: bool) -> Result<()> {
        {
            let runtime = lock_runtime(&self.runtime);
            anyhow::ensure!(
                lifecycle_allows_item_controls(runtime.lifecycle_state),
                "订阅当前状态不允许暂停/恢复监控项"
            );
            anyhow::ensure!(
                runtime.items.contains_key(&monitored_item_id),
                "监控项 {monitored_item_id} 不存在或已移除"
            );
        }
        let mode = if paused {
            ua::MonitoringMode::DISABLED
        } else {
            ua::MonitoringMode::REPORTING
        };
        let response = match self.subscription.as_ref() {
            Some(subscription) => {
                subscription
                    .set_monitoring_mode(&[monitored_item_id], mode)
                    .await
            }
            None => anyhow::bail!("订阅已关闭"),
        };
        let results = match response {
            Ok(results) => results,
            Err(error) => {
                let message = format!("SetMonitoringMode failed: {error}");
                self.record_item_error(monitored_item_id, None, message.clone());
                anyhow::bail!(message);
            }
        };
        let Some(status) = results.first().cloned() else {
            let message = "SetMonitoringMode returned no result".to_owned();
            self.record_item_error(monitored_item_id, None, message.clone());
            anyhow::bail!(message);
        };
        if !status.is_good() {
            let message = format!(
                "SetMonitoringMode rejected: {} (0x{:08X})",
                status.name(),
                status.raw_code()
            );
            self.record_item_error(monitored_item_id, Some(status.raw_code()), message.clone());
            anyhow::bail!(message);
        }
        let mut runtime = lock_runtime(&self.runtime);
        if let Some(item) = runtime.items.get_mut(&monitored_item_id) {
            item.monitoring_mode = if paused {
                MonitoringModeState::Disabled
            } else {
                MonitoringModeState::Reporting
            };
            item.last_error = None;
        }
        Ok(())
    }

    /// 移除单个监控项（`DeleteMonitoredItems`），并结束对应后台任务。
    pub async fn remove_item(&mut self, monitored_item_id: u32) -> Result<()> {
        let Some(sender) = self.item_controls.get(&monitored_item_id).cloned() else {
            anyhow::bail!("监控项 {monitored_item_id} 不存在或已移除");
        };
        {
            let runtime = lock_runtime(&self.runtime);
            anyhow::ensure!(
                lifecycle_allows_item_controls(runtime.lifecycle_state),
                "订阅当前状态不允许移除监控项"
            );
        }
        let (reply_tx, reply_rx) = oneshot::channel();
        if sender
            .send(ItemCommand::Remove { reply: reply_tx })
            .is_err()
        {
            self.item_controls.remove(&monitored_item_id);
            anyhow::bail!("监控项 {monitored_item_id} 任务已退出");
        }
        let result = reply_rx.await.context("监控项任务未回复删除结果")?;
        if result.is_ok() {
            self.item_controls.remove(&monitored_item_id);
        }
        result
    }

    /// 关闭订阅：标记 Closing/Closed、取消全部监控项任务、释放订阅并校验计数归零。
    pub async fn shutdown(mut self) -> SubscriptionCleanupReport {
        let subscription_id = {
            let mut runtime = lock_runtime(&self.runtime);
            runtime.lifecycle_state = SubscriptionLifecycleState::Closing;
            runtime.subscription_id
        };
        self.item_controls.clear();
        self.tasks.abort_all();
        while self.tasks.join_next().await.is_some() {}
        // 释放 AsyncSubscription：其 Drop 会 best-effort 发送 DeleteSubscriptions。
        drop(self.subscription.take());
        let mut runtime = lock_runtime(&self.runtime);
        runtime.lifecycle_state = SubscriptionLifecycleState::Closed;
        SubscriptionCleanupReport {
            subscription_id,
            remaining_monitored_items: runtime.items.len(),
            remaining_active_handles: runtime.active_handles,
        }
    }

    fn record_item_error(&mut self, monitored_item_id: u32, code: Option<u32>, message: String) {
        let mut runtime = lock_runtime(&self.runtime);
        if let Some(item) = runtime.items.get_mut(&monitored_item_id) {
            item.last_error = Some(DiagnosticError::new(code, message));
        }
    }
}

impl SubscriptionSession {
    /// 按「本地点位 ID + 节点引用」显式配对订阅。
    pub async fn start<N>(
        client: &ClientHandle,
        points: &[(String, N)],
        tx: mpsc::UnboundedSender<PointUpdate>,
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

    /// 同 [`Self::start`]，额外为结构点位提供 schema（值解码为 JSON 文本）。
    pub async fn start_with_schemas<N>(
        client: &ClientHandle,
        points: &[(String, N)],
        tx: mpsc::UnboundedSender<PointUpdate>,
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

    /// 按远程节点身份订阅：只给 NodeId，`point_id` 由 [`PointRegistry`] 反查。
    ///
    /// 这是 DTSP 目标架构的主路径——订阅不再依赖调用方提前配对名字，
    /// 而由 [`ExternalIdentity`](comm_core::ExternalIdentity) 作为唯一真相源：
    /// `NodeId → ExternalIdentity → local_id`。任一节点未映射或映射重复都直接报错，
    /// 不静默退回 NodeId 字符串（否则远端改号会变成"值写到了错误的点位"）。
    pub async fn start_mapped<N>(
        client: &ClientHandle,
        node_ids: &[N],
        mapper: &NodeMapper,
        mapping: &PointRegistry,
        tx: mpsc::UnboundedSender<PointUpdate>,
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
        let mut seen = HashSet::new();

        for node_id in &node_refs {
            let identity = mapper.identity(node_id.as_ua_node_id())?;
            let local_id = mapping
                .local_for(&identity)
                .with_context(|| format!("外部节点 {identity} 未映射到任何本地点位"))?;

            anyhow::ensure!(
                seen.insert(local_id.to_owned()),
                "本地点位 {local_id} 被重复订阅"
            );
            targets.push((local_id.to_owned(), node_id.clone()));
        }

        Self::create(client, &targets, tx, options, Arc::new(HashMap::new())).await
    }

    async fn create(
        client: &ClientHandle,
        points: &[(String, NodeRef)],
        tx: mpsc::UnboundedSender<PointUpdate>,
        options: SubscriptionOptions,
        schemas: Arc<HashMap<String, StructSchema>>,
    ) -> Result<Self> {
        let (response, subscription) = SubscriptionBuilder::default()
            .requested_publishing_interval(Some(options.publishing_interval))
            .requested_lifetime_count(options.lifetime_count)
            .requested_max_keep_alive_count(Some(options.max_keep_alive_count))
            .create(client.raw())
            .await?;
        let subscription_id = subscription.subscription_id().as_u32();
        let publishing_interval_ms = response
            .revised_publishing_interval()
            .map(|interval| u64::try_from(interval.as_millis()).unwrap_or(u64::MAX))
            .unwrap_or_else(|_| {
                u64::try_from(options.publishing_interval.as_millis()).unwrap_or(u64::MAX)
            });
        let lifetime_count = Some(response.revised_lifetime_count());
        let max_keep_alive_count = Some(response.revised_max_keep_alive_count());

        let mut tasks = JoinSet::new();
        let counters = Arc::new(SubscriptionCounters::default());
        let runtime = Arc::new(Mutex::new(SubscriptionRuntime {
            subscription_id,
            publishing_interval_ms,
            lifetime_count,
            max_keep_alive_count,
            publishing_enabled: true,
            lifecycle_state: SubscriptionLifecycleState::Creating,
            notification_count: 0,
            dropped_notifications: 0,
            last_notification_mono_ms: None,
            last_notification_wall_rfc3339: None,
            last_error: None,
            items: BTreeMap::new(),
            active_handles: 0,
            session_errors: Vec::new(),
        }));
        let mut item_controls = HashMap::with_capacity(points.len());

        for (name, node_id) in points {
            let mut request = MonitoredItemCreateRequestBuilder::new([node_id.to_ua_node_id()])
                .sampling_interval(options.sampling_interval)
                .queue_size(options.queue_size)
                .discard_oldest(options.discard_oldest);
            if let Some(deadband) = options.deadband
                && supports_absolute_deadband(client, node_id).await
            {
                request = request.filter(absolute_deadband_filter(deadband));
            }
            let results = AsyncMonitoredItem::create(&subscription, request).await?;
            let Ok::<[_; 1], _>([result]) = results.try_into() else {
                anyhow::bail!("创建监控项返回了意外数量的结果");
            };
            let (create_result, mut monitored_item) = result?;
            let monitored_item_id = create_result
                .monitored_item_id_u32()
                .context("创建监控项未返回有效 id")?;
            let sampling_interval_ms = create_result
                .revised_sampling_interval()
                .map(|interval| u64::try_from(interval.as_millis()).unwrap_or(u64::MAX))
                .unwrap_or_else(|_| {
                    u64::try_from(
                        options
                            .sampling_interval
                            .unwrap_or(options.publishing_interval)
                            .as_millis(),
                    )
                    .unwrap_or(u64::MAX)
                });
            let revised_queue_size = create_result.revised_queue_size();
            let queue_size = if revised_queue_size == 0 {
                options.queue_size
            } else {
                revised_queue_size
            };
            let (command_tx, mut command_rx) = mpsc::unbounded_channel::<ItemCommand>();
            {
                let mut state = lock_runtime(&runtime);
                state.items.insert(
                    monitored_item_id,
                    MonitoredItemRuntime {
                        monitored_item_id,
                        node_id_text: node_id.to_string(),
                        namespace_uri: None,
                        point_path: Some(name.clone()),
                        sampling_interval_ms,
                        queue_size,
                        monitoring_mode: MonitoringModeState::Reporting,
                        last_status_code: 0,
                        last_status_name: "Good".to_owned(),
                        notification_count: 0,
                        last_error: None,
                    },
                );
                state.active_handles += 1;
            }
            item_controls.insert(monitored_item_id, command_tx);

            let guard = ItemHandleGuard {
                runtime: Arc::clone(&runtime),
                monitored_item_id,
            };
            let task_runtime = Arc::clone(&runtime);
            let name = name.clone();
            let tx = tx.clone();
            let counters = Arc::clone(&counters);
            let schema = schemas.get(name.as_str()).cloned();
            tasks.spawn_local(async move {
                let _guard = guard;
                loop {
                    tokio::select! {
                        maybe_value = monitored_item.next() => {
                            let Some(data_value) = maybe_value else {
                                break;
                            };
                            let status = data_value.status();
                            let (status_code, status_name) = match status.as_ref() {
                                Some(code) => (code.raw_code(), code.name().to_owned()),
                                None => (0, "Good".to_owned()),
                            };
                            let quality = status_to_quality(status);
                            counters.record(quality);
                            {
                                let mut state = lock_runtime(&task_runtime);
                                state.notification_count = state.notification_count.saturating_add(1);
                                state.last_notification_mono_ms = Some(monotonic_now_ms());
                                state.last_notification_wall_rfc3339 = wall_clock_rfc3339();
                                if let Some(item) = state.items.get_mut(&monitored_item_id) {
                                    item.notification_count = item.notification_count.saturating_add(1);
                                    item.last_status_code = status_code;
                                    item.last_status_name = status_name;
                                }
                            }
                            let value = data_value.value().map(|variant| {
                                schema
                                    .as_ref()
                                    .and_then(|schema| {
                                        crate::client::structure::decode_structure_variant(variant, schema)
                                    })
                                    .unwrap_or_else(|| variant_to_string(variant))
                            });
                            let update = PointUpdate {
                                point_id: name.clone(),
                                value,
                                quality,
                                source_time: data_value
                                    .source_timestamp()
                                    .and_then(ua_datetime_to_systemtime),
                            };
                            if tx.send(update).is_err() {
                                break;
                            }
                        }
                        command = command_rx.recv() => {
                            match command {
                                Some(ItemCommand::Remove { reply }) => {
                                    match monitored_item.delete().await {
                                        Ok(_) => {
                                            let _ = reply.send(Ok(()));
                                            return true;
                                        }
                                        Err(error) => {
                                            let message = format!("DeleteMonitoredItems failed: {error}");
                                            {
                                                let mut state = lock_runtime(&task_runtime);
                                                if let Some(item) = state.items.get_mut(&monitored_item_id) {
                                                    item.last_error = Some(DiagnosticError::new(None, message.clone()));
                                                }
                                            }
                                            let _ = reply.send(Err(anyhow::anyhow!(message)));
                                        }
                                    }
                                }
                                None => break,
                            }
                        }
                    }
                }
                false
            });
        }

        lock_runtime(&runtime).lifecycle_state = SubscriptionLifecycleState::Active;

        // 会话自身保留一个 clone，空订阅也不会关闭通道；Drop 时随会话一起释放。
        let keepalive_tx = tx.clone();
        drop(tx);

        Ok(Self {
            subscription: Some(subscription),
            tasks,
            keepalive_tx,
            counters,
            options,
            runtime,
            item_controls,
        })
    }

    /// 任一监控项任务**意外**结束即返回结果；显式移除监控项导致的正常退出会被跳过。
    ///
    /// 没有存活任务时挂起等待，避免把空任务集合误报为断线。
    pub async fn join_next(&mut self) -> Option<std::result::Result<(), tokio::task::JoinError>> {
        loop {
            let Some(result) = self.tasks.join_next().await else {
                std::future::pending::<()>().await;
                unreachable!()
            };
            match result {
                // 显式移除监控项属于预期退出，继续等待其它任务。
                Ok(true) => continue,
                Ok(false) => return Some(Ok(())),
                Err(error) => return Some(Err(error)),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn subscription_options_follow_config_and_validate() {
        let config = SubscriptionConfig {
            publishing_interval_ms: 1_000,
            sampling_interval_ms: Some(250),
            queue_size: 10,
            discard_oldest: false,
            lifetime_count: 300,
            max_keep_alive_count: 3,
            deadband: Some(0.5),
        };
        let options = SubscriptionOptions::from_config(Some(&config)).unwrap();
        assert_eq!(options.publishing_interval, Duration::from_millis(1_000));
        assert_eq!(options.sampling_interval, Some(Duration::from_millis(250)));
        assert_eq!(options.queue_size, 10);
        assert!(!options.discard_oldest);
        assert_eq!(options.max_keep_alive_count.get(), 3);
        assert_eq!(options.deadband, Some(0.5));

        assert_eq!(
            SubscriptionOptions::from_config(None).unwrap(),
            SubscriptionOptions::default()
        );

        let invalid = SubscriptionConfig {
            publishing_interval_ms: 0,
            ..config.clone()
        };
        assert!(SubscriptionOptions::from_config(Some(&invalid)).is_err());

        let invalid = SubscriptionConfig {
            max_keep_alive_count: 0,
            ..config.clone()
        };
        assert!(SubscriptionOptions::from_config(Some(&invalid)).is_err());

        for deadband in [-1.0, f64::NAN, f64::INFINITY] {
            let invalid = SubscriptionConfig {
                deadband: Some(deadband),
                ..config.clone()
            };
            assert!(
                SubscriptionOptions::from_config(Some(&invalid)).is_err(),
                "非法 deadband 应被拒绝: {deadband}"
            );
        }
    }

    #[test]
    fn absolute_deadband_filter_sets_trigger_and_value() {
        let filter = absolute_deadband_filter(0.75);
        // SAFETY: 过滤器由本测试构造，字段只读。
        let raw = unsafe { filter.as_ref() };

        assert_eq!(
            raw.trigger,
            UA_DataChangeTrigger::UA_DATACHANGETRIGGER_STATUSVALUE
        );
        assert_eq!(
            raw.deadbandType,
            UA_DeadbandType::UA_DEADBANDTYPE_ABSOLUTE.0
        );
        assert_eq!(raw.deadbandValue, 0.75);
    }

    #[test]
    fn item_action_availability_follows_lifecycle_and_mode() {
        let active = item_action_availability(
            SubscriptionLifecycleState::Active,
            MonitoringModeState::Reporting,
        );
        assert!(active.toggle_pause.enabled);
        assert!(active.remove.enabled);

        let closing = item_action_availability(
            SubscriptionLifecycleState::Closing,
            MonitoringModeState::Reporting,
        );
        assert!(!closing.toggle_pause.enabled);
        assert_eq!(
            closing.toggle_pause.disabled_reason,
            Some("subscription is closed")
        );
        assert!(!closing.remove.enabled);

        let unknown = item_action_availability(
            SubscriptionLifecycleState::Active,
            MonitoringModeState::Unknown,
        );
        assert!(!unknown.toggle_pause.enabled);
        assert_eq!(
            unknown.toggle_pause.disabled_reason,
            Some("monitoring mode unknown")
        );
        assert!(unknown.remove.enabled);
    }
}

// ---------------------------------------------------------------------------
// TransferSubscriptions：安全封装未导出，直调 open62541-sys
// ---------------------------------------------------------------------------

/// 一个订阅的转移结果。
#[derive(Debug, Clone)]
pub struct TransferResult {
    pub subscription_id: u32,
    /// `UA_StatusCode` 原值；`Good` 表示订阅已归属当前会话。
    pub status: u32,
    pub status_name: String,
    /// 服务端仍可重发的通知序号；调用方据此判断断线期间是否丢了通知。
    pub available_sequence_numbers: Vec<u32>,
}

impl TransferResult {
    pub fn is_good(&self) -> bool {
        self.status == open62541_sys::UA_STATUSCODE_GOOD
    }
}

struct TransferContext {
    done: bool,
    status: open62541_sys::UA_StatusCode,
    results: Vec<TransferResult>,
}

unsafe extern "C" fn transfer_callback(
    _client: *mut open62541_sys::UA_Client,
    userdata: *mut std::ffi::c_void,
    _request_id: open62541_sys::UA_UInt32,
    response: *mut std::ffi::c_void,
) {
    use open62541_sys as sys;
    let context = unsafe { &mut *userdata.cast::<TransferContext>() };
    let response = unsafe { &*response.cast::<sys::UA_TransferSubscriptionsResponse>() };
    context.status = response.responseHeader.serviceResult;
    // 响应内存由 open62541 在回调返回后释放，序号必须在这里拷走。
    if !response.results.is_null() {
        for index in 0..response.resultsSize {
            let result = unsafe { &*response.results.add(index) };
            // 空数组时 open62541 用 sentinel 指针（非 null 但未对齐），必须先看长度。
            let sequence_numbers = if result.availableSequenceNumbersSize == 0
                || result.availableSequenceNumbers.is_null()
            {
                Vec::new()
            } else {
                unsafe {
                    std::slice::from_raw_parts(
                        result.availableSequenceNumbers,
                        result.availableSequenceNumbersSize,
                    )
                }
                .to_vec()
            };
            context.results.push(TransferResult {
                // results 与请求的 subscriptionIds 一一对应，由调用方回填 id。
                subscription_id: 0,
                status: result.statusCode,
                status_name: unsafe {
                    std::ffi::CStr::from_ptr(sys::UA_StatusCode_name(result.statusCode))
                }
                .to_string_lossy()
                .into_owned(),
                available_sequence_numbers: sequence_numbers,
            });
        }
    }
    context.done = true;
}

/// 把服务端仍保留的订阅转移到当前会话（`TransferSubscriptions`）。
///
/// 用途是重连后接管原订阅、拿回 `availableSequenceNumbers`，而不是重建订阅。
/// 服务端只允许同一登录用户的新旧会话之间转移。
///
/// 注意：本函数只完成协议层转移。open62541 的客户端订阅结构
/// （`UA_Client_Subscription`）只在内部头文件里，安全封装没有导出「按已有 id
/// 挂载本地订阅」的入口，因此转移成功后本端仍无法自动收发该订阅的通知；
/// `client/run.rs` 的重连路径目前仍是重建订阅。
pub fn transfer_subscriptions(
    client: &mut open62541::Client,
    subscription_ids: &[u32],
    send_initial_values: bool,
    timeout: Duration,
) -> Result<Vec<TransferResult>> {
    use open62541_sys as sys;

    anyhow::ensure!(
        !subscription_ids.is_empty(),
        "TransferSubscriptions 至少需要一个订阅 id"
    );

    let mut request: sys::UA_TransferSubscriptionsRequest = unsafe { std::mem::zeroed() };
    unsafe { sys::UA_TransferSubscriptionsRequest_init(&mut request) };
    request.requestHeader.timeoutHint = u32::try_from(timeout.as_millis()).unwrap_or(u32::MAX);
    request.sendInitialValues = send_initial_values;
    let mut ids = subscription_ids.to_vec();
    request.subscriptionIds = ids.as_mut_ptr();
    request.subscriptionIdsSize = ids.len();

    let mut context = TransferContext {
        done: false,
        status: sys::UA_STATUSCODE_GOOD,
        results: Vec::new(),
    };
    let mut request_id: sys::UA_UInt32 = 0;
    // SAFETY: client 在整个调用期间存活；request 的 ids 缓冲同步编码后即可释放。
    let status = unsafe {
        sys::__UA_Client_AsyncService(
            client.as_mut_ptr(),
            (&raw const request).cast(),
            &sys::UA_TYPES[sys::UA_TYPES_TRANSFERSUBSCRIPTIONSREQUEST as usize],
            Some(transfer_callback),
            &sys::UA_TYPES[sys::UA_TYPES_TRANSFERSUBSCRIPTIONSRESPONSE as usize],
            (&raw mut context).cast(),
            &mut request_id,
        )
    };
    anyhow::ensure!(
        status == sys::UA_STATUSCODE_GOOD,
        "发送 TransferSubscriptions 失败: {}",
        unsafe { std::ffi::CStr::from_ptr(sys::UA_StatusCode_name(status)) }.to_string_lossy()
    );

    let deadline = std::time::Instant::now() + timeout + Duration::from_secs(1);
    while !context.done && std::time::Instant::now() < deadline {
        // SAFETY: 同一线程驱动该客户端；回调只写 context。
        if unsafe { sys::UA_Client_run_iterate(client.as_mut_ptr(), 50) } != sys::UA_STATUSCODE_GOOD
        {
            break;
        }
    }
    anyhow::ensure!(context.done, "等待 TransferSubscriptions 响应超时");
    anyhow::ensure!(
        context.status == sys::UA_STATUSCODE_GOOD,
        "TransferSubscriptions 被拒绝: {}",
        unsafe { std::ffi::CStr::from_ptr(sys::UA_StatusCode_name(context.status)) }
            .to_string_lossy()
    );

    for (result, id) in context.results.iter_mut().zip(subscription_ids.iter()) {
        result.subscription_id = *id;
    }
    Ok(context.results)
}
