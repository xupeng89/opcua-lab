//! 订阅：监控项创建、事件通道与生命周期管理。

use anyhow::{Context, Result};
use comm_config::SubscriptionConfig;
use comm_core::PointQuality;
use open62541::{
    AsyncClient, AsyncMonitoredItem, AsyncSubscription, DataType as _,
    MonitoredItemCreateRequestBuilder, SubscriptionBuilder, ua,
};
use open62541_sys::{UA_DataChangeTrigger, UA_DeadbandType};
use std::collections::{HashMap, HashSet};
use std::num::NonZeroU32;
use std::sync::{
    Arc,
    atomic::{AtomicU64, Ordering},
};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::sync::mpsc;
use tokio::task::JoinSet;

use crate::client::attributes::StructSchema;
use crate::client::attributes::{read_data_type, read_value_rank};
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
async fn supports_absolute_deadband(client: &AsyncClient, node_id: &ua::NodeId) -> bool {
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
pub struct SubscriptionSnapshot {
    pub monitored_items: usize,
    pub publishing_interval: Duration,
    pub sampling_interval: Option<Duration>,
    pub queue_size: u32,
    pub notifications: u64,
    pub bad_notifications: u64,
    pub last_notification: Option<SystemTime>,
}

/// 链路中断时的补齐批次：为每个已订阅点位产出一条 Bad（值置空）。
///
/// 断线后服务端不再推送，若不补发，上层会继续展示断线前的 Good 值。
pub fn unavailable_updates(points: &[(String, open62541::ua::NodeId)]) -> Vec<PointUpdate> {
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
/// - 根 `tx` 不被长期持有：监控项全部结束后通道自动关闭，接收端 `recv() == None` 可信；
/// - Drop 时 [`JoinSet`] 取消全部监控项任务，[`AsyncSubscription`] 的 Drop 会
///   best-effort 向服务端发送 DeleteSubscriptions。会话结束（含重连）前 drop 即可。
///
/// 注意：open62541 0.12 在断线时监控项数据流通常静默挂起、既不结束也不报错，
/// 因此上层仍必须靠心跳主动判定断线，不能只等 [`Self::join_next()`]。
pub struct SubscriptionSession {
    // 仅为 Drop 时自动发送 DeleteSubscriptions 而持有，不直接读取。
    #[allow(dead_code)]
    subscription: AsyncSubscription,
    tasks: JoinSet<()>,
    /// 保持事件通道存活：空订阅（0 个监控项）时任务侧没有 sender，
    /// 否则接收端会立刻收到 None 被误判成断线。仅靠 Drop 释放，不读取。
    #[allow(dead_code)]
    keepalive_tx: mpsc::UnboundedSender<PointUpdate>,
    counters: Arc<SubscriptionCounters>,
    options: SubscriptionOptions,
    /// 实际建成监控项的数量（配置点位数；任一失败整个会话即报错）。
    monitored_items: usize,
}

impl SubscriptionSession {
    /// 运行期统计快照；可在会话存活期间随时读取。
    pub fn snapshot(&self) -> SubscriptionSnapshot {
        let last_notification_unix_millis = self
            .counters
            .last_notification_unix_millis
            .load(Ordering::Relaxed);

        SubscriptionSnapshot {
            monitored_items: self.monitored_items,
            publishing_interval: self.options.publishing_interval,
            sampling_interval: self.options.sampling_interval,
            queue_size: self.options.queue_size,
            notifications: self.counters.notifications.load(Ordering::Relaxed),
            bad_notifications: self.counters.bad_notifications.load(Ordering::Relaxed),
            last_notification: (last_notification_unix_millis > 0)
                .then(|| UNIX_EPOCH + Duration::from_millis(last_notification_unix_millis)),
        }
    }
}

impl SubscriptionSession {
    /// 按「本地点位 ID + NodeId」显式配对订阅。
    pub async fn start(
        client: &AsyncClient,
        points: &[(String, open62541::ua::NodeId)],
        tx: mpsc::UnboundedSender<PointUpdate>,
        options: SubscriptionOptions,
    ) -> Result<Self> {
        Self::create(client, points, tx, options, Arc::new(HashMap::new())).await
    }

    /// 同 [`Self::start`]，额外为结构点位提供 schema（值解码为 JSON 文本）。
    pub async fn start_with_schemas(
        client: &AsyncClient,
        points: &[(String, open62541::ua::NodeId)],
        tx: mpsc::UnboundedSender<PointUpdate>,
        options: SubscriptionOptions,
        schemas: HashMap<String, StructSchema>,
    ) -> Result<Self> {
        Self::create(client, points, tx, options, Arc::new(schemas)).await
    }

    /// 按远程节点身份订阅：只给 NodeId，`point_id` 由 [`PointRegistry`] 反查。
    ///
    /// 这是 DTSP 目标架构的主路径——订阅不再依赖调用方提前配对名字，
    /// 而由 [`ExternalIdentity`](comm_core::ExternalIdentity) 作为唯一真相源：
    /// `NodeId → ExternalIdentity → local_id`。任一节点未映射或映射重复都直接报错，
    /// 不静默退回 NodeId 字符串（否则远端改号会变成"值写到了错误的点位"）。
    pub async fn start_mapped(
        client: &AsyncClient,
        node_ids: &[open62541::ua::NodeId],
        mapper: &NodeMapper,
        mapping: &PointRegistry,
        tx: mpsc::UnboundedSender<PointUpdate>,
        options: SubscriptionOptions,
    ) -> Result<Self> {
        let mut targets = Vec::with_capacity(node_ids.len());
        let mut seen = HashSet::new();

        for node_id in node_ids {
            let identity = mapper.identity(node_id)?;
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
        client: &AsyncClient,
        points: &[(String, open62541::ua::NodeId)],
        tx: mpsc::UnboundedSender<PointUpdate>,
        options: SubscriptionOptions,
        schemas: Arc<HashMap<String, StructSchema>>,
    ) -> Result<Self> {
        let (_, subscription) = SubscriptionBuilder::default()
            .requested_publishing_interval(Some(options.publishing_interval))
            .requested_lifetime_count(options.lifetime_count)
            .requested_max_keep_alive_count(Some(options.max_keep_alive_count))
            .create(client)
            .await?;
        let mut tasks = JoinSet::new();
        let counters = Arc::new(SubscriptionCounters::default());

        for (name, node_id) in points {
            let mut request = MonitoredItemCreateRequestBuilder::new([node_id.clone()])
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
            let (_, mut monitored_item) = result?;
            let name = name.clone();
            let tx = tx.clone();
            let counters = counters.clone();
            let schema = schemas.get(name.as_str()).cloned();
            tasks.spawn_local(async move {
                while let Some(data_value) = monitored_item.next().await {
                    let quality = status_to_quality(data_value.status());
                    counters.record(quality);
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
            });
        }

        // 会话自身保留一个 clone，空订阅也不会关闭通道；Drop 时随会话一起释放。
        let keepalive_tx = tx.clone();
        drop(tx);

        Ok(Self {
            subscription,
            tasks,
            keepalive_tx,
            counters,
            options,
            monitored_items: points.len(),
        })
    }

    /// 任一监控项任务结束即返回结果；任务集合为空或已全部结束时返回 `None`。
    pub async fn join_next(&mut self) -> Option<std::result::Result<(), tokio::task::JoinError>> {
        self.tasks.join_next().await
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
