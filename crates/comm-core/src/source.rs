//! 数据源抽象与采集合并。
//!
//! 这里只描述「某个东西往 `PointStore` 推点位值」，不涉及任何具体协议：
//! OPC UA 服务端、Modbus 采集器、模拟器实现同一个 [`PointValueSource`]，
//! 生命周期只消费 [`PointUpdateSink`]，不轮询数据源。
//!
//! 放在 `comm-core` 而不是 `comm-opcua`，是因为采集端（Modbus/PLC）不该为了
//! 用一套 trait 去反向依赖 OPC UA 协议层。

use crate::{PointQuality, PointStore, PointValue};
use comm_points::PointsConfig;
use std::{
    collections::HashMap,
    sync::{
        Arc, Mutex, RwLock, RwLockReadGuard,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    thread,
    time::{Duration, SystemTime},
};

/// 数据源要求写入 `PointStore` 的一次点位更新。
#[derive(Debug, Clone)]
pub struct PointValueUpdate {
    pub point_id: String,
    pub value: PointValue,
    /// 本次采样的质量。正常采样为 `Good`；采集失败（超时、异常码、断链）
    /// 用 `Bad` 推同一个点位，让上层看到「这个值已经不新鲜」而不是继续显示旧值。
    pub quality: PointQuality,
    /// 采集侧时间戳（值实际被采集的时刻）。`None` 时由生命周期盖本地接收时间；
    /// `Some` 时作为 SourceTimestamp，使陈旧/缓存样本携带真实采集时间。
    pub source_time: Option<SystemTime>,
}

impl PointValueUpdate {
    pub fn new(point_id: impl Into<String>, value: PointValue) -> Self {
        Self {
            point_id: point_id.into(),
            value,
            quality: PointQuality::Good,
            source_time: None,
        }
    }

    /// 指定质量的更新。
    pub fn with_quality(
        point_id: impl Into<String>,
        value: PointValue,
        quality: PointQuality,
    ) -> Self {
        Self {
            point_id: point_id.into(),
            value,
            quality,
            source_time: None,
        }
    }

    /// 采集侧读失败：沿用上一次的值，只把质量降为 `Bad`。
    pub fn degraded(point_id: impl Into<String>, last_value: PointValue) -> Self {
        Self::with_quality(point_id, last_value, PointQuality::Bad)
    }

    /// 附带采集侧时间戳（值实际被采集的时刻）。
    #[must_use]
    pub fn with_source_time(mut self, source_time: SystemTime) -> Self {
        self.source_time = Some(source_time);
        self
    }
}

/// 数据源运行时可见的上下文。
///
/// 数据源可以读取当前点位配置、配置代次、`PointStore` 和停止标志；
/// 不能直接操作 UA Server。
pub struct SourceRuntimeContext {
    points: Arc<RwLock<PointsConfig>>,
    generation: Arc<AtomicU64>,
    shutdown: Arc<AtomicBool>,
    store: PointStore,
    write_back: Option<crate::WriteBackQueue>,
}

impl SourceRuntimeContext {
    pub fn new(
        points: Arc<RwLock<PointsConfig>>,
        generation: Arc<AtomicU64>,
        shutdown: Arc<AtomicBool>,
        store: PointStore,
    ) -> Self {
        Self {
            points,
            generation,
            shutdown,
            store,
            write_back: None,
        }
    }

    /// 挂上回写通道：上层写入落到 PointStore 后，会在这里排队等设备侧下发。
    #[must_use]
    pub fn with_write_back(mut self, queue: crate::WriteBackQueue) -> Self {
        self.write_back = Some(queue);
        self
    }

    /// 回写通道；设备侧（Modbus 等）每轮取走并下发。
    pub fn write_back(&self) -> Option<&crate::WriteBackQueue> {
        self.write_back.as_ref()
    }

    /// 当前点位配置快照；热重载后读到的就是新配置。
    pub fn points(&self) -> RwLockReadGuard<'_, PointsConfig> {
        self.points.read().unwrap_or_else(|err| err.into_inner())
    }

    /// 点位配置代次；变化时数据源应重置计时/缓存。
    pub fn generation(&self) -> u64 {
        self.generation.load(Ordering::Relaxed)
    }

    pub fn is_shutdown(&self) -> bool {
        self.shutdown.load(Ordering::Relaxed)
    }

    pub fn store(&self) -> &PointStore {
        &self.store
    }
}

/// 数据源把值交给生命周期的出口。
///
/// `send` 返回 `false` 表示生命周期已停止（或消费端不可用），数据源应退出。
pub struct PointUpdateSink {
    handler: Box<dyn FnMut(PointValueUpdate) -> bool + Send>,
}

impl PointUpdateSink {
    pub fn new(handler: impl FnMut(PointValueUpdate) -> bool + Send + 'static) -> Self {
        Self {
            handler: Box::new(handler),
        }
    }

    /// 推送一次更新；返回 `false` 时数据源应停止。
    pub fn send(&mut self, update: PointValueUpdate) -> bool {
        (self.handler)(update)
    }
}

/// 可替换的点位数据源。
///
/// 实现方自己控制发送节奏；生命周期只负责把 `sink` 收到的值写入 `PointStore`，
/// 并保留权限、限值、诊断与订阅逻辑。
pub trait PointValueSource: Send {
    /// 日志与诊断用的数据源名称（可以是运行期配置出来的名字）。
    fn name(&self) -> &str;

    /// 运行数据源直到停止或 `sink.send` 返回 `false`。
    ///
    /// 高频源应先合并同一批点位，只推送最新值，避免无界堆积。
    fn run(&mut self, context: &SourceRuntimeContext, sink: &mut PointUpdateSink);
}

/// 采集侧共享的合并缓存：同一点位只保留最新完整样本（值、质量、可选采集时间）。
#[derive(Default)]
struct Shared {
    latest: Mutex<HashMap<String, PointValueUpdate>>,
    stats: CollectorStats,
}

/// 采集合并统计（诊断用）。
#[derive(Debug, Default)]
pub struct CollectorStats {
    /// 采集侧 publish 的总次数。
    published: AtomicU64,
    /// 被合并掉的次数（publish 时该点位已有未转发的值）。
    coalesced: AtomicU64,
}

impl CollectorStats {
    pub fn published(&self) -> u64 {
        self.published.load(Ordering::Relaxed)
    }

    pub fn coalesced(&self) -> u64 {
        self.coalesced.load(Ordering::Relaxed)
    }
}

/// 采集侧句柄：可克隆、可跨线程，采集回调里直接 `publish`。
#[derive(Clone)]
pub struct CollectorHandle {
    shared: Arc<Shared>,
}

impl CollectorHandle {
    /// 发布一个点位的最新值；不阻塞采集线程（仅短暂持锁写缓存）。
    pub fn publish(&self, point_id: impl Into<String>, value: PointValue) {
        self.publish_inner(point_id.into(), value, PointQuality::Good, None);
    }

    /// 发布带采集侧时间戳的最新值；转发后作为 SourceTimestamp。
    pub fn publish_with_time(
        &self,
        point_id: impl Into<String>,
        value: PointValue,
        source_time: SystemTime,
    ) {
        self.publish_inner(
            point_id.into(),
            value,
            PointQuality::Good,
            Some(source_time),
        );
    }

    /// 发布带质量码与可选采集时间戳的完整样本。
    ///
    /// 同一点位只保留最后一次调用的完整 `(value, quality, source_time)`，避免
    /// 高频合并时把旧时间戳或旧质量拼到新值上。
    pub fn publish_sample(
        &self,
        point_id: impl Into<String>,
        value: PointValue,
        quality: PointQuality,
        source_time: Option<SystemTime>,
    ) {
        self.publish_inner(point_id.into(), value, quality, source_time);
    }

    fn publish_inner(
        &self,
        point_id: String,
        value: PointValue,
        quality: PointQuality,
        source_time: Option<SystemTime>,
    ) {
        let update = PointValueUpdate {
            point_id: point_id.clone(),
            value,
            quality,
            source_time,
        };
        let mut latest = self
            .shared
            .latest
            .lock()
            .unwrap_or_else(|err| err.into_inner());
        if latest.insert(point_id, update).is_some() {
            self.shared.stats.coalesced.fetch_add(1, Ordering::Relaxed);
        }
        self.shared.stats.published.fetch_add(1, Ordering::Relaxed);
    }

    pub fn stats(&self) -> &CollectorStats {
        &self.shared.stats
    }
}

/// 转发式数据源：把 [`CollectorHandle`] 收到的合并结果交给生命周期。
///
/// 用法：
/// ```ignore
/// let (source, handle) = CollectorSource::new("Plc");
/// // 采集线程/回调里：handle.publish("Pressure", PointValue::Double(1.35));
/// run_server_with_source(&opcua, &points, None, None, Box::new(source))?;
/// ```
pub struct CollectorSource {
    name: String,
    shared: Arc<Shared>,
    forward_interval: Duration,
}

impl CollectorSource {
    /// 创建数据源与采集句柄；转发节拍缺省 20ms。
    pub fn new(name: impl Into<String>) -> (Self, CollectorHandle) {
        let shared = Arc::new(Shared::default());
        (
            Self {
                name: name.into(),
                shared: Arc::clone(&shared),
                forward_interval: Duration::from_millis(20),
            },
            CollectorHandle { shared },
        )
    }

    /// 调整转发节拍（高频源可适当放大，让更多值在缓存里合并）。
    pub fn with_forward_interval(mut self, interval: Duration) -> Self {
        self.forward_interval = interval;
        self
    }

    /// 取走当前合并缓存中的完整样本（整表换出，锁内不做 IO）。
    ///
    /// 普通采集直接用 [`PointValueSource::run`] 即可；需要按配置代次过滤/转换
    /// `point_id` 的适配器（如 DTSP 数据源）可自行持有 `CollectorSource` 并调用本方法。
    pub fn drain_pending(&self) -> Vec<PointValueUpdate> {
        let mut latest = self
            .shared
            .latest
            .lock()
            .unwrap_or_else(|err| err.into_inner());
        std::mem::take(&mut *latest).into_values().collect()
    }

    /// 丢弃尚未转发的合并样本，返回丢弃的点位数。
    ///
    /// 用于点位配置 generation 变化时清空旧代次样本，防止旧值落到新映射/新类型点位。
    pub fn discard_pending(&self) -> usize {
        let mut latest = self
            .shared
            .latest
            .lock()
            .unwrap_or_else(|err| err.into_inner());
        let count = latest.len();
        latest.clear();
        count
    }
}

impl PointValueSource for CollectorSource {
    fn name(&self) -> &str {
        &self.name
    }

    fn run(&mut self, context: &SourceRuntimeContext, sink: &mut PointUpdateSink) {
        while !context.is_shutdown() {
            thread::sleep(self.forward_interval);
            for update in self.drain_pending() {
                if !sink.send(update) {
                    return;
                }
            }
        }
    }
}

/// 复合数据源：把多个独立数据源并行跑起来，汇聚到同一个生命周期 sink。
///
/// 适用「不同采集端各喂不同点位」的场景（如 Modbus PLC + OPC UA 客户端 + 模拟器同时
/// 向一个 Server 供值）。每个子源在独立线程运行，经 mpsc 通道把更新汇聚到单一 sink，
/// 由生命周期按到达顺序写入共享 `PointStore`。子源之间互不阻塞；任一子源退出（停止或
/// sink 拒绝）不影响其它子源，全部退出后本复合源返回。
///
/// 注意：这是「并行供值」，不做同一点位的多源冗余仲裁/质量合成——同一点位被多个子源
/// 写入时按到达顺序覆盖，冗余切换策略需另行设计。
pub struct MultiSource {
    name: String,
    children: Vec<Box<dyn PointValueSource>>,
}

impl MultiSource {
    pub fn new(name: impl Into<String>, children: Vec<Box<dyn PointValueSource>>) -> Self {
        Self {
            name: name.into(),
            children,
        }
    }
}

impl PointValueSource for MultiSource {
    fn name(&self) -> &str {
        &self.name
    }

    fn run(&mut self, context: &SourceRuntimeContext, sink: &mut PointUpdateSink) {
        if self.children.is_empty() {
            return;
        }
        let (tx, rx) = std::sync::mpsc::channel::<PointValueUpdate>();
        std::thread::scope(|scope| {
            for mut child in self.children.drain(..) {
                let tx = tx.clone();
                scope.spawn(move || {
                    let mut child_sink = PointUpdateSink::new(move |update| {
                        // 汇聚通道关闭（生命周期停止）时返回 false，让子源退出。
                        tx.send(update).is_ok()
                    });
                    child.run(context, &mut child_sink);
                });
            }
            // 子源各持一份 tx；drop 原始 tx 后，rx 在全部子源结束时断开。
            drop(tx);
            for update in rx {
                if !sink.send(update) {
                    break;
                }
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::{
        CollectorSource, MultiSource, PointUpdateSink, PointValueSource, PointValueUpdate,
        SourceRuntimeContext,
    };
    use crate::{PointQuality, PointStore, PointValue};
    use comm_points::PointsConfig;
    use std::{
        sync::{
            Arc, Mutex, RwLock,
            atomic::{AtomicBool, AtomicU64, Ordering},
        },
        thread,
        time::{Duration, SystemTime},
    };

    fn context(shutdown: Arc<AtomicBool>) -> SourceRuntimeContext {
        let points: PointsConfig = toml::from_str("").expect("空点位配置解析失败");
        SourceRuntimeContext::new(
            Arc::new(RwLock::new(points)),
            Arc::new(AtomicU64::new(0)),
            shutdown,
            PointStore::new(16),
        )
    }

    #[test]
    fn forwards_latest_value_and_coalesces_high_frequency_publishes() {
        let (source, handle) = CollectorSource::new("Plc");
        let mut source = source.with_forward_interval(Duration::from_millis(20));
        let shutdown = Arc::new(AtomicBool::new(false));
        let ctx = context(Arc::clone(&shutdown));

        let received = Arc::new(Mutex::new(Vec::<PointValueUpdate>::new()));
        let sink_received = Arc::clone(&received);
        let mut sink = PointUpdateSink::new(move |update| {
            sink_received.lock().unwrap().push(update);
            true
        });

        // 采集线程高频发布同一点位：转发前应被合并。
        let publisher = {
            let handle = handle.clone();
            thread::spawn(move || {
                for i in 0..200 {
                    handle.publish("Pressure", PointValue::Double(i as f64));
                }
            })
        };
        publisher.join().unwrap();
        assert_eq!(handle.stats().published(), 200);
        assert_eq!(handle.stats().coalesced(), 199);

        let worker = thread::spawn(move || source.run(&ctx, &mut sink));
        thread::sleep(Duration::from_millis(100));
        shutdown.store(true, Ordering::Relaxed);
        worker.join().expect("采集数据源线程异常");

        let updates = received.lock().unwrap();
        assert_eq!(updates.len(), 1, "200 次发布应合并为 1 次转发");
        assert_eq!(updates[0].point_id, "Pressure");
        assert!(matches!(updates[0].value, PointValue::Double(v) if v == 199.0));
        assert_eq!(updates[0].quality, PointQuality::Good);
    }

    #[test]
    fn forward_interval_longer_than_sampling_period_keeps_latest_complete_sample() {
        let (mut source, handle) = CollectorSource::new("Plc");
        source = source.with_forward_interval(Duration::from_millis(30));
        let shutdown = Arc::new(AtomicBool::new(false));
        let store = PointStore::new(16);
        store
            .register("Temperature", PointValue::Double(0.0))
            .unwrap();
        let points: PointsConfig = toml::from_str("").expect("空点位配置解析失败");
        let ctx = SourceRuntimeContext::new(
            Arc::new(RwLock::new(points)),
            Arc::new(AtomicU64::new(0)),
            Arc::clone(&shutdown),
            store.clone(),
        );
        let sink_store = store.clone();
        let mut sink = PointUpdateSink::new(move |update| {
            sink_store
                .update_with_quality_at(
                    &update.point_id,
                    update.value,
                    update.quality,
                    update.source_time,
                )
                .expect("写入测试 PointStore 失败");
            true
        });

        let stats_handle = handle.clone();
        let base = SystemTime::now() - Duration::from_secs(30);
        // 采样周期 5ms 小于转发/发布间隔 30ms：多份样本会在缓存合并后只转发最后一份。
        let producer = thread::spawn(move || {
            for i in 0..8u64 {
                let sampled_at = base + Duration::from_millis(i * 5);
                handle.publish_sample(
                    "Temperature",
                    PointValue::Double(i as f64),
                    PointQuality::Good,
                    Some(sampled_at),
                );
                thread::sleep(Duration::from_millis(5));
            }
        });
        let worker = thread::spawn(move || source.run(&ctx, &mut sink));
        producer.join().expect("采样线程异常");
        thread::sleep(Duration::from_millis(80));
        shutdown.store(true, Ordering::Relaxed);
        worker.join().expect("采集数据源线程异常");

        assert_eq!(stats_handle.stats().published(), 8);
        assert!(
            stats_handle.stats().coalesced() > 0,
            "发布间隔大于采样周期时应发生合并"
        );
        let state = store.get("Temperature").expect("Temperature 应已落库");
        assert!(
            matches!(state.value, PointValue::Double(value) if value == 7.0),
            "应转发最后一次采样值，实际 {:?}",
            state.value
        );
        assert_eq!(
            state.timestamp,
            base + Duration::from_millis(35),
            "应保留最后一次样本的源时间"
        );
        assert!(
            state.received_at_mono.elapsed() < Duration::from_secs(5),
            "落库时按本地接收记录单调时间"
        );
    }

    #[test]
    fn exits_when_sink_rejects() {
        let (source, handle) = CollectorSource::new("Plc");
        let mut source = source.with_forward_interval(Duration::from_millis(5));
        let ctx = context(Arc::new(AtomicBool::new(false)));
        handle.publish("Temperature", PointValue::Double(1.0));
        let mut sink = PointUpdateSink::new(|_| false);
        // sink 返回 false：run 应立即返回，而不是等 shutdown。
        source.run(&ctx, &mut sink);
    }

    #[test]
    fn publish_sample_coalesces_value_quality_and_source_time_as_one_sample() {
        let (source, handle) = CollectorSource::new("Plc");
        let mut source = source.with_forward_interval(Duration::from_millis(5));
        let shutdown = Arc::new(AtomicBool::new(false));
        let ctx = context(Arc::clone(&shutdown));
        let earlier = SystemTime::now() - Duration::from_secs(10);
        let latest = SystemTime::now() - Duration::from_secs(1);

        // 高频发布不同质量/时间：最后保留的必须是最后一份完整样本，不能串值或串时间。
        handle.publish_sample(
            "Pressure",
            PointValue::Double(1.0),
            PointQuality::Good,
            Some(earlier),
        );
        handle.publish_sample(
            "Pressure",
            PointValue::Double(2.0),
            PointQuality::Uncertain,
            Some(earlier),
        );
        handle.publish_sample(
            "Pressure",
            PointValue::Double(2.0),
            PointQuality::Bad,
            Some(latest),
        );
        assert_eq!(handle.stats().published(), 3);
        assert_eq!(handle.stats().coalesced(), 2);

        let received = Arc::new(Mutex::new(Vec::<PointValueUpdate>::new()));
        let sink_received = Arc::clone(&received);
        let mut sink = PointUpdateSink::new(move |update| {
            sink_received.lock().unwrap().push(update);
            true
        });
        let worker = thread::spawn(move || source.run(&ctx, &mut sink));
        thread::sleep(Duration::from_millis(40));
        shutdown.store(true, Ordering::Relaxed);
        worker.join().expect("采集数据源线程异常");

        let updates = received.lock().unwrap();
        assert_eq!(updates.len(), 1);
        assert_eq!(updates[0].point_id, "Pressure");
        assert_eq!(updates[0].value, PointValue::Double(2.0));
        assert_eq!(updates[0].quality, PointQuality::Bad);
        assert_eq!(updates[0].source_time, Some(latest));
    }

    #[test]
    fn discard_pending_drops_unforwarded_samples() {
        let (source, handle) = CollectorSource::new("Plc");
        handle.publish("Temperature", PointValue::Double(25.0));
        handle.publish("Pressure", PointValue::Double(1.2));
        assert_eq!(source.discard_pending(), 2);
        assert!(source.drain_pending().is_empty());
        assert_eq!(handle.stats().published(), 2);
    }

    #[test]
    fn degraded_update_keeps_value_and_marks_bad() {
        let update = PointValueUpdate::degraded("Pressure", PointValue::Double(1.5));
        assert_eq!(update.quality, PointQuality::Bad);
        assert_eq!(update.value, PointValue::Double(1.5));
    }

    #[test]
    fn forwards_acquisition_timestamp() {
        let (source, handle) = CollectorSource::new("Plc");
        let mut source = source.with_forward_interval(Duration::from_millis(5));
        let shutdown = Arc::new(AtomicBool::new(false));
        let ctx = context(Arc::clone(&shutdown));
        let acquired = SystemTime::now() - Duration::from_secs(60);
        handle.publish_with_time("Pressure", PointValue::Double(1.0), acquired);

        let received = Arc::new(Mutex::new(Vec::<PointValueUpdate>::new()));
        let sink_received = Arc::clone(&received);
        let mut sink = PointUpdateSink::new(move |update| {
            sink_received.lock().unwrap().push(update);
            true
        });
        let worker = thread::spawn(move || source.run(&ctx, &mut sink));
        thread::sleep(Duration::from_millis(50));
        shutdown.store(true, Ordering::Relaxed);
        worker.join().expect("采集数据源线程异常");

        let updates = received.lock().unwrap();
        assert_eq!(updates.len(), 1);
        assert_eq!(updates[0].source_time, Some(acquired));
    }

    #[test]
    fn multi_source_aggregates_parallel_children() {
        let (src_a, handle_a) = CollectorSource::new("PlcA");
        let (src_b, handle_b) = CollectorSource::new("PlcB");
        let mut multi = MultiSource::new(
            "Multi",
            vec![
                Box::new(src_a.with_forward_interval(Duration::from_millis(5))),
                Box::new(src_b.with_forward_interval(Duration::from_millis(5))),
            ],
        );
        handle_a.publish("Temperature", PointValue::Double(25.0));
        handle_b.publish("Pressure", PointValue::Double(1.5));

        let shutdown = Arc::new(AtomicBool::new(false));
        let ctx = context(Arc::clone(&shutdown));
        let received = Arc::new(Mutex::new(Vec::<PointValueUpdate>::new()));
        let sink_received = Arc::clone(&received);
        let mut sink = PointUpdateSink::new(move |update| {
            sink_received.lock().unwrap().push(update);
            true
        });
        let worker = thread::spawn(move || multi.run(&ctx, &mut sink));
        thread::sleep(Duration::from_millis(80));
        shutdown.store(true, Ordering::Relaxed);
        worker.join().expect("复合数据源线程异常");

        let updates = received.lock().unwrap();
        let ids: std::collections::HashSet<&str> =
            updates.iter().map(|u| u.point_id.as_str()).collect();
        assert!(ids.contains("Temperature"), "子源 A 的点位应汇聚");
        assert!(ids.contains("Pressure"), "子源 B 的点位应汇聚");
    }

    #[test]
    fn multi_source_exits_when_sink_rejects() {
        let (src, handle) = CollectorSource::new("Plc");
        let mut multi = MultiSource::new(
            "Multi",
            vec![Box::new(
                src.with_forward_interval(Duration::from_millis(5)),
            )],
        );
        handle.publish("Temperature", PointValue::Double(1.0));
        let shutdown = Arc::new(AtomicBool::new(false));
        let ctx = context(Arc::clone(&shutdown));
        // sink 拒绝时置停止标志（与生命周期一致），子源据此退出，复合源不挂起。
        let sink_shutdown = Arc::clone(&shutdown);
        let mut sink = PointUpdateSink::new(move |_| {
            sink_shutdown.store(true, Ordering::Relaxed);
            false
        });
        multi.run(&ctx, &mut sink);
    }
}
