//! DTSP 数据源适配器：值获取、写回与 generation 生命周期。
//!
//! 适配器位于 DTSP 仿真核心与 `comm-core` 数据源接缝之间：
//! - 上行：DTSP 回调线程通过 [`DtspHandle::publish`] / [`DtspHandle::publish_with_time`]
//!   （或带质量码的入口）推送样本，适配器按 `[points.dtsp] id` 映射为点位并通过
//!   `CollectorSource` 合并转发到 `PointUpdateSink`；
//! - 下行：写入落到 `PointStore` 后进入 `WriteBackQueue`，适配器在独立写回线程中按当前
//!   generation 映射调用 [`DtspWriteHandler::apply_write`]；
//! - 热重载：generation 变化时从 [`comm_points::DtspMapping`] 重建映射、丢弃旧代次待转发
//!   样本与旧待写回请求；删除的点位停止发布，类型变更的点位只接受新类型样本；
//! - 失败：DTSP 断线/无效样本通过 `Bad` 质量发布（保留最近有效值，不用旧值伪装新值）。
//!
//! 本模块只消费 `comm-points` 的映射契约，不重复解释配置结构，也不依赖 `comm-opcua`；
//! 映射规则与样本校验边界见 `docs/DTSP-点位映射契约.md`。

use comm_core::source::{
    CollectorHandle, CollectorSource, PointUpdateSink, PointValueSource, SourceRuntimeContext,
};
use comm_core::{PointQuality, PointValue, StructureFieldValue, StructureValue};
use comm_points::{
    DtspFieldSpec, DtspFieldValueSpec, DtspMapping, DtspPointSpec, DtspStructureSpec, DtspValueSpec,
};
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

/// 当前生效的 generation 映射；`mapping == None` 表示该代次映射构建失败，
/// 保持空映射（不向任何未映射点位发布/写回）。
#[derive(Debug)]
struct AppliedMapping {
    generation: u64,
    mapping: Option<DtspMapping>,
}

struct DtspShared {
    name: String,
    collector: CollectorHandle,
    mapping: RwLock<Option<AppliedMapping>>,
    last_valid: Mutex<HashMap<String, CachedSample>>,
    counters: Counters,
}

impl DtspShared {
    fn stats(&self) -> DtspStatsSnapshot {
        let (mapped_points, mapping_generation) = {
            let mapping = self.mapping.read().unwrap_or_else(|err| err.into_inner());
            match mapping.as_ref() {
                Some(applied) => (
                    applied.mapping.as_ref().map_or(0, DtspMapping::len),
                    Some(applied.generation),
                ),
                None => (0, None),
            }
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
        mapping.as_ref().map(|applied| applied.generation)
    }

    fn mapping_matches(&self, generation: u64, point_id: &str, dtsp_id: &str) -> bool {
        let mapping = self.mapping.read().unwrap_or_else(|err| err.into_inner());
        let Some(applied) = mapping.as_ref() else {
            return false;
        };
        if applied.generation != generation {
            return false;
        }
        applied
            .mapping
            .as_ref()
            .and_then(|mapping| mapping.get_by_point_id(point_id))
            .is_some_and(|point| point.dtsp_id == dtsp_id)
    }

    fn lookup_for_write(&self, generation: u64, point_id: &str) -> Option<Arc<DtspPointSpec>> {
        let mapping = self.mapping.read().unwrap_or_else(|err| err.into_inner());
        let applied = mapping.as_ref()?;
        if applied.generation != generation {
            return None;
        }
        applied
            .mapping
            .as_ref()
            .and_then(|mapping| mapping.get_by_point_id(point_id))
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
        let rebuilt = DtspMapping::from_points(&points);
        drop(points);

        let mut cache = self
            .last_valid
            .lock()
            .unwrap_or_else(|err| err.into_inner());
        cache.clear();

        match rebuilt {
            Ok(new_mapping) => {
                for point in new_mapping.iter() {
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
                    new_mapping.len()
                );
                *mapping = Some(AppliedMapping {
                    generation,
                    mapping: Some(new_mapping),
                });
            }
            Err(error) => {
                comm_core::log_err!(
                    "[Source:{}] DTSP 映射重建失败（generation={}）: {error}",
                    self.name,
                    generation
                );
                *mapping = Some(AppliedMapping {
                    generation,
                    mapping: None,
                });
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
        let Some(applied) = mapping.as_ref() else {
            self.counters
                .dropped_unknown
                .fetch_add(1, Ordering::Relaxed);
            return;
        };
        let Some(mapped) = applied
            .mapping
            .as_ref()
            .and_then(|mapping| mapping.get_by_dtsp_id(dtsp_id))
        else {
            self.counters
                .dropped_unknown
                .fetch_add(1, Ordering::Relaxed);
            comm_core::log_err!(
                "[Source:{}] 忽略未映射或已删除的 DTSP 点位: {dtsp_id}",
                self.name
            );
            return;
        };

        if let Err(reason) = validate_value(&mapped.value, &value) {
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
        let Some(applied) = mapping.as_ref() else {
            self.counters
                .dropped_unknown
                .fetch_add(1, Ordering::Relaxed);
            return;
        };
        let Some(mapped) = applied
            .mapping
            .as_ref()
            .and_then(|mapping| mapping.get_by_dtsp_id(dtsp_id))
        else {
            self.counters
                .dropped_unknown
                .fetch_add(1, Ordering::Relaxed);
            comm_core::log_err!(
                "[Source:{}] 忽略未映射或已删除的 DTSP 降级事件: {dtsp_id}",
                self.name
            );
            return;
        };
        self.enqueue_bad_locked(&mapped);
    }

    fn publish_bad_if_mapped(
        &self,
        generation: u64,
        point_id: &str,
        expected_dtsp_id: &str,
    ) -> bool {
        let mapping = self.mapping.read().unwrap_or_else(|err| err.into_inner());
        let Some(applied) = mapping.as_ref() else {
            return false;
        };
        if applied.generation != generation {
            return false;
        }
        let Some(mapped) = applied
            .mapping
            .as_ref()
            .and_then(|mapping| mapping.get_by_point_id(point_id))
        else {
            return false;
        };
        if mapped.dtsp_id != expected_dtsp_id {
            return false;
        }
        self.enqueue_bad_locked(&mapped);
        true
    }

    fn enqueue_bad_locked(&self, mapped: &DtspPointSpec) {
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
            mapping: RwLock::new(None),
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
                if let Err(reason) = validate_write(&mapped, &request.value) {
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

fn validate_value(spec: &DtspValueSpec, value: &PointValue) -> Result<(), String> {
    match (spec, value) {
        (DtspValueSpec::Boolean, PointValue::Boolean(_))
        | (DtspValueSpec::Int32, PointValue::Int32(_))
        | (DtspValueSpec::Int64, PointValue::Int64(_)) => Ok(()),
        (DtspValueSpec::Double, PointValue::Double(number)) => {
            if number.is_finite() {
                Ok(())
            } else {
                Err("Double 不能是 NaN/Infinity".into())
            }
        }
        (DtspValueSpec::String, PointValue::String(text)) => {
            if text.contains('\0') {
                Err("String 不能包含 NUL".into())
            } else {
                Ok(())
            }
        }
        (DtspValueSpec::DoubleArray { len }, PointValue::DoubleArray(values)) => {
            if values.is_empty() {
                return Err("DoubleArray 不能为空".into());
            }
            if values.len() != *len {
                return Err(format!(
                    "DoubleArray 长度不匹配：期望 {len}，实际 {}",
                    values.len()
                ));
            }
            if values.iter().any(|number| !number.is_finite()) {
                return Err("DoubleArray 不能包含 NaN/Infinity".into());
            }
            Ok(())
        }
        (DtspValueSpec::Int32Array { len }, PointValue::Int32Array(values)) => {
            if values.is_empty() {
                return Err("Int32Array 不能为空".into());
            }
            if values.len() != *len {
                return Err(format!(
                    "Int32Array 长度不匹配：期望 {len}，实际 {}",
                    values.len()
                ));
            }
            Ok(())
        }
        (DtspValueSpec::Enum(spec), PointValue::Int32(code)) => {
            if spec.values.contains(code) {
                Ok(())
            } else {
                Err(format!("未知枚举值 {code}"))
            }
        }
        (DtspValueSpec::Structure(spec), PointValue::Structure(structure)) => {
            validate_structure(spec, structure)
        }
        _ => Err(format!(
            "PointValue 类型与配置不匹配，期望 {}",
            value_spec_name(spec)
        )),
    }
}

fn validate_structure(spec: &DtspStructureSpec, structure: &StructureValue) -> Result<(), String> {
    let mut actual_fields = structure.fields.iter().peekable();
    for expected in &spec.fields {
        match actual_fields.peek() {
            Some(actual) if actual.name == expected.name => {
                let actual = actual_fields.next().expect("peeked field");
                validate_field(expected, &actual.value)
                    .map_err(|error| format!("字段 {}: {error}", expected.name))?;
            }
            Some(actual) => {
                if expected.optional {
                    continue;
                }
                return Err(format!(
                    "结构字段顺序/名称不匹配：期望 {}，实际 {}",
                    expected.name, actual.name
                ));
            }
            None => {
                if expected.optional {
                    continue;
                }
                return Err(format!("缺少结构字段 {}", expected.name));
            }
        }
    }
    if let Some(extra) = actual_fields.next() {
        return Err(format!("未知或多余结构字段 {}", extra.name));
    }
    Ok(())
}

fn validate_field(spec: &DtspFieldSpec, value: &StructureFieldValue) -> Result<(), String> {
    if matches!(value, StructureFieldValue::Null) {
        return if spec.optional {
            Ok(())
        } else {
            Err("非可选字段不能为空".into())
        };
    }
    match (&spec.value, value) {
        (DtspFieldValueSpec::Boolean, StructureFieldValue::Boolean(_))
        | (DtspFieldValueSpec::Int32, StructureFieldValue::Int32(_))
        | (DtspFieldValueSpec::Int64, StructureFieldValue::Int64(_)) => Ok(()),
        (DtspFieldValueSpec::Double, StructureFieldValue::Double(number)) => {
            if number.is_finite() {
                Ok(())
            } else {
                Err("Double 字段不能是 NaN/Infinity".into())
            }
        }
        (DtspFieldValueSpec::String, StructureFieldValue::String(text)) => {
            if text.contains('\0') {
                Err("String 字段不能包含 NUL".into())
            } else {
                Ok(())
            }
        }
        (DtspFieldValueSpec::DoubleArray, StructureFieldValue::DoubleArray(values)) => {
            validate_field_double_array(values)
        }
        (DtspFieldValueSpec::Int32Array, StructureFieldValue::Int32Array(values)) => {
            validate_field_int32_array(values)
        }
        (DtspFieldValueSpec::Enum(spec), StructureFieldValue::Int32(code)) => {
            if spec.values.contains(code) {
                Ok(())
            } else {
                Err(format!("未知枚举值 {code}"))
            }
        }
        (DtspFieldValueSpec::Structure(spec), StructureFieldValue::Structure(nested)) => {
            validate_structure(spec, nested)
        }
        (DtspFieldValueSpec::StructureArray(spec), StructureFieldValue::StructureArray(items)) => {
            if items.is_empty() {
                return Err("StructureArray 不能为空".into());
            }
            for (index, item) in items.iter().enumerate() {
                validate_structure(spec, item)
                    .map_err(|error| format!("第 {index} 个元素: {error}"))?;
            }
            Ok(())
        }
        _ => Err(format!(
            "结构字段类型不匹配，期望 {}",
            field_value_spec_name(&spec.value)
        )),
    }
}

fn validate_field_double_array(values: &[f64]) -> Result<(), String> {
    if values.is_empty() {
        return Err("DoubleArray 字段不能为空".into());
    }
    if values.iter().any(|number| !number.is_finite()) {
        return Err("DoubleArray 字段不能包含 NaN/Infinity".into());
    }
    Ok(())
}

fn validate_field_int32_array(values: &[i32]) -> Result<(), String> {
    if values.is_empty() {
        return Err("Int32Array 字段不能为空".into());
    }
    Ok(())
}

fn validate_write(spec: &DtspPointSpec, value: &PointValue) -> Result<(), String> {
    validate_value(&spec.value, value)?;
    let Some(limits) = spec.write_limits else {
        return Ok(());
    };
    let numeric = match value {
        PointValue::Double(number) => Some(*number),
        PointValue::Int32(number) => Some(f64::from(*number)),
        PointValue::Int64(number) => Some(*number as f64),
        _ => None,
    };
    if let Some(number) = numeric
        && !limits.allows(number)
    {
        return Err(format!(
            "写入值 {number} 超出写入限制 [{}, {}]",
            limits.min, limits.max
        ));
    }
    Ok(())
}

fn value_spec_name(spec: &DtspValueSpec) -> String {
    match spec {
        DtspValueSpec::Boolean => "Boolean".into(),
        DtspValueSpec::Int32 => "Int32".into(),
        DtspValueSpec::Int64 => "Int64".into(),
        DtspValueSpec::Double => "Double".into(),
        DtspValueSpec::String => "String".into(),
        DtspValueSpec::DoubleArray { .. } => "DoubleArray".into(),
        DtspValueSpec::Int32Array { .. } => "Int32Array".into(),
        DtspValueSpec::Enum(_) => "Enum".into(),
        DtspValueSpec::Structure(spec) => format!("Structure({})", spec.struct_type),
    }
}

fn field_value_spec_name(spec: &DtspFieldValueSpec) -> String {
    match spec {
        DtspFieldValueSpec::Boolean => "Boolean".into(),
        DtspFieldValueSpec::Int32 => "Int32".into(),
        DtspFieldValueSpec::Int64 => "Int64".into(),
        DtspFieldValueSpec::Double => "Double".into(),
        DtspFieldValueSpec::String => "String".into(),
        DtspFieldValueSpec::DoubleArray => "DoubleArray".into(),
        DtspFieldValueSpec::Int32Array => "Int32Array".into(),
        DtspFieldValueSpec::Enum(_) => "Enum".into(),
        DtspFieldValueSpec::Structure(spec) => format!("Structure({})", spec.struct_type),
        DtspFieldValueSpec::StructureArray(spec) => {
            format!("StructureArray({})", spec.struct_type)
        }
    }
}
