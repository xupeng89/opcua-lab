//! DTSP 适配器的数据源、回调句柄与写回线程实现。

use crate::mapping::{Mapping, build_mapping};
use comm_core::source::{
    CollectorHandle, CollectorSource, PointUpdateSink, PointValueSource, SourceRuntimeContext,
};
use comm_core::{PointQuality, PointValue};
use std::collections::HashMap;
use std::fmt;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::thread;
use std::time::{Duration, SystemTime};

/// DTSP 写回调失败原因；适配器会记录日志并向点位发布 `Bad`。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DtspWriteError {
    message: String,
}

impl DtspWriteError {
    pub fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
        }
    }
}

impl fmt::Display for DtspWriteError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.message)
    }
}

impl std::error::Error for DtspWriteError {}

impl From<String> for DtspWriteError {
    fn from(message: String) -> Self {
        Self::new(message)
    }
}

impl From<&str> for DtspWriteError {
    fn from(message: &str) -> Self {
        Self::new(message)
    }
}

/// DTSP 写回回调边界。
///
/// 在适配器独立写回线程中调用；实现方应做短调用或“受理后异步执行”，不要在回调里
/// 同步等待长计算，也不要在回调里执行 OPC UA 网络操作。
pub trait DtspWriteHandler: Send {
    fn apply_write(&mut self, dtsp_id: &str, value: &PointValue) -> Result<(), DtspWriteError>;
}

impl<F> DtspWriteHandler for F
where
    F: FnMut(&str, &PointValue) -> Result<(), DtspWriteError> + Send,
{
    fn apply_write(&mut self, dtsp_id: &str, value: &PointValue) -> Result<(), DtspWriteError> {
        self(dtsp_id, value)
    }
}

#[derive(Debug, Default)]
struct Counters {
    published: AtomicU64,
    invalid_samples: AtomicU64,
    dropped_unknown: AtomicU64,
    discarded_samples: AtomicU64,
    write_applied: AtomicU64,
    write_rejected: AtomicU64,
    write_dropped: AtomicU64,
}

/// DTSP 适配器诊断统计快照。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct DtspStatsSnapshot {
    /// 成功交给合并缓存的样本数（含 `Bad` 降级样本）。
    pub published: u64,
    /// 被 `CollectorSource` 同点位合并覆盖的次数。
    pub coalesced: u64,
    /// 值/类型/长度/枚举/结构字段校验失败并转为 `Bad` 的样本数。
    pub invalid_samples: u64,
    /// 当前映射中不存在的 DTSP ID 样本数（含热重载后已删除点位）。
    pub dropped_unknown: u64,
    /// generation 变化时丢弃的旧代次待转发样本数。
    pub discarded_samples: u64,
    /// 当前已生效映射的点位数。
    pub mapped_points: usize,
    /// 当前已生效映射的 generation；尚未完成首次映射时为 `None`。
    pub mapping_generation: Option<u64>,
    /// DTSP 写回调成功次数。
    pub write_applied: u64,
    /// DTSP 写回调拒绝/失败次数。
    pub write_rejected: u64,
    /// 未映射、只读、类型不符、代次过期或队列清空的写回丢弃次数。
    pub write_dropped: u64,
}

#[derive(Debug, Clone)]
struct CachedSample {
    value: PointValue,
    source_time: Option<SystemTime>,
}

struct DtspShared {
    name: String,
    collector: CollectorHandle,
    mapping: RwLock<Mapping>,
    last_valid: Mutex<HashMap<String, CachedSample>>,
    counters: Counters,
}

impl DtspShared {
    fn stats(&self) -> DtspStatsSnapshot {
        let (mapped_points, mapping_generation) = {
            let mapping = self.mapping.read().unwrap_or_else(|err| err.into_inner());
            (
                mapping.by_point.len(),
                mapping.applied.then_some(mapping.generation),
            )
        };
        DtspStatsSnapshot {
            published: self.counters.published.load(Ordering::Relaxed),
            coalesced: self.collector.stats().coalesced(),
            invalid_samples: self.counters.invalid_samples.load(Ordering::Relaxed),
            dropped_unknown: self.counters.dropped_unknown.load(Ordering::Relaxed),
            discarded_samples: self.counters.discarded_samples.load(Ordering::Relaxed),
            mapped_points,
            mapping_generation,
            write_applied: self.counters.write_applied.load(Ordering::Relaxed),
            write_rejected: self.counters.write_rejected.load(Ordering::Relaxed),
            write_dropped: self.counters.write_dropped.load(Ordering::Relaxed),
        }
    }

    fn mapping_generation(&self) -> Option<u64> {
        let mapping = self.mapping.read().unwrap_or_else(|err| err.into_inner());
        mapping.applied.then_some(mapping.generation)
    }

    fn mapping_matches(&self, generation: u64, point_id: &str, dtsp_id: &str) -> bool {
        let mapping = self.mapping.read().unwrap_or_else(|err| err.into_inner());
        mapping.applied
            && mapping.generation == generation
            && mapping
                .by_point
                .get(point_id)
                .is_some_and(|point| point.dtsp_id == dtsp_id)
    }

    fn lookup_for_write(
        &self,
        generation: u64,
        point_id: &str,
    ) -> Option<Arc<crate::mapping::MappedPoint>> {
        let mapping = self.mapping.read().unwrap_or_else(|err| err.into_inner());
        if !mapping.applied || mapping.generation != generation {
            return None;
        }
        mapping.by_point.get(point_id).cloned()
    }

    /// 重建当前 generation 的映射，清空旧代次样本并按新配置重置最近有效值缓存。
    fn rebuild_mapping(
        &self,
        collector: &CollectorSource,
        context: &SourceRuntimeContext,
        generation: u64,
    ) {
        // 锁顺序固定：mapping(write) -> collector -> last_valid；
        // 回调线程持有 mapping(read) 时也按 last_valid -> collector 进入，不会反转。
        let mut mapping = self.mapping.write().unwrap_or_else(|err| err.into_inner());
        let discarded = collector.discard_pending();
        if discarded > 0 {
            self.counters
                .discarded_samples
                .fetch_add(discarded as u64, Ordering::Relaxed);
            comm_core::log_out!(
                "[Source:{}] 热重载丢弃 {} 个旧代次待转发样本",
                self.name,
                discarded
            );
        }

        let points = context.points();
        let rebuilt = build_mapping(generation, &points);
        drop(points);

        let mut cache = self
            .last_valid
            .lock()
            .unwrap_or_else(|err| err.into_inner());
        cache.clear();

        match rebuilt {
            Ok(new_mapping) => {
                for point in new_mapping.by_point.values() {
                    match context.store().get(&point.point_id) {
                        Ok(state) => {
                            cache.insert(
                                point.point_id.clone(),
                                CachedSample {
                                    value: state.value,
                                    // 初始/既有存储值不是 DTSP 样本；降级为 Bad 时若没有
                                    // 有效样本时间，由生命周期回退为失败检测本地时间。
                                    source_time: None,
                                },
                            );
                        }
                        Err(error) => {
                            comm_core::log_err!(
                                "[Source:{}] 点位 {} 缺少可缓存的当前值: {error}",
                                self.name,
                                point.point_id
                            );
                        }
                    }
                }
                comm_core::log_out!(
                    "[Source:{}] DTSP 映射已生效：generation={}, 点位数={}",
                    self.name,
                    generation,
                    new_mapping.by_point.len()
                );
                *mapping = new_mapping;
            }
            Err(error) => {
                comm_core::log_err!(
                    "[Source:{}] DTSP 映射重建失败（generation={}）: {error}",
                    self.name,
                    generation
                );
                *mapping = Mapping::empty(generation);
            }
        }
        drop(cache);
        drop(mapping);
    }

    fn publish_sample(
        &self,
        dtsp_id: &str,
        value: PointValue,
        quality: PointQuality,
        source_time: Option<SystemTime>,
    ) {
        let mapping = self.mapping.read().unwrap_or_else(|err| err.into_inner());
        let Some(mapped) = mapping.by_dtsp.get(dtsp_id) else {
            self.counters
                .dropped_unknown
                .fetch_add(1, Ordering::Relaxed);
            if mapping.applied {
                comm_core::log_err!(
                    "[Source:{}] 忽略未映射或已删除的 DTSP 点位: {dtsp_id}",
                    self.name
                );
            }
            return;
        };

        if let Err(reason) = mapped.validate(&value) {
            self.counters
                .invalid_samples
                .fetch_add(1, Ordering::Relaxed);
            comm_core::log_err!(
                "[Source:{}] DTSP 样本映射失败 {}（dtsp_id={}）: {reason}",
                self.name,
                mapped.point_id,
                dtsp_id
            );
            let cached = self
                .last_valid
                .lock()
                .unwrap_or_else(|err| err.into_inner())
                .get(&mapped.point_id)
                .cloned();
            if let Some(cached) = cached {
                self.collector.publish_sample(
                    mapped.point_id.clone(),
                    cached.value,
                    PointQuality::Bad,
                    cached.source_time,
                );
                self.counters.published.fetch_add(1, Ordering::Relaxed);
            }
            return;
        }

        if quality != PointQuality::Bad {
            self.last_valid
                .lock()
                .unwrap_or_else(|err| err.into_inner())
                .insert(
                    mapped.point_id.clone(),
                    CachedSample {
                        value: value.clone(),
                        source_time,
                    },
                );
        }

        match (quality, source_time) {
            (PointQuality::Good, None) => {
                self.collector.publish(mapped.point_id.clone(), value);
            }
            (PointQuality::Good, Some(source_time)) => {
                self.collector
                    .publish_with_time(mapped.point_id.clone(), value, source_time);
            }
            (quality, source_time) => {
                self.collector
                    .publish_sample(mapped.point_id.clone(), value, quality, source_time);
            }
        }
        self.counters.published.fetch_add(1, Ordering::Relaxed);
    }

    fn publish_bad(&self, dtsp_id: &str) {
        let mapping = self.mapping.read().unwrap_or_else(|err| err.into_inner());
        let Some(mapped) = mapping.by_dtsp.get(dtsp_id) else {
            self.counters
                .dropped_unknown
                .fetch_add(1, Ordering::Relaxed);
            if mapping.applied {
                comm_core::log_err!(
                    "[Source:{}] 忽略未映射或已删除的 DTSP 降级事件: {dtsp_id}",
                    self.name
                );
            }
            return;
        };
        self.enqueue_bad_locked(mapped);
    }

    fn publish_bad_if_mapped(
        &self,
        generation: u64,
        point_id: &str,
        expected_dtsp_id: &str,
    ) -> bool {
        let mapping = self.mapping.read().unwrap_or_else(|err| err.into_inner());
        if !mapping.applied || mapping.generation != generation {
            return false;
        }
        let Some(mapped) = mapping.by_point.get(point_id) else {
            return false;
        };
        if mapped.dtsp_id != expected_dtsp_id {
            return false;
        }
        self.enqueue_bad_locked(mapped);
        true
    }

    fn enqueue_bad_locked(&self, mapped: &crate::mapping::MappedPoint) {
        let cached = self
            .last_valid
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .get(&mapped.point_id)
            .cloned();
        let Some(cached) = cached else {
            self.counters
                .invalid_samples
                .fetch_add(1, Ordering::Relaxed);
            comm_core::log_err!(
                "[Source:{}] 点位 {} 没有可保留的最近有效值，无法发布 Bad",
                self.name,
                mapped.point_id
            );
            return;
        };
        self.collector.publish_sample(
            mapped.point_id.clone(),
            cached.value,
            PointQuality::Bad,
            cached.source_time,
        );
        self.counters.published.fetch_add(1, Ordering::Relaxed);
    }
}

/// 供 DTSP 仿真核心/回调线程使用的发布句柄（可克隆、可跨线程）。
///
/// `publish*` 只短暂持锁写合并缓存，不做 OPC UA 网络操作；同一点位高频更新只保留
/// 最后一份完整 `(value, quality, source_time)` 样本。
#[derive(Clone)]
pub struct DtspHandle {
    shared: Arc<DtspShared>,
}

impl DtspHandle {
    /// 发布 Good 质量、无 DTSP 样本时间的点位值。
    pub fn publish(&self, dtsp_id: impl AsRef<str>, value: PointValue) {
        self.shared
            .publish_sample(dtsp_id.as_ref(), value, PointQuality::Good, None);
    }

    /// 发布 Good 质量、带 DTSP 样本时间的点位值（成为 UA SourceTimestamp）。
    pub fn publish_with_time(
        &self,
        dtsp_id: impl AsRef<str>,
        value: PointValue,
        source_time: SystemTime,
    ) {
        self.shared.publish_sample(
            dtsp_id.as_ref(),
            value,
            PointQuality::Good,
            Some(source_time),
        );
    }

    /// 发布带质量码与可选 DTSP 样本时间的完整样本。
    ///
    /// 值仍按当前点位映射校验；`Bad` 样本不会更新“最近有效值”缓存。DTSP 断线/采集
    /// 失败的推荐入口是 [`DtspHandle::publish_bad`]，它保留最近有效值与源时间。
    pub fn publish_with_quality(
        &self,
        dtsp_id: impl AsRef<str>,
        value: PointValue,
        quality: PointQuality,
        source_time: Option<SystemTime>,
    ) {
        self.shared
            .publish_sample(dtsp_id.as_ref(), value, quality, source_time);
    }

    /// 采集失败/断线降级：保留最近有效值并发布 `Bad`（时间戳沿用该有效样本的源时间；
    /// 当前代次尚无有效样本时回退到失败检测的本地时间）。
    pub fn publish_bad(&self, dtsp_id: impl AsRef<str>) {
        self.shared.publish_bad(dtsp_id.as_ref());
    }

    /// 适配器诊断统计快照。
    pub fn stats(&self) -> DtspStatsSnapshot {
        self.shared.stats()
    }
}

/// DTSP 点位数据源适配器，实现 [`PointValueSource`]。
pub struct DtspSource {
    name: String,
    collector: Option<CollectorSource>,
    shared: Arc<DtspShared>,
    write_handler: Box<dyn DtspWriteHandler>,
    forward_interval: Duration,
}

impl DtspSource {
    /// 创建适配器与发布句柄；转发/写回轮询节拍缺省 20ms。
    pub fn new<H>(name: impl Into<String>, handler: H) -> (Self, DtspHandle)
    where
        H: DtspWriteHandler + 'static,
    {
        let name = name.into();
        let (collector, collector_handle) = CollectorSource::new(name.clone());
        let shared = Arc::new(DtspShared {
            name: name.clone(),
            collector: collector_handle,
            mapping: RwLock::new(Mapping::pending()),
            last_valid: Mutex::new(HashMap::new()),
            counters: Counters::default(),
        });
        (
            Self {
                name,
                collector: Some(collector),
                shared: Arc::clone(&shared),
                write_handler: Box::new(handler),
                forward_interval: Duration::from_millis(20),
            },
            DtspHandle { shared },
        )
    }

    /// 调整转发与写回轮询节拍（不影响回调线程发布；高频源合并窗口随之变化）。
    pub fn with_forward_interval(mut self, interval: Duration) -> Self {
        self.forward_interval = interval;
        self
    }

    fn write_worker(
        shared: &DtspShared,
        handler: &mut dyn DtspWriteHandler,
        context: &SourceRuntimeContext,
        interval: Duration,
        stop: &AtomicBool,
    ) {
        let mut seen_generation: Option<u64> = None;
        while !context.is_shutdown() && !stop.load(Ordering::Relaxed) {
            let generation = context.generation();
            if seen_generation != Some(generation) {
                let discarded = context
                    .write_back()
                    .map(|queue| queue.drain().len())
                    .unwrap_or(0);
                if discarded > 0 {
                    shared
                        .counters
                        .write_dropped
                        .fetch_add(discarded as u64, Ordering::Relaxed);
                    comm_core::log_err!(
                        "[Source:{}] 热重载丢弃 {} 个旧代次写回请求",
                        shared.name,
                        discarded
                    );
                }
                seen_generation = Some(generation);
            }

            if shared.mapping_generation() != Some(generation) {
                thread::sleep(interval);
                continue;
            }

            let requests = context
                .write_back()
                .map(|queue| queue.drain())
                .unwrap_or_default();
            let mut iter = requests.into_iter();
            while let Some(request) = iter.next() {
                if context.is_shutdown() || stop.load(Ordering::Relaxed) {
                    break;
                }
                if context.generation() != generation {
                    let remaining = 1 + iter.len();
                    shared
                        .counters
                        .write_dropped
                        .fetch_add(remaining as u64, Ordering::Relaxed);
                    break;
                }

                let Some(mapped) = shared.lookup_for_write(generation, &request.point_id) else {
                    shared
                        .counters
                        .write_dropped
                        .fetch_add(1, Ordering::Relaxed);
                    comm_core::log_err!(
                        "[Source:{}] 丢弃未映射或已删除点位的写回: {}",
                        shared.name,
                        request.point_id
                    );
                    continue;
                };
                if !mapped.writable {
                    shared
                        .counters
                        .write_dropped
                        .fetch_add(1, Ordering::Relaxed);
                    comm_core::log_err!(
                        "[Source:{}] 丢弃只读点位的写回: {}",
                        shared.name,
                        request.point_id
                    );
                    continue;
                }
                if let Err(reason) = mapped.validate_write(&request.value) {
                    shared
                        .counters
                        .write_dropped
                        .fetch_add(1, Ordering::Relaxed);
                    comm_core::log_err!(
                        "[Source:{}] 丢弃类型不匹配或越界的写回 {}: {reason}",
                        shared.name,
                        request.point_id
                    );
                    continue;
                }
                if !shared.mapping_matches(generation, &request.point_id, &mapped.dtsp_id) {
                    shared
                        .counters
                        .write_dropped
                        .fetch_add(1, Ordering::Relaxed);
                    continue;
                }

                match handler.apply_write(&mapped.dtsp_id, &request.value) {
                    Ok(()) => {
                        shared
                            .counters
                            .write_applied
                            .fetch_add(1, Ordering::Relaxed);
                    }
                    Err(error) => {
                        shared
                            .counters
                            .write_rejected
                            .fetch_add(1, Ordering::Relaxed);
                        comm_core::log_err!(
                            "[Source:{}] DTSP 写回被拒绝 {}（dtsp_id={}）: {error}",
                            shared.name,
                            request.point_id,
                            mapped.dtsp_id
                        );
                        shared.publish_bad_if_mapped(
                            generation,
                            &request.point_id,
                            &mapped.dtsp_id,
                        );
                    }
                }
            }
            thread::sleep(interval);
        }
    }
}

impl PointValueSource for DtspSource {
    fn name(&self) -> &str {
        &self.name
    }

    fn run(&mut self, context: &SourceRuntimeContext, sink: &mut PointUpdateSink) {
        let Some(collector) = self.collector.take() else {
            comm_core::log_err!("[Source:{}] DTSP 数据源不可重复运行", self.name);
            return;
        };
        let shared = Arc::clone(&self.shared);
        let handler = self.write_handler.as_mut();
        let interval = self.forward_interval;
        let stop_worker = AtomicBool::new(false);

        thread::scope(|scope| {
            let worker_shared = Arc::clone(&shared);
            let worker_stop = &stop_worker;
            scope.spawn(move || {
                Self::write_worker(&worker_shared, handler, context, interval, worker_stop);
            });

            let mut applied_generation: Option<u64> = None;
            while !context.is_shutdown() {
                let generation = context.generation();
                if applied_generation != Some(generation) {
                    shared.rebuild_mapping(&collector, context, generation);
                    applied_generation = Some(generation);
                }

                for update in collector.drain_pending() {
                    if !sink.send(update) {
                        stop_worker.store(true, Ordering::Relaxed);
                        return;
                    }
                }
                thread::sleep(interval);
            }
            stop_worker.store(true, Ordering::Relaxed);
        });
    }
}

#[cfg(test)]
mod tests {
    use super::{DtspHandle, DtspSource, DtspWriteError};
    use comm_core::source::{PointUpdateSink, PointValueSource, SourceRuntimeContext};
    use comm_core::{
        PointQuality, PointStore, PointValue, PointWriteRequest, StructureField,
        StructureFieldValue, StructureValue, WriteBackQueue,
    };
    use comm_points::{PointsConfig, validate_points};
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
    use std::sync::{Arc, Mutex, RwLock, mpsc};
    use std::thread::{self, JoinHandle};
    use std::time::{Duration, SystemTime};

    const INTERVAL: Duration = Duration::from_millis(10);

    fn validated_points(toml: &str) -> PointsConfig {
        let config: PointsConfig = toml::from_str(toml).expect("测试点位 TOML 解析失败");
        let config = config.expand_structs().expect("测试点位结构体展开失败");
        validate_points(&config).expect("测试点位配置校验失败");
        config
    }

    fn wait_until(label: &str, mut condition: impl FnMut() -> bool) {
        let deadline = std::time::Instant::now() + Duration::from_secs(3);
        while !condition() {
            assert!(std::time::Instant::now() < deadline, "等待超时: {label}");
            thread::sleep(Duration::from_millis(2));
        }
    }

    struct Harness {
        points: Arc<RwLock<PointsConfig>>,
        generation: Arc<AtomicU64>,
        shutdown: Arc<AtomicBool>,
        queue: WriteBackQueue,
        handle: DtspHandle,
        rx: mpsc::Receiver<comm_core::PointValueUpdate>,
        worker: Option<JoinHandle<()>>,
    }

    impl Harness {
        fn start<H>(points: PointsConfig, store: PointStore, handler: H) -> Self
        where
            H: super::DtspWriteHandler + 'static,
        {
            Self::start_with_interval(points, store, handler, INTERVAL)
        }

        fn start_with_interval<H>(
            points: PointsConfig,
            store: PointStore,
            handler: H,
            interval: Duration,
        ) -> Self
        where
            H: super::DtspWriteHandler + 'static,
        {
            let points = Arc::new(RwLock::new(points));
            let generation = Arc::new(AtomicU64::new(0));
            let shutdown = Arc::new(AtomicBool::new(false));
            let queue = WriteBackQueue::new();
            let (mut source, handle) = DtspSource::new("DTSP", handler);
            source = source.with_forward_interval(interval);
            assert_eq!(source.name(), "DTSP");

            let (tx, rx) = mpsc::channel();
            let worker_points = Arc::clone(&points);
            let worker_generation = Arc::clone(&generation);
            let worker_shutdown = Arc::clone(&shutdown);
            let worker_store = store.clone();
            let worker_queue = queue.clone();
            let mut sink = PointUpdateSink::new(move |update| tx.send(update).is_ok());
            let worker = thread::spawn(move || {
                let context = SourceRuntimeContext::new(
                    worker_points,
                    worker_generation,
                    worker_shutdown,
                    worker_store,
                )
                .with_write_back(worker_queue);
                source.run(&context, &mut sink);
            });
            let harness = Self {
                points,
                generation,
                shutdown,
                queue,
                handle,
                rx,
                worker: Some(worker),
            };
            harness.wait_generation(0, None);
            harness
        }

        fn wait_generation(&self, generation: u64, mapped_points: Option<usize>) {
            wait_until("映射 generation 生效", || {
                let stats = self.handle.stats();
                stats.mapping_generation == Some(generation)
                    && mapped_points.is_none_or(|expected| stats.mapped_points == expected)
            });
        }

        fn replace_points(&self, next: PointsConfig) {
            *self.points.write().unwrap() = next;
            self.generation.fetch_add(1, Ordering::Relaxed);
        }

        fn recv_for(&self, point_id: &str, timeout: Duration) -> comm_core::PointValueUpdate {
            let deadline = std::time::Instant::now() + timeout;
            loop {
                let remaining = deadline.saturating_duration_since(std::time::Instant::now());
                let update = self
                    .rx
                    .recv_timeout(remaining)
                    .unwrap_or_else(|error| panic!("等待点位 {point_id} 更新失败: {error}"));
                if update.point_id == point_id {
                    return update;
                }
            }
        }

        fn clear_updates(&self) {
            while self.rx.try_recv().is_ok() {}
        }
    }

    impl Drop for Harness {
        fn drop(&mut self) {
            self.shutdown.store(true, Ordering::Relaxed);
            if let Some(worker) = self.worker.take() {
                worker.join().expect("DTSP 数据源线程异常");
            }
        }
    }

    fn single_point_config(
        point_name: &str,
        data_type: &str,
        initial: &str,
        access: &str,
        dtsp_id: &str,
    ) -> String {
        format!(
            r#"[[objects]]
id = "Process"
browse_name = "Process"
display_name = "Process"

[[points]]
id = "{point_name}"
parent = "Process"
browse_name = "{point_name}"
display_name = "{point_name}"
point_kind = "{kind}"
data_type = "{data_type}"
initial_value = {initial}
access = "{access}"

[points.dtsp]
id = "{dtsp_id}"
"#,
            kind = if access == "read_only" {
                "telemetry"
            } else {
                "setpoint"
            },
        )
    }

    fn store_with(entries: &[(&str, PointValue)]) -> PointStore {
        let store = PointStore::new(16);
        for (id, value) in entries {
            store.register((*id).to_owned(), value.clone()).unwrap();
        }
        store
    }

    #[test]
    fn forwards_latest_complete_sample_and_coalesces_high_frequency_publishes() {
        let config = validated_points(&single_point_config(
            "Temperature",
            "double",
            "25.0",
            "read_only",
            "line.temp",
        ));
        let store = store_with(&[("Temperature", PointValue::Double(25.0))]);
        let harness = Harness::start_with_interval(
            config,
            store,
            |_: &str, _: &PointValue| Ok::<(), DtspWriteError>(()),
            Duration::from_millis(60),
        );

        let earliest = SystemTime::now() - Duration::from_secs(120);
        for index in 0..200 {
            harness.handle.publish_with_time(
                "line.temp",
                PointValue::Double(index as f64),
                earliest + Duration::from_secs(index),
            );
        }
        let stats = harness.handle.stats();
        assert_eq!(stats.published, 200);
        assert_eq!(stats.coalesced, 199, "同一转发窗口内高频样本应合并");

        let update = harness.recv_for("Temperature", Duration::from_secs(2));
        assert_eq!(update.value, PointValue::Double(199.0));
        assert_eq!(update.quality, PointQuality::Good);
        assert_eq!(
            update.source_time,
            Some(earliest + Duration::from_secs(199))
        );
        assert_eq!(harness.handle.stats().mapped_points, 1);
    }

    #[test]
    fn bad_quality_retains_last_valid_value_and_recovers_with_new_sample() {
        let config = validated_points(&format!(
            "{}\n{}",
            single_point_config("Temperature", "double", "25.0", "read_only", "line.temp"),
            r#"[[points]]
id = "Pressure"
parent = "Process"
browse_name = "Pressure"
display_name = "Pressure"
point_kind = "telemetry"
data_type = "double"
initial_value = 1.2
access = "read_only"

[points.dtsp]
id = "line.pressure"
"#
        ));
        let store = store_with(&[
            ("Temperature", PointValue::Double(25.0)),
            ("Pressure", PointValue::Double(1.2)),
        ]);
        let harness = Harness::start(config, store, |_: &str, _: &PointValue| {
            Ok::<(), DtspWriteError>(())
        });

        let t1 = SystemTime::now() - Duration::from_secs(30);
        harness
            .handle
            .publish_with_time("line.temp", PointValue::Double(31.5), t1);
        let update = harness.recv_for("Temperature", Duration::from_secs(1));
        assert_eq!(update.value, PointValue::Double(31.5));
        assert_eq!(update.quality, PointQuality::Good);
        assert_eq!(update.source_time, Some(t1));

        harness.handle.publish_bad("line.temp");
        let update = harness.recv_for("Temperature", Duration::from_secs(1));
        assert_eq!(
            update.value,
            PointValue::Double(31.5),
            "Bad 应保留最近有效值"
        );
        assert_eq!(update.quality, PointQuality::Bad);
        assert_eq!(update.source_time, Some(t1), "Bad 应沿用有效样本源时间");

        // 当前代次从未有有效样本：保留初始值，不回退伪造成 DTSP 样本时间。
        harness.handle.publish_bad("line.pressure");
        let update = harness.recv_for("Pressure", Duration::from_secs(1));
        assert_eq!(update.value, PointValue::Double(1.2));
        assert_eq!(update.quality, PointQuality::Bad);
        assert_eq!(update.source_time, None);

        let t2 = SystemTime::now() - Duration::from_secs(5);
        harness
            .handle
            .publish_with_time("line.temp", PointValue::Double(32.0), t2);
        let update = harness.recv_for("Temperature", Duration::from_secs(1));
        assert_eq!(update.value, PointValue::Double(32.0));
        assert_eq!(update.quality, PointQuality::Good);
        assert_eq!(update.source_time, Some(t2));
    }

    #[test]
    fn invalid_samples_publish_bad_without_overwriting_last_valid_value() {
        let config = validated_points(
            r#"[[objects]]
id = "Process"
browse_name = "Process"
display_name = "Process"

[[enums]]
id = "ProcessMode"
display_name = "过程模式"
variants = [
  { name = "Idle", value = 0 },
  { name = "Running", value = 1 },
  { name = "Fault", value = 2 },
]

[[points]]
id = "Temperature"
parent = "Process"
browse_name = "Temperature"
display_name = "Temperature"
point_kind = "telemetry"
data_type = "double"
initial_value = 25.0
access = "read_only"

[points.dtsp]
id = "line.temp"

[[points]]
id = "RunMode"
parent = "Process"
browse_name = "RunMode"
display_name = "RunMode"
point_kind = "setpoint"
data_type = "enum"
enum_type = "ProcessMode"
initial_value = "Idle"
access = "read_write"

[points.dtsp]
id = "line.mode"

[[points]]
id = "Trend"
parent = "Process"
browse_name = "Trend"
display_name = "Trend"
point_kind = "telemetry"
data_type = "double_array"
initial_value = [1.0, 2.0]
access = "read_only"

[points.dtsp]
id = "line.trend"
"#,
        );
        let store = store_with(&[
            ("Temperature", PointValue::Double(25.0)),
            ("RunMode", PointValue::Int32(0)),
            ("Trend", PointValue::DoubleArray(vec![1.0, 2.0])),
        ]);
        let harness = Harness::start(config, store, |_: &str, _: &PointValue| {
            Ok::<(), DtspWriteError>(())
        });

        // 类型不匹配：不写入错误变体，发布 Bad 并保留缓存值。
        harness.handle.publish("line.temp", PointValue::Int32(99));
        let update = harness.recv_for("Temperature", Duration::from_secs(1));
        assert_eq!(update.value, PointValue::Double(25.0));
        assert_eq!(update.quality, PointQuality::Bad);

        // 枚举：合法码 Good，未知码 Bad 且不覆盖上次有效值。
        harness.handle.publish("line.mode", PointValue::Int32(1));
        let update = harness.recv_for("RunMode", Duration::from_secs(1));
        assert_eq!(update.value, PointValue::Int32(1));
        assert_eq!(update.quality, PointQuality::Good);
        harness.handle.publish("line.mode", PointValue::Int32(99));
        let update = harness.recv_for("RunMode", Duration::from_secs(1));
        assert_eq!(update.value, PointValue::Int32(1));
        assert_eq!(update.quality, PointQuality::Bad);

        // 数组：长度/有限性错误不截断、不补零，整体发布 Bad。
        harness
            .handle
            .publish("line.trend", PointValue::DoubleArray(vec![3.0, 4.0]));
        let update = harness.recv_for("Trend", Duration::from_secs(1));
        assert_eq!(update.quality, PointQuality::Good);
        harness
            .handle
            .publish("line.trend", PointValue::DoubleArray(vec![5.0, 6.0, 7.0]));
        let update = harness.recv_for("Trend", Duration::from_secs(1));
        assert_eq!(update.value, PointValue::DoubleArray(vec![3.0, 4.0]));
        assert_eq!(update.quality, PointQuality::Bad);
        harness
            .handle
            .publish("line.trend", PointValue::DoubleArray(vec![f64::NAN, 1.0]));
        let update = harness.recv_for("Trend", Duration::from_secs(1));
        assert_eq!(update.value, PointValue::DoubleArray(vec![3.0, 4.0]));
        assert_eq!(update.quality, PointQuality::Bad);

        assert_eq!(harness.handle.stats().invalid_samples, 4);
    }

    #[test]
    fn structure_mapping_validates_field_order_and_enum_codes() {
        let config = validated_points(
            r#"[[objects]]
id = "Process"
browse_name = "Process"
display_name = "Process"

[[enums]]
id = "ValveFault"
display_name = "阀门故障"
variants = [
  { name = "None", value = 0 },
  { name = "Stuck", value = 1 },
]

[[struct_types]]
id = "ValveDiagType"
display_name = "阀门诊断"
fields = [
  { name = "Open", data_type = "boolean" },
  { name = "Position", data_type = "double" },
  { name = "FaultCode", data_type = "enum", enum_type = "ValveFault" },
]

[[points]]
id = "ValveDiag"
parent = "Process"
browse_name = "ValveDiag"
display_name = "ValveDiag"
point_kind = "telemetry"
data_type = "structure"
struct_type = "ValveDiagType"
initial_value = { Open = true, Position = 1.5, FaultCode = "None" }
access = "read_only"

[points.dtsp]
id = "line.valve.diag"
"#,
        );
        let initial = PointValue::Structure(StructureValue {
            fields: vec![
                StructureField {
                    name: "Open".into(),
                    value: StructureFieldValue::Boolean(true),
                },
                StructureField {
                    name: "Position".into(),
                    value: StructureFieldValue::Double(1.5),
                },
                StructureField {
                    name: "FaultCode".into(),
                    value: StructureFieldValue::Int32(0),
                },
            ],
        });
        let store = store_with(&[("ValveDiag", initial.clone())]);
        let harness = Harness::start(config, store, |_: &str, _: &PointValue| {
            Ok::<(), DtspWriteError>(())
        });

        let valid = PointValue::Structure(StructureValue {
            fields: vec![
                StructureField {
                    name: "Open".into(),
                    value: StructureFieldValue::Boolean(false),
                },
                StructureField {
                    name: "Position".into(),
                    value: StructureFieldValue::Double(2.5),
                },
                StructureField {
                    name: "FaultCode".into(),
                    value: StructureFieldValue::Int32(1),
                },
            ],
        });
        harness.handle.publish("line.valve.diag", valid.clone());
        let update = harness.recv_for("ValveDiag", Duration::from_secs(1));
        assert_eq!(update.value, valid);
        assert_eq!(update.quality, PointQuality::Good);

        let bad_enum = PointValue::Structure(StructureValue {
            fields: vec![
                StructureField {
                    name: "Open".into(),
                    value: StructureFieldValue::Boolean(false),
                },
                StructureField {
                    name: "Position".into(),
                    value: StructureFieldValue::Double(2.5),
                },
                StructureField {
                    name: "FaultCode".into(),
                    value: StructureFieldValue::Int32(99),
                },
            ],
        });
        harness.handle.publish("line.valve.diag", bad_enum);
        let update = harness.recv_for("ValveDiag", Duration::from_secs(1));
        assert_eq!(update.value, valid);
        assert_eq!(update.quality, PointQuality::Bad);

        let bad_order = PointValue::Structure(StructureValue {
            fields: vec![
                StructureField {
                    name: "Position".into(),
                    value: StructureFieldValue::Double(2.5),
                },
                StructureField {
                    name: "Open".into(),
                    value: StructureFieldValue::Boolean(false),
                },
                StructureField {
                    name: "FaultCode".into(),
                    value: StructureFieldValue::Int32(1),
                },
            ],
        });
        harness.handle.publish("line.valve.diag", bad_order);
        let update = harness.recv_for("ValveDiag", Duration::from_secs(1));
        assert_eq!(update.value, valid);
        assert_eq!(update.quality, PointQuality::Bad);
        assert_eq!(harness.handle.stats().invalid_samples, 2);
    }

    #[test]
    fn generation_reload_discards_old_samples_and_rebuilds_added_deleted_and_type_changed_points() {
        let initial_config = validated_points(&format!(
            "{}\n{}",
            single_point_config("Temperature", "double", "25.0", "read_only", "line.temp"),
            r#"[[points]]
id = "Pressure"
parent = "Process"
browse_name = "Pressure"
display_name = "Pressure"
point_kind = "telemetry"
data_type = "double"
initial_value = 1.2
access = "read_only"

[points.dtsp]
id = "line.pressure"
"#
        ));
        let store = store_with(&[
            ("Temperature", PointValue::Double(25.0)),
            ("Pressure", PointValue::Double(1.2)),
        ]);
        let harness = Harness::start_with_interval(
            initial_config,
            store.clone(),
            |_: &str, _: &PointValue| Ok::<(), DtspWriteError>(()),
            Duration::from_millis(60),
        );

        // 在下一个转发 tick 前发布旧代次样本：热重载必须先清除，不能写进新类型点位。
        harness
            .handle
            .publish("line.temp", PointValue::Double(99.0));

        store.unregister("Pressure").unwrap();
        store.unregister("Temperature").unwrap();
        store
            .register("Temperature".to_owned(), PointValue::Int32(7))
            .unwrap();
        store
            .register("Flow".to_owned(), PointValue::Double(3.0))
            .unwrap();

        let next = validated_points(&format!(
            "{}\n{}",
            single_point_config("Temperature", "int32", "7", "read_only", "line.temp"),
            r#"[[points]]
id = "Flow"
parent = "Process"
browse_name = "Flow"
display_name = "Flow"
point_kind = "telemetry"
data_type = "double"
initial_value = 3.0
access = "read_only"

[points.dtsp]
id = "line.flow"
"#
        ));
        harness.replace_points(next);
        harness.wait_generation(1, Some(2));
        wait_until("旧代次样本被丢弃", || {
            harness.handle.stats().discarded_samples >= 1
        });

        // 旧类型样本：不允许覆盖新 Int32 点位，发布 Bad 并保留当前缓存值。
        harness.handle.publish("line.temp", PointValue::Double(1.5));
        let update = harness.recv_for("Temperature", Duration::from_secs(2));
        assert_eq!(update.value, PointValue::Int32(7));
        assert_eq!(update.quality, PointQuality::Bad);

        // 新类型样本恢复 Good。
        harness.handle.publish("line.temp", PointValue::Int32(42));
        let update = harness.recv_for("Temperature", Duration::from_secs(2));
        assert_eq!(update.value, PointValue::Int32(42));
        assert_eq!(update.quality, PointQuality::Good);

        // 已删除点位不再发布；新增点位立即可映射。
        let before = harness.handle.stats().dropped_unknown;
        harness
            .handle
            .publish("line.pressure", PointValue::Double(8.0));
        assert_eq!(harness.handle.stats().dropped_unknown, before + 1);
        harness.handle.publish("line.flow", PointValue::Double(3.5));
        let update = harness.recv_for("Flow", Duration::from_secs(2));
        assert_eq!(update.value, PointValue::Double(3.5));
        assert_eq!(update.quality, PointQuality::Good);

        harness.clear_updates();
        thread::sleep(Duration::from_millis(120));
        assert!(
            harness.rx.try_recv().is_err(),
            "旧代次样本与已删除点位不应再产生更新"
        );
        assert_eq!(harness.handle.stats().mapped_points, 2);
    }

    #[test]
    fn write_back_routes_mapped_setpoints_and_drops_unknown_or_readonly_requests() {
        let config = validated_points(&format!(
            "{}\n{}",
            single_point_config(
                "ValveOpening",
                "double",
                "50.0",
                "read_write",
                "line.valve.opening"
            ),
            r#"[[points]]
id = "Temperature"
parent = "Process"
browse_name = "Temperature"
display_name = "Temperature"
point_kind = "telemetry"
data_type = "double"
initial_value = 25.0
access = "read_only"

[points.dtsp]
id = "line.temp"
"#
        ));
        let store = store_with(&[
            ("ValveOpening", PointValue::Double(50.0)),
            ("Temperature", PointValue::Double(25.0)),
        ]);
        let calls = Arc::new(Mutex::new(Vec::<(String, PointValue)>::new()));
        let handler_calls = Arc::clone(&calls);
        let harness = Harness::start(config, store, move |dtsp_id: &str, value: &PointValue| {
            handler_calls
                .lock()
                .unwrap()
                .push((dtsp_id.to_owned(), value.clone()));
            if matches!(value, PointValue::Double(number) if *number == 99.0) {
                Err(DtspWriteError::new("DTSP 拒绝越界外部写入"))
            } else {
                Ok(())
            }
        });

        harness.queue.push(PointWriteRequest {
            point_id: "ValveOpening".into(),
            value: PointValue::Double(75.0),
        });
        wait_until("写回成功计数", || {
            harness.handle.stats().write_applied == 1
        });
        assert_eq!(
            calls.lock().unwrap().as_slice(),
            &[("line.valve.opening".to_owned(), PointValue::Double(75.0))]
        );

        harness.queue.push(PointWriteRequest {
            point_id: "Temperature".into(),
            value: PointValue::Double(1.0),
        });
        harness.queue.push(PointWriteRequest {
            point_id: "Missing".into(),
            value: PointValue::Double(1.0),
        });
        harness.queue.push(PointWriteRequest {
            point_id: "ValveOpening".into(),
            value: PointValue::Int32(1),
        });
        wait_until("无效写回被丢弃", || {
            harness.handle.stats().write_dropped == 3
        });
        assert_eq!(calls.lock().unwrap().len(), 1, "无效写回不应调用 DTSP 回调");

        // 回调拒绝：计入拒绝并向点位发布 Bad（保留最近有效值/缓存初值）。
        harness.queue.push(PointWriteRequest {
            point_id: "ValveOpening".into(),
            value: PointValue::Double(99.0),
        });
        wait_until("写回拒绝计数", || {
            harness.handle.stats().write_rejected == 1
        });
        let update = harness.recv_for("ValveOpening", Duration::from_secs(1));
        assert_eq!(update.value, PointValue::Double(50.0));
        assert_eq!(update.quality, PointQuality::Bad);

        // 后续 DTSP 合法样本恢复真实质量。
        harness
            .handle
            .publish("line.valve.opening", PointValue::Double(80.0));
        let update = harness.recv_for("ValveOpening", Duration::from_secs(1));
        assert_eq!(update.value, PointValue::Double(80.0));
        assert_eq!(update.quality, PointQuality::Good);
    }

    #[test]
    fn write_back_enforces_write_limits_from_config() {
        let config = validated_points(&format!(
            r#"{base}
[points.engineering_range]
low = 0.0
high = 200.0

[points.write_limits]
min = 0.0
max = 150.0
"#,
            base = single_point_config(
                "ValveOpening",
                "double",
                "50.0",
                "read_write",
                "line.valve.opening"
            )
        ));
        let store = store_with(&[("ValveOpening", PointValue::Double(50.0))]);
        let calls = Arc::new(Mutex::new(Vec::<(String, PointValue)>::new()));
        let handler_calls = Arc::clone(&calls);
        let harness = Harness::start(config, store, move |dtsp_id: &str, value: &PointValue| {
            handler_calls
                .lock()
                .unwrap()
                .push((dtsp_id.to_owned(), value.clone()));
            Ok(())
        });

        // 超过写入限制：即使类型正确也必须丢弃，且不得调用 DTSP 回调。
        harness.queue.push(PointWriteRequest {
            point_id: "ValveOpening".into(),
            value: PointValue::Double(150.5),
        });
        wait_until("越界写回被丢弃", || {
            harness.handle.stats().write_dropped == 1
        });
        assert!(
            calls.lock().unwrap().is_empty(),
            "越界写回不应调用 DTSP 回调"
        );

        // 边界值允许：write_limits.max 本身可写入。
        harness.queue.push(PointWriteRequest {
            point_id: "ValveOpening".into(),
            value: PointValue::Double(150.0),
        });
        wait_until("边界写回成功", || {
            harness.handle.stats().write_applied == 1
        });
        assert_eq!(
            calls.lock().unwrap().as_slice(),
            &[("line.valve.opening".to_owned(), PointValue::Double(150.0))]
        );
        assert_eq!(harness.handle.stats().write_dropped, 1);
    }

    #[test]
    fn slow_write_handler_does_not_block_sample_forwarding() {
        let config = validated_points(&format!(
            "{}\n{}",
            single_point_config(
                "ValveOpening",
                "double",
                "50.0",
                "read_write",
                "line.valve.opening"
            ),
            r#"[[points]]
id = "Temperature"
parent = "Process"
browse_name = "Temperature"
display_name = "Temperature"
point_kind = "telemetry"
data_type = "double"
initial_value = 25.0
access = "read_only"

[points.dtsp]
id = "line.temp"
"#
        ));
        let store = store_with(&[
            ("ValveOpening", PointValue::Double(50.0)),
            ("Temperature", PointValue::Double(25.0)),
        ]);
        let (started_tx, started_rx) = mpsc::channel();
        let harness = Harness::start(config, store, move |_: &str, _: &PointValue| {
            let _ = started_tx.send(());
            thread::sleep(Duration::from_millis(350));
            Ok::<(), DtspWriteError>(())
        });

        harness.queue.push(PointWriteRequest {
            point_id: "ValveOpening".into(),
            value: PointValue::Double(75.0),
        });
        started_rx
            .recv_timeout(Duration::from_secs(1))
            .expect("写回线程应开始执行慢回调");

        let published_at = std::time::Instant::now();
        harness
            .handle
            .publish_with_time("line.temp", PointValue::Double(33.0), SystemTime::now());
        let update = harness.recv_for("Temperature", Duration::from_secs(1));
        assert_eq!(update.value, PointValue::Double(33.0));
        assert!(
            published_at.elapsed() < Duration::from_millis(250),
            "写回调阻塞时采集转发仍应继续（实际 {:?}）",
            published_at.elapsed()
        );
        wait_until("慢写回调最终完成", || {
            harness.handle.stats().write_applied == 1
        });
    }

    #[test]
    fn generation_change_discards_old_pending_writes_before_using_new_mapping() {
        let gen0 = validated_points(&single_point_config(
            "ValveOpening",
            "double",
            "50.0",
            "read_write",
            "line.valve.a",
        ));
        let store = store_with(&[("ValveOpening", PointValue::Double(50.0))]);
        let calls = Arc::new(Mutex::new(Vec::<(String, PointValue)>::new()));
        let handler_calls = Arc::clone(&calls);
        let harness = Harness::start_with_interval(
            gen0,
            store,
            move |dtsp_id: &str, value: &PointValue| {
                handler_calls
                    .lock()
                    .unwrap()
                    .push((dtsp_id.to_owned(), value.clone()));
                Ok::<(), DtspWriteError>(())
            },
            Duration::from_millis(60),
        );

        // 旧代次请求在写回线程下一轮前入队；generation 立即变化，旧请求必须被丢弃，
        // 不能因为 point_id 相同就发到新映射的 dtsp_id 上。
        harness.queue.push(PointWriteRequest {
            point_id: "ValveOpening".into(),
            value: PointValue::Double(66.0),
        });
        let gen1 = validated_points(&single_point_config(
            "ValveOpening",
            "double",
            "70.0",
            "read_write",
            "line.valve.b",
        ));
        harness.replace_points(gen1);
        harness.wait_generation(1, Some(1));
        wait_until("旧代次写回请求被丢弃", || {
            harness.handle.stats().write_dropped >= 1
        });
        assert!(
            calls.lock().unwrap().is_empty(),
            "旧代次写入不得发送到新映射"
        );

        harness.queue.push(PointWriteRequest {
            point_id: "ValveOpening".into(),
            value: PointValue::Double(71.0),
        });
        wait_until("新代次写回成功", || {
            harness.handle.stats().write_applied == 1
        });
        assert_eq!(
            calls.lock().unwrap().as_slice(),
            &[("line.valve.b".to_owned(), PointValue::Double(71.0))]
        );
    }
}
