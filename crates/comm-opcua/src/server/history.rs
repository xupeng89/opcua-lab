//! 服务端历史数据：内存窗口 + 可选 SQLite 持久化。
//!
//! 未配置 `[history].sqlite_path` 时只在内存保留窗口；配置后写路径同步镜像到
//! SQLite，启动时恢复每个启用点位最近的样本。聚合与时间点查询基于同一内存窗口；
//! SQLite 只承担写入缓冲与重启恢复，不参与在线读取。
//!
//! 保留期（`retention_secs`）按服务端接收时间（`HistorySample::received_at`）判定，
//! 与 OPC UA 查询按源时间戳过滤的语义解耦；源时间戳超前接收时间超过
//! [`MAX_FUTURE_SOURCE_SKEW`] 时按接收时间处理，避免设备时钟偏差或外部写入未来时间戳
//! 绕过保留期。

#[cfg(test)]
use std::path::Path;

use std::{
    collections::{HashMap, HashSet},
    sync::{Arc, Mutex},
    time::{Duration, SystemTime},
};

use anyhow::Result;
use comm_core::{PointQuality, PointState, PointValue};
use comm_points::PointsConfig;
use opcua::types::{AggregateConfiguration, HistoryUpdateType, StatusCode};

use crate::server::history_sqlite::HistorySqlite;
#[cfg(test)]
use crate::server::history_sqlite::open_from_config;

/// 单次历史读取最多返回的样本数（与旧实现一致），也是分页上限。
pub const MAX_VALUES_PER_READ: usize = 1000;

/// OPC UA `AccessLevel` / `UserAccessLevel` 的 HistoryRead 位。
pub const HISTORY_READ_BIT: u8 = 0x04;

/// OPC UA `AccessLevel` / `UserAccessLevel` 的 HistoryWrite 位。
pub const HISTORY_WRITE_BIT: u8 = 0x08;

/// 允许源时间戳超前服务端接收时间的最大容差；超出时实时采集按接收时间钳制，
/// `HistoryUpdate` 写入返回 `BadInvalidArgument`。
pub(crate) const MAX_FUTURE_SOURCE_SKEW: Duration = Duration::from_secs(300);

/// HistoryUpdate `updateData` 的写入模式。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HistoryUpdateMode {
    Insert,
    Replace,
    Update,
    Remove,
}

impl HistoryUpdateMode {
    fn history_update_type(self) -> HistoryUpdateType {
        match self {
            Self::Insert => HistoryUpdateType::Insert,
            Self::Replace => HistoryUpdateType::Replace,
            Self::Update => HistoryUpdateType::Update,
            Self::Remove => HistoryUpdateType::Delete,
        }
    }
}

/// 样本的修改元信息（`HistoryRead` modified 返回）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HistoryModification {
    pub update_type: HistoryUpdateType,
    pub modification_time: SystemTime,
    pub user_name: Option<String>,
}

/// 一条历史样本。
#[derive(Debug, Clone)]
pub struct HistorySample {
    /// 源时间戳（点位设备采样时间，缺失时为接收时刻）。
    pub timestamp: SystemTime,
    /// 服务端收到该样本的墙钟时间，用作 ServerTimestamp。
    pub received_at: SystemTime,
    pub value: PointValue,
    pub quality: PointQuality,
    /// 修改元信息；实时采集或 `updateData` 写入时带有 INSERT/REPLACE/UPDATE，
    /// `deleteRawModified` 的 `isDeleteModified=true` 清除后为 `None`（仍保留 raw 样本）。
    pub modification: Option<HistoryModification>,
}

/// 一页历史读取结果。
#[derive(Debug, Clone, Default)]
pub struct HistoryPage {
    pub samples: Vec<HistorySample>,
    /// 下一页的偏移量；没有更多数据时为 `None`。
    pub next_offset: Option<usize>,
}

/// `readAtTime` 单个请求时间的解析结果。
#[derive(Debug, Clone)]
pub struct AtTimeEntry {
    pub requested_at: SystemTime,
    /// 该时刻的值；早于首条样本时为 `None`（对应 `BadNoData`）。
    pub sample: Option<HistorySample>,
    /// 结果是否由插值或保持值产生；精确命中样本时为 `false`。
    pub interpolated: bool,
}

/// `readProcessed` 支持的聚合函数。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AggregateKind {
    Interpolative,
    Average,
    TimeAverage,
    TimeAverage2,
    Total,
    Total2,
    Minimum,
    Maximum,
    MinimumActualTime,
    MaximumActualTime,
    Minimum2,
    Maximum2,
    MinimumActualTime2,
    MaximumActualTime2,
    Range2,
    Range,
    Delta,
    AnnotationCount,
    Count,
    NumberOfTransitions,
    Start,
    End,
    StartBound,
    EndBound,
    DeltaBounds,
    DurationGood,
    DurationBad,
    PercentGood,
    PercentBad,
    DurationInStateZero,
    DurationInStateNonZero,
    WorstQuality,
    WorstQuality2,
    StandardDeviationSample,
    VarianceSample,
    StandardDeviationPopulation,
    VariancePopulation,
}

/// 聚合结果值（`Count` 为 UInt32，`WorstQuality` 为 StatusCode，其余聚合为 Double；
/// Duration/Percent 按 OPC UA 约定为 Double）。
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum AggregateValue {
    Double(f64),
    Int32(i32),
    UInt32(u32),
    StatusCode(opcua::types::StatusCode),
}

/// `readProcessed` 的聚合配置；`use_server_capabilities_defaults = true` 时使用默认值。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AggregateConfig {
    pub treat_uncertain_as_bad: bool,
    pub percent_data_bad: u8,
    pub percent_data_good: u8,
    pub use_sloped_extrapolation: bool,
}

impl Default for AggregateConfig {
    fn default() -> Self {
        Self {
            treat_uncertain_as_bad: false,
            percent_data_bad: 100,
            percent_data_good: 100,
            use_sloped_extrapolation: false,
        }
    }
}

impl AggregateConfig {
    /// 从 OPC UA `AggregateConfiguration` 解析；服务器默认值优先。
    #[must_use]
    pub fn from_details(details: &AggregateConfiguration) -> Self {
        if details.use_server_capabilities_defaults {
            Self::default()
        } else {
            Self {
                treat_uncertain_as_bad: details.treat_uncertain_as_bad,
                percent_data_bad: details.percent_data_bad,
                percent_data_good: details.percent_data_good,
                use_sloped_extrapolation: details.use_sloped_extrapolation,
            }
        }
    }

    fn usable(self, quality: PointQuality) -> bool {
        quality == PointQuality::Good
            || (!self.treat_uncertain_as_bad && quality == PointQuality::Uncertain)
    }

    /// 按桶内数据持续时间计算聚合质量百分比。
    fn quality(self, usable_ns: i128, bad_ns: i128, total_ns: i128) -> PointQuality {
        if total_ns <= 0 {
            return PointQuality::Good;
        }
        let bad_percent = bad_ns.saturating_mul(100) / total_ns;
        let good_percent = usable_ns.saturating_mul(100) / total_ns;
        if bad_ns > 0
            && (self.percent_data_bad == 0 || bad_percent >= i128::from(self.percent_data_bad))
        {
            return PointQuality::Bad;
        }
        if self.percent_data_good == 0 || good_percent >= i128::from(self.percent_data_good) {
            PointQuality::Good
        } else {
            PointQuality::Uncertain
        }
    }
}

/// 一个聚合桶的结果。
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ProcessedSample {
    pub timestamp: SystemTime,
    pub value: AggregateValue,
    pub quality: PointQuality,
}

/// 一页 `readProcessed` 结果。
#[derive(Debug, Clone, Default)]
pub struct ProcessedPage {
    pub samples: Vec<ProcessedSample>,
    pub next_offset: Option<usize>,
}

/// 一页 `readAtTime` 结果。
#[derive(Debug, Clone, Default)]
pub struct AtTimePage {
    pub entries: Vec<AtTimeEntry>,
    /// 下一页的偏移量（按请求时间列表）；没有更多时为 `None`。
    pub next_offset: Option<usize>,
}

/// 进程内历史存储。
pub struct HistoryStore {
    capacity: usize,
    retention: Option<Duration>,
    sample_interval: Option<Duration>,
    point_sample_intervals: HashMap<String, Duration>,
    point_deadbands: HashMap<String, f64>,
    enabled_points: HashSet<String>,
    points: Mutex<HashMap<String, Vec<HistorySample>>>,
    sqlite: Option<Arc<HistorySqlite>>,
}

impl HistoryStore {
    /// 从点位配置构建历史存储；全局 `[history].enabled = false` 时返回 `None`。
    ///
    /// 未配置 `sqlite_path` 时为纯内存历史；配置后打开 SQLite 并恢复最近的样本。
    /// 相对路径按当前工作目录解析；服务端启动入口使用 `from_config_in` 按配置文件目录解析。
    #[cfg(test)]
    pub fn from_config(points: &PointsConfig) -> Result<Option<Self>> {
        Self::from_config_in(points, Path::new("."))
    }

    /// 与 [`Self::from_config`] 相同，但相对 `sqlite_path` 按 `base_dir` 解析。
    #[cfg(test)]
    pub fn from_config_in(points: &PointsConfig, base_dir: &Path) -> Result<Option<Self>> {
        if !points.history.enabled {
            return Ok(None);
        }
        let sqlite = open_from_config(points, base_dir)?;
        Self::from_config_with_sqlite(points, sqlite)
    }

    /// 使用已打开的共享 SQLite 后端构造，供服务端同时承载点位样本与事件历史，
    /// 确保两条写路径共用同一个写线程与数据库连接，避免并发写锁冲突。
    pub(crate) fn from_config_with_sqlite(
        points: &PointsConfig,
        sqlite: Option<Arc<HistorySqlite>>,
    ) -> Result<Option<Self>> {
        let config = &points.history;
        if !config.enabled {
            return Ok(None);
        }
        let capacity = config.capacity.max(1);
        let retention = config.retention_secs.map(Duration::from_secs);
        let sample_interval = config.sample_interval_ms.map(Duration::from_millis);
        let mut point_sample_intervals = HashMap::new();
        let mut point_deadbands = HashMap::new();
        let mut enabled_points = HashSet::new();
        for point in &points.points {
            if !point.history {
                continue;
            }
            enabled_points.insert(point.id.clone());
            if let Some(millis) = point.sample_interval_ms {
                point_sample_intervals.insert(point.id.clone(), Duration::from_millis(millis));
            }
            if let Some(deadband) = point.deadband {
                point_deadbands.insert(point.id.clone(), deadband);
            }
        }
        let loaded_points = match &sqlite {
            Some(sqlite) => sqlite.load_samples(&enabled_points)?,
            None => HashMap::new(),
        };
        Ok(Some(Self {
            capacity,
            retention,
            sample_interval,
            point_sample_intervals,
            point_deadbands,
            enabled_points,
            points: Mutex::new(loaded_points),
            sqlite,
        }))
    }

    /// 点位是否启用历史记录（全局开启且点位 `history = true`）。
    #[must_use]
    pub fn point_enabled(&self, point_id: &str) -> bool {
        self.enabled_points.contains(point_id)
    }

    fn effective_sample_interval(&self, point_id: &str) -> Option<Duration> {
        self.point_sample_intervals
            .get(point_id)
            .copied()
            .or(self.sample_interval)
    }

    /// 将旧存储中仍启用点位的内存样本合并到新存储，供历史配置热更新保留窗口数据。
    ///
    /// 合并样本会同时写入新存储的 SQLite 队列；同路径重载时新库已加载同一时间戳样本，
    /// 按时间戳去重后不会重复插入。
    pub(crate) fn merge_from(&self, old: &Self) {
        if std::ptr::eq(self, old) {
            return;
        }
        let cutoff = self.cutoff(SystemTime::now());
        let mut added = Vec::new();
        {
            let old_points = old.points.lock().unwrap_or_else(|e| e.into_inner());
            let mut points = self.points.lock().unwrap_or_else(|e| e.into_inner());
            for (point_id, old_samples) in old_points.iter() {
                if !self.point_enabled(point_id) {
                    continue;
                }
                let samples = points.entry(point_id.clone()).or_default();
                for sample in old_samples {
                    if cutoff.is_some_and(|cutoff| sample.received_at < cutoff) {
                        continue;
                    }
                    match samples
                        .binary_search_by(|existing| existing.timestamp.cmp(&sample.timestamp))
                    {
                        Ok(index) => samples[index] = sample.clone(),
                        Err(index) => {
                            samples.insert(index, sample.clone());
                            added.push((point_id.clone(), sample.clone()));
                        }
                    }
                }
                prune_expired(samples, cutoff);
                if samples.len() > self.capacity {
                    let excess = samples.len() - self.capacity;
                    samples.drain(..excess);
                }
            }
        }
        if let Some(sqlite) = &self.sqlite {
            for (point_id, sample) in added {
                sqlite.upsert_sample(&point_id, &sample);
            }
        }
    }

    /// 等待后台 SQLite 写线程提交排队中的样本变更；纯内存模式为空操作。
    pub fn flush_sqlite(&self) {
        if let Some(sqlite) = &self.sqlite {
            sqlite.flush();
        }
    }

    fn cutoff(&self, now: SystemTime) -> Option<SystemTime> {
        self.retention
            .and_then(|retention| now.checked_sub(retention))
    }

    /// 清除所有点位中按接收时间已超过保留期的内存样本，并通知 SQLite 清扫过期行。
    ///
    /// 未配置 `retention_secs` 时为空操作；返回本次清理的内存样本数。
    pub fn sweep_expired(&self) -> usize {
        self.sweep_expired_at(SystemTime::now())
    }

    fn sweep_expired_at(&self, now: SystemTime) -> usize {
        let Some(cutoff) = self.cutoff(now) else {
            return 0;
        };
        let removed = {
            let mut points = self.points.lock().unwrap_or_else(|e| e.into_inner());
            let mut removed = 0;
            points.retain(|_, samples| {
                let before = samples.len();
                samples.retain(|sample| sample.received_at >= cutoff);
                removed += before - samples.len();
                !samples.is_empty()
            });
            removed
        };
        if let Some(sqlite) = &self.sqlite {
            sqlite.sweep_expired_at(now);
        }
        removed
    }

    /// 记录一条点位变化样本；按接收时间保留期、采样间隔与死区过滤。
    ///
    /// 源时间戳超前接收时间超过 [`MAX_FUTURE_SOURCE_SKEW`] 时钳制为接收时间。
    pub fn record(&self, point_id: &str, state: &PointState) {
        if !self.point_enabled(point_id) {
            return;
        }
        let received_at = state.received_at_wall;
        let cutoff = self.cutoff(SystemTime::now());
        if cutoff.is_some_and(|cutoff| received_at < cutoff) {
            return;
        }
        let timestamp = if received_at
            .checked_add(MAX_FUTURE_SOURCE_SKEW)
            .is_some_and(|limit| state.timestamp > limit)
        {
            received_at
        } else {
            state.timestamp
        };

        let mut points = self.points.lock().unwrap_or_else(|e| e.into_inner());
        let samples = points.entry(point_id.to_owned()).or_default();
        prune_expired(samples, cutoff);
        // 样本按时间戳有序，允许 HistoryUpdate/乱序时间戳；用插入点前一条做采样间隔和死区判断。
        let insert_at = samples.partition_point(|sample| sample.timestamp <= timestamp);
        let previous = insert_at
            .checked_sub(1)
            .and_then(|index| samples.get(index));

        if let Some(interval) = self.effective_sample_interval(point_id)
            && let Some(last) = previous
            && timestamp.duration_since(last.timestamp).ok() < Some(interval)
        {
            return;
        }
        if let Some(deadband) = self.point_deadbands.get(point_id).copied()
            && let Some(last) = previous
            && last.quality == state.quality
            && within_deadband(&state.value, &last.value, deadband)
        {
            return;
        }

        while samples.len() >= self.capacity {
            samples.remove(0);
        }
        // 淘汰最旧样本后索引可能前移，插入点需重新计算。
        let insert_at = samples.partition_point(|sample| sample.timestamp <= timestamp);
        let stored = HistorySample {
            timestamp,
            received_at,
            value: state.value.clone(),
            quality: state.quality,
            modification: Some(HistoryModification {
                update_type: HistoryUpdateType::Insert,
                modification_time: received_at,
                user_name: None,
            }),
        };
        samples.insert(insert_at, stored.clone());
        drop(points);
        if let Some(sqlite) = &self.sqlite {
            sqlite.upsert_sample(point_id, &stored);
        }
    }

    /// 读取一页原始历史：按源时间过滤、可选边界样本、按偏移分页。
    ///
    /// `max == 0` 使用 [`MAX_VALUES_PER_READ`]；任何请求都不会超过该上限。
    #[must_use]
    pub fn read_raw_page(
        &self,
        point_id: &str,
        start: Option<SystemTime>,
        end: Option<SystemTime>,
        max: usize,
        offset: usize,
        return_bounds: bool,
    ) -> HistoryPage {
        let limit = if max == 0 {
            MAX_VALUES_PER_READ
        } else {
            max.min(MAX_VALUES_PER_READ)
        };
        let cutoff = self.cutoff(SystemTime::now());
        let mut points = self.points.lock().unwrap_or_else(|e| e.into_inner());
        let Some(samples) = points.get_mut(point_id) else {
            return HistoryPage::default();
        };
        prune_expired(samples, cutoff);

        let mut selected: Vec<HistorySample> = samples
            .iter()
            .filter(|sample| start.is_none_or(|start| sample.timestamp >= start))
            .filter(|sample| end.is_none_or(|end| sample.timestamp <= end))
            .cloned()
            .collect();

        if return_bounds {
            if let Some(start) = start
                && let Some(before) = samples.iter().rev().find(|sample| sample.timestamp < start)
                && selected
                    .first()
                    .is_none_or(|first| first.timestamp != before.timestamp)
            {
                selected.insert(0, before.clone());
            }
            if let Some(end) = end
                && let Some(after) = samples.iter().find(|sample| sample.timestamp > end)
                && selected
                    .last()
                    .is_none_or(|last| last.timestamp != after.timestamp)
            {
                selected.push(after.clone());
            }
        }

        let total = selected.len();
        let page: Vec<HistorySample> = selected.into_iter().skip(offset).take(limit).collect();
        let consumed = offset.saturating_add(page.len());
        let next_offset = (consumed < total).then_some(consumed);
        HistoryPage {
            samples: page,
            next_offset,
        }
    }

    /// 按请求时间列表读取历史值（`HistoryRead` atTime）。
    ///
    /// `use_simple_bounds = true` 返回请求时间前最近样本（保持值）；`false` 时在两个同类型
    /// 数值样本之间线性插值，无法插值或结果非有限值时回退保持值；早于首条样本的位置返回
    /// `None`。每次最多处理 [`MAX_VALUES_PER_READ`] 个请求时间。
    #[must_use]
    pub fn read_at_time_page(
        &self,
        point_id: &str,
        req_times: &[SystemTime],
        use_simple_bounds: bool,
        offset: usize,
    ) -> AtTimePage {
        let cutoff = self.cutoff(SystemTime::now());
        let mut points = self.points.lock().unwrap_or_else(|e| e.into_inner());
        let Some(samples) = points.get_mut(point_id) else {
            return AtTimePage {
                entries: req_times
                    .iter()
                    .skip(offset)
                    .take(MAX_VALUES_PER_READ)
                    .map(|requested_at| AtTimeEntry {
                        requested_at: *requested_at,
                        sample: None,
                        interpolated: false,
                    })
                    .collect(),
                next_offset: (offset.saturating_add(MAX_VALUES_PER_READ) < req_times.len())
                    .then_some(offset.saturating_add(MAX_VALUES_PER_READ)),
            };
        };
        prune_expired(samples, cutoff);
        let page_times: Vec<SystemTime> = req_times
            .iter()
            .skip(offset)
            .take(MAX_VALUES_PER_READ)
            .copied()
            .collect();
        let entries: Vec<AtTimeEntry> = page_times
            .into_iter()
            .map(|requested_at| {
                let (sample, interpolated) =
                    match at_time_sample(samples, requested_at, use_simple_bounds) {
                        Some((sample, interpolated)) => (Some(sample), interpolated),
                        None => (None, false),
                    };
                AtTimeEntry {
                    requested_at,
                    sample,
                    interpolated,
                }
            })
            .collect();
        let consumed = offset.saturating_add(entries.len());
        AtTimePage {
            entries,
            next_offset: (consumed < req_times.len()).then_some(consumed),
        }
    }

    /// 按处理间隔 `[start, end]` 分桶聚合（`HistoryRead` processed）。
    ///
    /// 数值聚合仅统计可用质量（默认 Good 与 Uncertain，可通过配置把 Uncertain 视为 Bad）的数值样本；
    /// `DurationGood`/`DurationBad`/`PercentGood`/`PercentBad` 按桶内各质量区间持续时间计算；
    /// `AnnotationCount` 在当前无注解写入入口时每个区间恒返回 `UInt32(0)`（不因空桶跳过）；
    /// 其余聚合空桶跳过；每页最多 [`MAX_VALUES_PER_READ`] 个桶结果。
    #[allow(clippy::too_many_arguments)]
    pub fn read_processed_page(
        &self,
        point_id: &str,
        start: SystemTime,
        end: SystemTime,
        interval: Duration,
        kind: AggregateKind,
        config: AggregateConfig,
        offset: usize,
    ) -> Result<ProcessedPage, StatusCode> {
        if start > end || interval.is_zero() {
            return Err(StatusCode::BadInvalidArgument);
        }
        let span = end
            .duration_since(start)
            .map_err(|_| StatusCode::BadInvalidArgument)?;
        let interval_secs = interval.as_secs_f64();
        if interval_secs <= 0.0 || !interval_secs.is_finite() {
            return Err(StatusCode::BadInvalidArgument);
        }
        let estimated_buckets = (span.as_secs_f64() / interval_secs).ceil() as u64 + 1;
        if estimated_buckets > 1_000_000 {
            return Err(StatusCode::BadInvalidArgument);
        }
        let cutoff = self.cutoff(SystemTime::now());
        let mut points = self.points.lock().unwrap_or_else(|e| e.into_inner());
        let Some(samples) = points.get_mut(point_id) else {
            return Ok(ProcessedPage::default());
        };
        prune_expired(samples, cutoff);

        let mut buckets: Vec<ProcessedSample> = Vec::new();
        let mut cursor = start;
        loop {
            let bucket_end = if start == end {
                end
            } else {
                cursor.checked_add(interval).unwrap_or(end).min(end)
            };
            let last = start == end || bucket_end >= end;
            if let Some((value, quality, result_time)) =
                aggregate_bucket(samples, cursor, bucket_end, last, kind, config)
            {
                buckets.push(ProcessedSample {
                    timestamp: result_time.unwrap_or(cursor),
                    value,
                    quality,
                });
            }
            if last {
                break;
            }
            cursor = bucket_end;
        }
        let total = buckets.len();
        let page: Vec<ProcessedSample> = buckets
            .into_iter()
            .skip(offset)
            .take(MAX_VALUES_PER_READ)
            .collect();
        let consumed = offset.saturating_add(page.len());
        Ok(ProcessedPage {
            samples: page,
            next_offset: (consumed < total).then_some(consumed),
        })
    }

    /// 读取一页修改历史：只返回仍带修改元信息的样本，按源时间过滤、可选边界与偏移分页。
    #[must_use]
    pub fn read_modified_page(
        &self,
        point_id: &str,
        start: Option<SystemTime>,
        end: Option<SystemTime>,
        max: usize,
        offset: usize,
        return_bounds: bool,
    ) -> HistoryPage {
        let limit = if max == 0 {
            MAX_VALUES_PER_READ
        } else {
            max.min(MAX_VALUES_PER_READ)
        };
        let cutoff = self.cutoff(SystemTime::now());
        let mut points = self.points.lock().unwrap_or_else(|e| e.into_inner());
        let Some(samples) = points.get_mut(point_id) else {
            return HistoryPage::default();
        };
        prune_expired(samples, cutoff);

        let mut selected: Vec<HistorySample> = samples
            .iter()
            .filter(|sample| sample.modification.is_some())
            .filter(|sample| start.is_none_or(|start| sample.timestamp >= start))
            .filter(|sample| end.is_none_or(|end| sample.timestamp <= end))
            .cloned()
            .collect();

        if return_bounds {
            if let Some(start) = start
                && let Some(before) = samples
                    .iter()
                    .rev()
                    .find(|sample| sample.modification.is_some() && sample.timestamp < start)
                && selected
                    .first()
                    .is_none_or(|first| first.timestamp != before.timestamp)
            {
                selected.insert(0, before.clone());
            }
            if let Some(end) = end
                && let Some(after) = samples
                    .iter()
                    .find(|sample| sample.modification.is_some() && sample.timestamp > end)
                && selected
                    .last()
                    .is_none_or(|last| last.timestamp != after.timestamp)
            {
                selected.push(after.clone());
            }
        }

        let total = selected.len();
        let page: Vec<HistorySample> = selected.into_iter().skip(offset).take(limit).collect();
        let consumed = offset.saturating_add(page.len());
        let next_offset = (consumed < total).then_some(consumed);
        HistoryPage {
            samples: page,
            next_offset,
        }
    }

    /// 清除源时间闭区间内样本的修改元信息（保留 raw 样本），返回清除条数。
    pub fn clear_modified(
        &self,
        point_id: &str,
        start: Option<SystemTime>,
        end: Option<SystemTime>,
    ) -> usize {
        let cutoff = self.cutoff(SystemTime::now());
        let mut points = self.points.lock().unwrap_or_else(|e| e.into_inner());
        let Some(samples) = points.get_mut(point_id) else {
            return 0;
        };
        prune_expired(samples, cutoff);
        let mut cleared = 0;
        for sample in samples.iter_mut() {
            let in_range = start.is_none_or(|start| sample.timestamp >= start)
                && end.is_none_or(|end| sample.timestamp <= end);
            if in_range && sample.modification.take().is_some() {
                cleared += 1;
            }
        }
        drop(points);
        if cleared > 0
            && let Some(sqlite) = &self.sqlite
        {
            sqlite.clear_sample_modifications(point_id, start, end);
        }
        cleared
    }

    /// 按 `PerformUpdateType` 语义写入/修改/删除样本，逐条返回操作状态。
    ///
    /// 按源时间戳定位同时间戳样本；接收时间早于保留期截止时间（`entry.received_at`）或
    /// 源时间戳超前当前时间超过 [`MAX_FUTURE_SOURCE_SKEW`] 的条目返回 `BadInvalidArgument`。
    /// 源时间戳早于保留期但接收时间在保留期内的补写条目允许写入（生命周期只看接收时间）。
    pub fn update_data(
        &self,
        point_id: &str,
        mode: HistoryUpdateMode,
        entries: &[HistorySample],
        user_name: Option<&str>,
    ) -> Vec<StatusCode> {
        let now = SystemTime::now();
        let cutoff = self.cutoff(now);
        let future_limit = now.checked_add(MAX_FUTURE_SOURCE_SKEW);
        let mut points = self.points.lock().unwrap_or_else(|e| e.into_inner());
        let samples = points.entry(point_id.to_owned()).or_default();
        prune_expired(samples, cutoff);
        let mut results = Vec::with_capacity(entries.len());

        for entry in entries {
            if cutoff.is_some_and(|cutoff| entry.received_at < cutoff)
                || future_limit.is_some_and(|limit| entry.timestamp > limit)
            {
                results.push(StatusCode::BadInvalidArgument);
                continue;
            }
            let index = samples.partition_point(|sample| sample.timestamp < entry.timestamp);
            let exists = samples
                .get(index)
                .is_some_and(|sample| sample.timestamp == entry.timestamp);
            let mut stored = entry.clone();
            if mode != HistoryUpdateMode::Remove {
                stored.modification = Some(HistoryModification {
                    update_type: mode.history_update_type(),
                    modification_time: entry.received_at,
                    user_name: user_name.map(str::to_owned),
                });
            }
            match mode {
                HistoryUpdateMode::Insert => {
                    if exists {
                        results.push(StatusCode::BadEntryExists);
                    } else {
                        samples.insert(index, stored.clone());
                        enforce_capacity(samples, self.capacity);
                        if let Some(sqlite) = &self.sqlite {
                            sqlite.upsert_sample(point_id, &stored);
                        }
                        results.push(StatusCode::Good);
                    }
                }
                HistoryUpdateMode::Replace => {
                    if exists {
                        samples[index] = stored.clone();
                        if let Some(sqlite) = &self.sqlite {
                            sqlite.upsert_sample(point_id, &stored);
                        }
                        results.push(StatusCode::Good);
                    } else {
                        results.push(StatusCode::BadNoEntryExists);
                    }
                }
                HistoryUpdateMode::Update => {
                    if exists {
                        samples[index] = stored.clone();
                    } else {
                        samples.insert(index, stored.clone());
                        enforce_capacity(samples, self.capacity);
                    }
                    if let Some(sqlite) = &self.sqlite {
                        sqlite.upsert_sample(point_id, &stored);
                    }
                    results.push(StatusCode::Good);
                }
                HistoryUpdateMode::Remove => {
                    if exists {
                        samples.remove(index);
                        if let Some(sqlite) = &self.sqlite {
                            sqlite.delete_sample(point_id, stored.timestamp);
                        }
                        results.push(StatusCode::Good);
                    } else {
                        results.push(StatusCode::BadNoEntryExists);
                    }
                }
            }
        }
        results
    }

    /// 删除源时间闭区间 `[start, end]` 内的原始样本，返回删除条数。
    pub fn delete_raw(
        &self,
        point_id: &str,
        start: Option<SystemTime>,
        end: Option<SystemTime>,
    ) -> usize {
        let cutoff = self.cutoff(SystemTime::now());
        let mut points = self.points.lock().unwrap_or_else(|e| e.into_inner());
        let Some(samples) = points.get_mut(point_id) else {
            return 0;
        };
        prune_expired(samples, cutoff);
        let before = samples.len();
        samples.retain(|sample| {
            !start.is_none_or(|start| sample.timestamp >= start)
                || !end.is_none_or(|end| sample.timestamp <= end)
        });
        let removed = before - samples.len();
        drop(points);
        if removed > 0
            && let Some(sqlite) = &self.sqlite
        {
            sqlite.delete_sample_range(point_id, start, end);
        }
        removed
    }

    /// 当前存在于内存中的样本数（仅用于测试与诊断）。
    #[cfg(test)]
    pub(crate) fn sample_count(&self, point_id: &str) -> usize {
        self.points
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(point_id)
            .map_or(0, Vec::len)
    }
}

fn prune_expired(samples: &mut Vec<HistorySample>, cutoff: Option<SystemTime>) {
    if let Some(cutoff) = cutoff {
        // 样本按源时间戳排序，而保留期按接收时间判定；补写样本会让两种顺序不一致，
        // 因此用 retain 全量过滤而不是只裁剪前缀。
        samples.retain(|sample| sample.received_at >= cutoff);
    }
}

/// 死区判断：Int64 先做整数精确差值，其余数值类型按 f64 差值比较；非数值类型不启用死区。
fn within_deadband(current: &PointValue, previous: &PointValue, deadband: f64) -> bool {
    if let (PointValue::Int64(current), PointValue::Int64(previous)) = (current, previous) {
        let diff = (i128::from(*current) - i128::from(*previous)).unsigned_abs();
        return (diff as f64) < deadband;
    }
    match (numeric_value(current), numeric_value(previous)) {
        (Some(current), Some(previous)) => (current - previous).abs() < deadband,
        _ => false,
    }
}

fn duration_nanos(from: SystemTime, to: SystemTime) -> i128 {
    to.duration_since(from)
        .map(|duration| i128::try_from(duration.as_nanos()).unwrap_or(i128::MAX))
        .unwrap_or(0)
}

fn in_bucket(
    sample: &HistorySample,
    bucket_start: SystemTime,
    bucket_end: SystemTime,
    inclusive_end: bool,
) -> bool {
    sample.timestamp >= bucket_start
        && if inclusive_end {
            sample.timestamp <= bucket_end
        } else {
            sample.timestamp < bucket_end
        }
}

fn aggregate_bucket(
    samples: &[HistorySample],
    bucket_start: SystemTime,
    bucket_end: SystemTime,
    inclusive_end: bool,
    kind: AggregateKind,
    config: AggregateConfig,
) -> Option<(AggregateValue, PointQuality, Option<SystemTime>)> {
    if kind == AggregateKind::AnnotationCount {
        // 服务端暂不支持写入历史注解，因此每个处理区间都没有注解可计数，恒为 0。
        return Some((AggregateValue::UInt32(0), PointQuality::Good, None));
    }
    if kind == AggregateKind::Interpolative {
        let (sample, _) = at_time_sample(samples, bucket_start, false)?;
        let value = numeric_value(&sample.value)?;
        return Some((
            AggregateValue::Double(value),
            sample.quality,
            Some(bucket_start),
        ));
    }
    let bucket_samples: Vec<&HistorySample> = samples
        .iter()
        .filter(|sample| in_bucket(sample, bucket_start, bucket_end, inclusive_end))
        .collect();
    if bucket_samples.is_empty()
        && !matches!(
            kind,
            AggregateKind::TimeAverage
                | AggregateKind::Total
                | AggregateKind::StartBound
                | AggregateKind::EndBound
                | AggregateKind::DeltaBounds
                | AggregateKind::DurationGood
                | AggregateKind::DurationBad
                | AggregateKind::PercentGood
                | AggregateKind::PercentBad
                | AggregateKind::DurationInStateZero
                | AggregateKind::DurationInStateNonZero
                | AggregateKind::WorstQuality2
                | AggregateKind::TimeAverage2
                | AggregateKind::Total2
                | AggregateKind::Minimum2
                | AggregateKind::Maximum2
                | AggregateKind::MinimumActualTime2
                | AggregateKind::MaximumActualTime2
                | AggregateKind::Range2
        )
    {
        return None;
    }
    if matches!(kind, AggregateKind::TimeAverage | AggregateKind::Total) {
        let (average, quality) =
            time_average_bucket(samples, &bucket_samples, bucket_start, bucket_end, config)?;
        let value = if kind == AggregateKind::Total {
            average * duration_nanos(bucket_start, bucket_end) as f64 / 1_000_000_000.0
        } else {
            average
        };
        return Some((AggregateValue::Double(value), quality, None));
    }
    if matches!(kind, AggregateKind::TimeAverage2 | AggregateKind::Total2) {
        let (average, total, quality) =
            time_average2_bucket(samples, &bucket_samples, bucket_start, bucket_end, config)?;
        let value = if kind == AggregateKind::Total2 {
            total
        } else {
            average
        };
        return Some((AggregateValue::Double(value), quality, None));
    }
    if matches!(kind, AggregateKind::Start | AggregateKind::End) {
        let selected = if kind == AggregateKind::Start {
            bucket_samples
                .iter()
                .find(|sample| numeric_value(&sample.value).is_some())
        } else {
            bucket_samples
                .iter()
                .rev()
                .find(|sample| numeric_value(&sample.value).is_some())
        }?;
        let value = numeric_value(&selected.value)?;
        return Some((
            AggregateValue::Double(value),
            selected.quality,
            Some(selected.timestamp),
        ));
    }
    if matches!(
        kind,
        AggregateKind::StartBound | AggregateKind::EndBound | AggregateKind::DeltaBounds
    ) {
        let start = at_time_sample(samples, bucket_start, true).and_then(|(sample, _)| {
            numeric_value(&sample.value).map(|value| (value, sample.quality))
        });
        let end = at_time_sample(samples, bucket_end, true).and_then(|(sample, _)| {
            numeric_value(&sample.value).map(|value| (value, sample.quality))
        });
        match kind {
            AggregateKind::StartBound => {
                let (value, quality) = start?;
                return Some((AggregateValue::Double(value), quality, Some(bucket_start)));
            }
            AggregateKind::EndBound => {
                let (value, quality) = end?;
                return Some((AggregateValue::Double(value), quality, Some(bucket_start)));
            }
            AggregateKind::DeltaBounds => {
                let (start_value, start_quality) = start?;
                let (end_value, end_quality) = end?;
                if start_quality == PointQuality::Bad || end_quality == PointQuality::Bad {
                    return None;
                }
                let quality = if start_quality == PointQuality::Uncertain
                    || end_quality == PointQuality::Uncertain
                {
                    PointQuality::Uncertain
                } else {
                    PointQuality::Good
                };
                return Some((
                    AggregateValue::Double(end_value - start_value),
                    quality,
                    Some(bucket_start),
                ));
            }
            _ => unreachable!(),
        }
    }
    if matches!(
        kind,
        AggregateKind::DurationInStateZero | AggregateKind::DurationInStateNonZero
    ) {
        let (start_bound, _) = at_time_sample(samples, bucket_start, true)?;
        let mut current = boolean_value(&start_bound.value)?;
        let mut current_usable = config.usable(start_bound.quality);
        let total_ns = duration_nanos(bucket_start, bucket_end);
        if total_ns <= 0 {
            return None;
        }
        let mut cursor = bucket_start;
        let mut zero_ns = 0i128;
        let mut nonzero_ns = 0i128;
        let mut usable_ns = 0i128;
        for sample in &bucket_samples {
            let at = sample.timestamp.min(bucket_end);
            let width = duration_nanos(cursor, at);
            if width > 0 && current_usable {
                usable_ns += width;
                if current {
                    nonzero_ns += width;
                } else {
                    zero_ns += width;
                }
            }
            cursor = at;
            if let Some(value) = boolean_value(&sample.value) {
                current = value;
                current_usable = config.usable(sample.quality);
            } else {
                current_usable = false;
            }
        }
        let tail = duration_nanos(cursor, bucket_end);
        if tail > 0 && current_usable {
            usable_ns += tail;
            if current {
                nonzero_ns += tail;
            } else {
                zero_ns += tail;
            }
        }
        let quality = config.quality(usable_ns, total_ns - usable_ns, total_ns);
        let duration_ns = if kind == AggregateKind::DurationInStateZero {
            zero_ns
        } else {
            nonzero_ns
        };
        return Some((
            AggregateValue::Double(duration_ns as f64 / 1_000_000.0),
            quality,
            None,
        ));
    }
    if kind == AggregateKind::NumberOfTransitions {
        let prior = samples
            .iter()
            .rev()
            .find(|sample| sample.timestamp < bucket_start && sample.quality != PointQuality::Bad)
            .and_then(|sample| boolean_value(&sample.value));
        let mut previous = prior;
        let mut count = 0i32;
        let mut total = 0i128;
        let mut usable = 0i128;
        for sample in &bucket_samples {
            if sample.quality == PointQuality::Bad {
                continue;
            }
            let Some(value) = boolean_value(&sample.value) else {
                continue;
            };
            total += 1;
            if config.usable(sample.quality) {
                usable += 1;
            }
            if previous != Some(value) {
                count = count.saturating_add(1);
            }
            previous = Some(value);
        }
        if total == 0 {
            return None;
        }
        let quality = config.quality(usable, total - usable, total);
        return Some((AggregateValue::Int32(count), quality, None));
    }
    if matches!(
        kind,
        AggregateKind::WorstQuality | AggregateKind::WorstQuality2
    ) {
        let mut worst = PointQuality::Good;
        let mut any = false;
        if kind == AggregateKind::WorstQuality2
            && let Some((bound, _)) = at_time_sample(samples, bucket_start, true)
        {
            worst = bound.quality;
            any = true;
        }
        for sample in &bucket_samples {
            any = true;
            worst = match (worst, sample.quality) {
                (PointQuality::Bad, _) | (_, PointQuality::Bad) => PointQuality::Bad,
                (PointQuality::Uncertain, _) | (_, PointQuality::Uncertain) => {
                    PointQuality::Uncertain
                }
                (PointQuality::Good, PointQuality::Good) => PointQuality::Good,
            };
        }
        if !any {
            return None;
        }
        let status = match worst {
            PointQuality::Good => StatusCode::Good,
            PointQuality::Uncertain => StatusCode::Uncertain,
            PointQuality::Bad => StatusCode::Bad,
        };
        // WorstQuality/WorstQuality2 的 DataValue 状态恒为 Good Calculated，最差质量放在值中。
        return Some((AggregateValue::StatusCode(status), PointQuality::Good, None));
    }
    if matches!(
        kind,
        AggregateKind::DurationGood
            | AggregateKind::DurationBad
            | AggregateKind::PercentGood
            | AggregateKind::PercentBad
    ) {
        let (good_ns, bad_ns, total_ns) =
            quality_durations(samples, &bucket_samples, bucket_start, bucket_end, config)?;
        let value = match kind {
            AggregateKind::DurationGood => good_ns as f64 / 1_000_000.0,
            AggregateKind::DurationBad => bad_ns as f64 / 1_000_000.0,
            AggregateKind::PercentGood => good_ns as f64 * 100.0 / total_ns.max(1) as f64,
            AggregateKind::PercentBad => bad_ns as f64 * 100.0 / total_ns.max(1) as f64,
            _ => unreachable!(),
        };
        // DurationGood/DurationBad/PercentGood/PercentBad 的聚合状态始终为 Good Calculated。
        return Some((AggregateValue::Double(value), PointQuality::Good, None));
    }
    if matches!(
        kind,
        AggregateKind::Minimum2
            | AggregateKind::Maximum2
            | AggregateKind::MinimumActualTime2
            | AggregateKind::MaximumActualTime2
            | AggregateKind::Range2
    ) {
        let mut candidates: Vec<(f64, SystemTime)> = bucket_samples
            .iter()
            .filter(|sample| config.usable(sample.quality))
            .filter_map(|sample| {
                numeric_value(&sample.value).map(|value| (value, sample.timestamp))
            })
            .collect();
        // Simple Bounding Values 的 StartBound 参与“2”系列聚合；Stepped 语义下忽略 EndBound。
        if let Some((bound, _)) = at_time_sample(samples, bucket_start, true)
            && config.usable(bound.quality)
            && let Some(value) = numeric_value(&bound.value)
        {
            candidates.insert(0, (value, bucket_start));
        }
        if candidates.is_empty() {
            return None;
        }
        let mut total_ns = 0i128;
        let mut usable_ns = 0i128;
        let mut bad_ns = 0i128;
        for (index, sample) in bucket_samples.iter().enumerate() {
            let sample_end = bucket_samples
                .get(index + 1)
                .map_or(bucket_end, |next| next.timestamp.min(bucket_end));
            let width = duration_nanos(sample.timestamp, sample_end);
            if width > 0 {
                total_ns += width;
                if config.usable(sample.quality) {
                    usable_ns += width;
                } else {
                    bad_ns += width;
                }
            }
        }
        let quality = config.quality(usable_ns, bad_ns, total_ns);
        let min = candidates
            .iter()
            .copied()
            .reduce(|best, candidate| {
                if candidate.0 < best.0 {
                    candidate
                } else {
                    best
                }
            })
            .expect("candidates non-empty");
        let max = candidates
            .iter()
            .copied()
            .reduce(|best, candidate| {
                if candidate.0 > best.0 {
                    candidate
                } else {
                    best
                }
            })
            .expect("candidates non-empty");
        let (value, result_time) = match kind {
            AggregateKind::Minimum2 => (AggregateValue::Double(min.0), None),
            AggregateKind::Maximum2 => (AggregateValue::Double(max.0), None),
            AggregateKind::Range2 => (AggregateValue::Double(max.0 - min.0), None),
            AggregateKind::MinimumActualTime2 => (AggregateValue::Double(min.0), Some(min.1)),
            AggregateKind::MaximumActualTime2 => (AggregateValue::Double(max.0), Some(max.1)),
            _ => unreachable!(),
        };
        return Some((value, quality, result_time));
    }
    let mut total_ns = 0i128;
    let mut usable_ns = 0i128;
    let mut bad_ns = 0i128;
    for (index, sample) in bucket_samples.iter().enumerate() {
        let sample_end = bucket_samples
            .get(index + 1)
            .map_or(bucket_end, |next| next.timestamp.min(bucket_end));
        let width = duration_nanos(sample.timestamp, sample_end);
        if width > 0 {
            total_ns += width;
            if config.usable(sample.quality) {
                usable_ns += width;
            } else {
                bad_ns += width;
            }
        }
    }

    let numeric_samples: Vec<(f64, SystemTime)> = bucket_samples
        .iter()
        .filter(|sample| config.usable(sample.quality))
        .filter_map(|sample| numeric_value(&sample.value).map(|value| (value, sample.timestamp)))
        .collect();
    let values: Vec<f64> = numeric_samples.iter().map(|(value, _)| *value).collect();
    if values.is_empty() {
        return None;
    }
    let quality = config.quality(usable_ns, bad_ns, total_ns);
    let mut result_time = None;
    let value = match kind {
        AggregateKind::Average => {
            AggregateValue::Double(values.iter().sum::<f64>() / values.len() as f64)
        }
        AggregateKind::Minimum => {
            AggregateValue::Double(values.iter().copied().reduce(f64::min).unwrap_or(f64::NAN))
        }
        AggregateKind::Maximum => {
            AggregateValue::Double(values.iter().copied().reduce(f64::max).unwrap_or(f64::NAN))
        }
        AggregateKind::MinimumActualTime => {
            let mut best = numeric_samples[0];
            for &candidate in &numeric_samples[1..] {
                if candidate.0 < best.0 {
                    best = candidate;
                }
            }
            result_time = Some(best.1);
            AggregateValue::Double(best.0)
        }
        AggregateKind::MaximumActualTime => {
            let mut best = numeric_samples[0];
            for &candidate in &numeric_samples[1..] {
                if candidate.0 > best.0 {
                    best = candidate;
                }
            }
            result_time = Some(best.1);
            AggregateValue::Double(best.0)
        }
        AggregateKind::Range => {
            let min = values.iter().copied().reduce(f64::min).unwrap_or(f64::NAN);
            let max = values.iter().copied().reduce(f64::max).unwrap_or(f64::NAN);
            AggregateValue::Double(max - min)
        }
        AggregateKind::Delta => {
            AggregateValue::Double(values.last().copied().unwrap_or(0.0) - values[0])
        }
        AggregateKind::StandardDeviationSample
        | AggregateKind::VarianceSample
        | AggregateKind::StandardDeviationPopulation
        | AggregateKind::VariancePopulation => {
            let count = values.len() as f64;
            let mean = values.iter().sum::<f64>() / count;
            let sum_squares = values
                .iter()
                .map(|value| (value - mean).powi(2))
                .sum::<f64>();
            let variance = match kind {
                AggregateKind::VariancePopulation | AggregateKind::StandardDeviationPopulation => {
                    sum_squares / count
                }
                AggregateKind::VarianceSample | AggregateKind::StandardDeviationSample => {
                    if values.len() <= 1 {
                        0.0
                    } else {
                        sum_squares / (count - 1.0)
                    }
                }
                _ => unreachable!(),
            };
            let result = match kind {
                AggregateKind::StandardDeviationSample
                | AggregateKind::StandardDeviationPopulation => variance.sqrt(),
                _ => variance,
            };
            AggregateValue::Double(result)
        }
        AggregateKind::Count => {
            AggregateValue::UInt32(u32::try_from(values.len()).unwrap_or(u32::MAX))
        }
        AggregateKind::Interpolative
        | AggregateKind::AnnotationCount
        | AggregateKind::TimeAverage
        | AggregateKind::TimeAverage2
        | AggregateKind::Total
        | AggregateKind::Total2
        | AggregateKind::Start
        | AggregateKind::End
        | AggregateKind::StartBound
        | AggregateKind::EndBound
        | AggregateKind::DeltaBounds
        | AggregateKind::NumberOfTransitions
        | AggregateKind::DurationGood
        | AggregateKind::DurationBad
        | AggregateKind::PercentGood
        | AggregateKind::PercentBad
        | AggregateKind::DurationInStateZero
        | AggregateKind::DurationInStateNonZero
        | AggregateKind::WorstQuality
        | AggregateKind::WorstQuality2
        | AggregateKind::Minimum2
        | AggregateKind::Maximum2
        | AggregateKind::MinimumActualTime2
        | AggregateKind::MaximumActualTime2
        | AggregateKind::Range2 => unreachable!(),
    };
    Some((value, quality, result_time))
}

/// 计算桶内可用（Good/按配置视为可用的 Uncertain）与不可用质量区间持续时间。
///
/// 区间起点若没有样本，则第一段按 Bad 处理；若桶内没有任何样本且桶起点前也没有
/// 样本（数据起点之前），返回 `None`。返回 `(good_ns, bad_ns, total_ns)`。
fn quality_durations(
    samples: &[HistorySample],
    bucket_samples: &[&HistorySample],
    bucket_start: SystemTime,
    bucket_end: SystemTime,
    config: AggregateConfig,
) -> Option<(i128, i128, i128)> {
    let total_ns = duration_nanos(bucket_start, bucket_end);
    if total_ns <= 0 {
        return None;
    }
    let prior = samples
        .iter()
        .rev()
        .find(|sample| sample.timestamp <= bucket_start);
    if prior.is_none() && bucket_samples.is_empty() {
        return None;
    }
    let mut current_usable = prior.is_some_and(|sample| config.usable(sample.quality));
    let mut cursor = bucket_start;
    let mut good_ns = 0i128;
    for sample in bucket_samples {
        let at = sample.timestamp.min(bucket_end);
        if at > cursor {
            if current_usable {
                good_ns += duration_nanos(cursor, at);
            }
            cursor = at;
        }
        current_usable = config.usable(sample.quality);
    }
    if cursor < bucket_end && current_usable {
        good_ns += duration_nanos(cursor, bucket_end);
    }
    let good_ns = good_ns.clamp(0, total_ns);
    Some((good_ns, total_ns - good_ns, total_ns))
}

fn time_average_bucket(
    samples: &[HistorySample],
    bucket_samples: &[&HistorySample],
    bucket_start: SystemTime,
    bucket_end: SystemTime,
    config: AggregateConfig,
) -> Option<(f64, PointQuality)> {
    let mut usable_ns = 0i128;
    let mut bad_ns = 0i128;
    let mut total_ns = 0i128;
    let mut prior_iter = samples
        .iter()
        .rev()
        .filter(|sample| sample.timestamp <= bucket_start && config.usable(sample.quality))
        .filter_map(|sample| {
            numeric_value(&sample.value).map(|value| (value, sample.timestamp, sample.quality))
        });
    let mut current = prior_iter.next();
    let mut previous = prior_iter.next();

    // 桶起点之前的保持值覆盖到桶内第一条样本。
    if let Some((_, _, quality)) = current {
        let first_time = bucket_samples
            .first()
            .map_or(bucket_end, |sample| sample.timestamp);
        let width = duration_nanos(bucket_start, first_time);
        if width > 0 {
            total_ns += width;
            if config.usable(quality) {
                usable_ns += width;
            } else {
                bad_ns += width;
            }
        }
    }

    let mut sum = 0.0;
    let mut count = 0usize;
    let mut weighted_sum = 0.0;
    let mut weighted_ns = 0i128;
    let mut segment_start = bucket_start;
    for (index, sample) in bucket_samples.iter().enumerate() {
        let sample_end = bucket_samples
            .get(index + 1)
            .map_or(bucket_end, |next| next.timestamp.min(bucket_end));
        let width = duration_nanos(sample.timestamp, sample_end);
        if width > 0 {
            total_ns += width;
            if config.usable(sample.quality) {
                usable_ns += width;
            } else {
                bad_ns += width;
            }
        }
        if !config.usable(sample.quality) {
            continue;
        }
        let Some(value) = numeric_value(&sample.value) else {
            continue;
        };
        if let Some((previous_value, previous_ns, previous_quality)) = current
            && previous_ns < sample.timestamp
        {
            let width = duration_nanos(segment_start, sample.timestamp);
            if width > 0 {
                weighted_sum += previous_value * width as f64;
                weighted_ns += width;
            }
            previous = Some((previous_value, previous_ns, previous_quality));
        }
        current = Some((value, sample.timestamp, sample.quality));
        segment_start = sample.timestamp;
        sum += value;
        count += 1;
    }
    if let Some((current_value, current_ns, _)) = current {
        let width = duration_nanos(segment_start, bucket_end);
        if width > 0 {
            let (start_value, end_value) = if config.use_sloped_extrapolation
                && let Some((previous_value, previous_ns, _)) = previous
                && current_ns > previous_ns
            {
                let slope = (current_value - previous_value)
                    / duration_nanos(previous_ns, current_ns) as f64;
                (
                    current_value + slope * duration_nanos(current_ns, segment_start) as f64,
                    current_value + slope * duration_nanos(current_ns, bucket_end) as f64,
                )
            } else {
                (current_value, current_value)
            };
            weighted_sum += (start_value + end_value) / 2.0 * width as f64;
            weighted_ns += width;
        }
    }
    let quality = config.quality(usable_ns, bad_ns, total_ns);
    let value = if weighted_ns > 0 {
        weighted_sum / weighted_ns as f64
    } else if count > 0 {
        sum / count as f64
    } else {
        return None;
    };
    Some((value, quality))
}

/// TimeAverage2 / Total2：按 Simple Bounding Values 做阶梯保持积分。
///
/// 点位模型暂未暴露 UA `Stepped` 属性，这里按 Stepped=true 语义计算；非 Good
/// （或配置视为不可用的 Uncertain）区间既不计入积分，也从平均值的分母中扣除。
/// 返回 `(平均值, 积分值, 质量)`，积分值单位为“值 × 秒”。
fn time_average2_bucket(
    samples: &[HistorySample],
    bucket_samples: &[&HistorySample],
    bucket_start: SystemTime,
    bucket_end: SystemTime,
    config: AggregateConfig,
) -> Option<(f64, f64, PointQuality)> {
    let total_ns = duration_nanos(bucket_start, bucket_end);
    if total_ns <= 0 {
        return None;
    }
    let mut current = at_time_sample(samples, bucket_start, true)
        .and_then(|(sample, _)| numeric_value(&sample.value).map(|value| (value, sample.quality)));
    let mut cursor = bucket_start;
    let mut usable_ns = 0i128;
    let mut bad_ns = 0i128;
    let mut weighted_sum = 0.0;
    let mut accumulate = |current: Option<(f64, PointQuality)>, width: i128| {
        if let Some((value, quality)) = current
            && config.usable(quality)
        {
            weighted_sum += value * width as f64;
            usable_ns += width;
        } else {
            bad_ns += width;
        }
    };
    for sample in bucket_samples {
        let at = sample.timestamp.min(bucket_end);
        if at > cursor {
            accumulate(current, duration_nanos(cursor, at));
            cursor = at;
        }
        current = numeric_value(&sample.value).map(|value| (value, sample.quality));
    }
    if cursor < bucket_end {
        accumulate(current, duration_nanos(cursor, bucket_end));
    }
    if usable_ns <= 0 {
        return None;
    }
    let average = weighted_sum / usable_ns as f64;
    let total = weighted_sum / 1_000_000_000.0;
    let quality = config.quality(usable_ns, bad_ns, total_ns);
    Some((average, total, quality))
}

fn at_time_sample(
    samples: &[HistorySample],
    requested_at: SystemTime,
    use_simple_bounds: bool,
) -> Option<(HistorySample, bool)> {
    let previous_index = samples.partition_point(|sample| sample.timestamp <= requested_at);
    let previous = previous_index.checked_sub(1).and_then(|i| samples.get(i))?;
    if previous.timestamp == requested_at {
        let mut exact = previous.clone();
        exact.timestamp = requested_at;
        return Some((exact, false));
    }
    let next = samples.get(previous_index);
    let base = previous.clone();
    let value = if use_simple_bounds {
        base.value
    } else {
        next.and_then(|next| {
            interpolate_value(
                &base.value,
                &next.value,
                base.timestamp,
                next.timestamp,
                requested_at,
            )
        })
        .unwrap_or(base.value)
    };
    Some((
        HistorySample {
            timestamp: requested_at,
            received_at: base.received_at,
            value,
            quality: base.quality,
            modification: base.modification,
        },
        true,
    ))
}

fn interpolate_value(
    previous: &PointValue,
    next: &PointValue,
    previous_at: SystemTime,
    next_at: SystemTime,
    requested_at: SystemTime,
) -> Option<PointValue> {
    let total = next_at.duration_since(previous_at).ok()?.as_secs_f64();
    if total <= 0.0 {
        return None;
    }
    let elapsed = requested_at.duration_since(previous_at).ok()?.as_secs_f64();
    let fraction = elapsed / total;
    let value = match (previous, next) {
        (PointValue::Double(a), PointValue::Double(b)) => a + (b - a) * fraction,
        (PointValue::Int32(a), PointValue::Int32(b)) => {
            f64::from(*a) + (f64::from(*b) - f64::from(*a)) * fraction
        }
        (PointValue::Int64(a), PointValue::Int64(b)) => {
            *a as f64 + (*b as f64 - *a as f64) * fraction
        }
        _ => return None,
    };
    value.is_finite().then_some(PointValue::Double(value))
}

fn enforce_capacity(samples: &mut Vec<HistorySample>, capacity: usize) {
    while samples.len() > capacity {
        samples.remove(0);
    }
}

fn boolean_value(value: &PointValue) -> Option<bool> {
    match value {
        PointValue::Boolean(value) => Some(*value),
        _ => None,
    }
}

fn numeric_value(value: &PointValue) -> Option<f64> {
    match value {
        PointValue::Double(value) => Some(*value),
        PointValue::Int32(value) => Some(f64::from(*value)),
        PointValue::Int64(value) => Some(*value as f64),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use comm_core::PointQuality;
    use std::time::{Duration, UNIX_EPOCH};

    fn points_config(history: &str, points: &str) -> PointsConfig {
        let source = format!("{history}\n{points}");
        toml::from_str(&source).expect("history test config")
    }

    fn sample(timestamp: SystemTime, value: f64) -> HistorySample {
        HistorySample {
            timestamp,
            received_at: timestamp,
            value: PointValue::Double(value),
            quality: PointQuality::Good,
            modification: None,
        }
    }

    fn sample_with_quality(
        timestamp: SystemTime,
        value: f64,
        quality: PointQuality,
    ) -> HistorySample {
        HistorySample {
            quality,
            ..sample(timestamp, value)
        }
    }

    fn base_points(extra_history: &str) -> PointsConfig {
        points_config(
            &format!("[history]\nenabled = true\ncapacity = 3\n{extra_history}"),
            r#"
[[points]]
id = "temp"
parent = "Plant"
browse_name = "Temp"
display_name = "Temp"
data_type = "double"
initial_value = 0.0
access = "read_only"
"#,
        )
    }

    fn temp_history_dir() -> std::path::PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir =
            std::env::temp_dir().join(format!("opcua-lab-history-{}-{nanos}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn from_config_respects_global_switch() {
        let disabled = points_config(
            "[history]\nenabled = false\n",
            r#"
[[points]]
id = "temp"
parent = "Plant"
browse_name = "Temp"
display_name = "Temp"
data_type = "double"
initial_value = 0.0
access = "read_only"
"#,
        );
        assert!(HistoryStore::from_config(&disabled).unwrap().is_none());
    }

    #[test]
    fn sqlite_round_trips_samples_modifications_and_deletes() {
        let dir = temp_history_dir();
        let config = base_points("sqlite_path = \"data/history.sqlite3\"\n");
        let store = HistoryStore::from_config_in(&config, &dir)
            .unwrap()
            .unwrap();
        let start = UNIX_EPOCH + Duration::from_secs(10_000);
        let at = |secs: u64| start + Duration::from_secs(secs);
        for (offset, value) in [(0, 1.0), (1, 2.0), (2, 3.0), (3, 4.0)] {
            let state = PointState {
                id: "temp".to_owned(),
                value: PointValue::Double(value),
                quality: PointQuality::Good,
                timestamp: at(offset),
                received_at_mono: std::time::Instant::now(),
                received_at_wall: at(offset),
                revision: offset,
            };
            store.record("temp", &state);
        }
        let results = store.update_data(
            "temp",
            HistoryUpdateMode::Replace,
            &[HistorySample {
                timestamp: at(1),
                received_at: at(1) + Duration::from_millis(5),
                value: PointValue::Double(20.0),
                quality: PointQuality::Good,
                modification: None,
            }],
            Some("operator"),
        );
        assert_eq!(results, vec![StatusCode::Good]);
        assert_eq!(store.clear_modified("temp", Some(at(2)), Some(at(2))), 1);
        assert_eq!(store.delete_raw("temp", Some(at(3)), Some(at(3))), 1);
        drop(store);

        let reopened = HistoryStore::from_config_in(&config, &dir)
            .unwrap()
            .unwrap();
        let page = reopened.read_raw_page("temp", None, None, 0, 0, false);
        assert_eq!(page.samples.len(), 2);
        assert_eq!(page.samples[0].value, PointValue::Double(20.0));
        assert_eq!(
            page.samples[0].received_at,
            at(1) + Duration::from_millis(5)
        );
        let modification = page.samples[0].modification.as_ref().unwrap();
        assert_eq!(modification.update_type, HistoryUpdateType::Replace);
        assert_eq!(modification.user_name.as_deref(), Some("operator"));
        assert_eq!(page.samples[1].value, PointValue::Double(3.0));
        assert!(page.samples[1].modification.is_none());

        assert_eq!(reopened.delete_raw("temp", None, None), 2);
        drop(reopened);
        let empty = HistoryStore::from_config_in(&config, &dir)
            .unwrap()
            .unwrap();
        assert_eq!(empty.sample_count("temp"), 0);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn store_caps_capacity_and_orders_by_timestamp() {
        let config = base_points("");
        let store = HistoryStore::from_config(&config).unwrap().unwrap();
        let start = UNIX_EPOCH + Duration::from_secs(1_000);
        let state = |offset_ms: u64, value: f64| PointState {
            id: "temp".to_owned(),
            value: PointValue::Double(value),
            quality: PointQuality::Good,
            timestamp: start + Duration::from_millis(offset_ms),
            received_at_mono: std::time::Instant::now(),
            received_at_wall: start + Duration::from_millis(offset_ms),
            revision: 1,
        };
        store.record("temp", &state(200, 2.0));
        store.record("temp", &state(0, 0.0));
        store.record("temp", &state(300, 3.0));
        store.record("temp", &state(100, 1.0));
        assert_eq!(store.sample_count("temp"), 3);
        let page = store.read_raw_page("temp", None, None, 0, 0, false);
        let values: Vec<_> = page
            .samples
            .iter()
            .map(|sample| match sample.value {
                PointValue::Double(value) => value,
                _ => panic!("double expected"),
            })
            .collect();
        assert_eq!(values, vec![1.0, 2.0, 3.0]);
    }

    #[test]
    fn sample_interval_deadband_and_disabled_point() {
        let config = points_config(
            "[history]\nenabled = true\ncapacity = 10\nsample_interval_ms = 1000\n",
            r#"
[[points]]
id = "temp"
parent = "Plant"
browse_name = "Temp"
display_name = "Temp"
data_type = "double"
initial_value = 0.0
access = "read_only"

[[points]]
id = "dead"
parent = "Plant"
browse_name = "Dead"
display_name = "Dead"
data_type = "double"
initial_value = 0.0
access = "read_only"
deadband = 1.0

[[points]]
id = "off"
parent = "Plant"
browse_name = "Off"
display_name = "Off"
data_type = "double"
initial_value = 0.0
access = "read_only"
history = false
"#,
        );
        let store = HistoryStore::from_config(&config).unwrap().unwrap();
        let start = UNIX_EPOCH + Duration::from_secs(2_000);
        let make = |id: &str, offset_ms: u64, value: f64| PointState {
            id: id.to_owned(),
            value: PointValue::Double(value),
            quality: PointQuality::Good,
            timestamp: start + Duration::from_millis(offset_ms),
            received_at_mono: std::time::Instant::now(),
            received_at_wall: start + Duration::from_millis(offset_ms),
            revision: 1,
        };

        store.record("temp", &make("temp", 0, 1.0));
        store.record("temp", &make("temp", 500, 2.0));
        store.record("temp", &make("temp", 1000, 3.0));
        assert_eq!(store.sample_count("temp"), 2, "500ms 应被采样间隔过滤");

        // dead 继承全局 1000ms 间隔：使用 2s 间隔 + 死区。
        store.record("dead", &make("dead", 0, 100.0));
        store.record("dead", &make("dead", 2000, 100.5));
        store.record("dead", &make("dead", 4000, 102.0));
        assert_eq!(store.sample_count("dead"), 2, "100.5 应被死区过滤");

        store.record("off", &make("off", 0, 1.0));
        assert!(!store.point_enabled("off"));
        assert_eq!(store.sample_count("off"), 0);
    }

    #[test]
    fn read_raw_page_filters_bounds_and_paginates() {
        let config = base_points("");
        let store = HistoryStore::from_config(&config).unwrap().unwrap();
        let start = UNIX_EPOCH + Duration::from_secs(3_000);
        let samples = vec![
            sample(start, 10.0),
            sample(start + Duration::from_secs(1), 20.0),
            sample(start + Duration::from_secs(2), 30.0),
            sample(start + Duration::from_secs(3), 40.0),
        ];
        store
            .points
            .lock()
            .unwrap()
            .insert("temp".to_owned(), samples);

        // 范围过滤 + 边界样本（前后各补一条）。
        let page = store.read_raw_page(
            "temp",
            Some(start + Duration::from_secs(1)),
            Some(start + Duration::from_secs(2)),
            0,
            0,
            true,
        );
        let values: Vec<_> = page
            .samples
            .iter()
            .map(|sample| match sample.value {
                PointValue::Double(value) => value,
                _ => panic!("double expected"),
            })
            .collect();
        assert_eq!(values, vec![10.0, 20.0, 30.0, 40.0]);
        assert_eq!(page.next_offset, None);

        // 分页：每页 2 条，偏移接续。
        let first = store.read_raw_page("temp", None, None, 2, 0, false);
        assert_eq!(first.samples.len(), 2);
        assert_eq!(first.next_offset, Some(2));
        let second = store.read_raw_page("temp", None, None, 2, 2, false);
        assert_eq!(second.samples.len(), 2);
        assert_eq!(second.next_offset, None);
    }

    #[test]
    fn update_data_modes_and_delete_range() {
        let config = points_config(
            "[history]\nenabled = true\ncapacity = 8\n",
            r#"
[[points]]
id = "temp"
parent = "Plant"
browse_name = "Temp"
display_name = "Temp"
data_type = "double"
initial_value = 0.0
access = "read_only"
"#,
        );
        let store = HistoryStore::from_config(&config).unwrap().unwrap();
        let start = UNIX_EPOCH + Duration::from_secs(4_000);
        let at = |secs: u64| start + Duration::from_secs(secs);
        let results = store.update_data(
            "temp",
            HistoryUpdateMode::Insert,
            &[sample(at(0), 1.0), sample(at(1), 2.0)],
            None,
        );
        assert_eq!(results, vec![StatusCode::Good, StatusCode::Good]);
        let results = store.update_data(
            "temp",
            HistoryUpdateMode::Insert,
            &[sample(at(1), 9.0), sample(at(2), 3.0)],
            None,
        );
        assert_eq!(results, vec![StatusCode::BadEntryExists, StatusCode::Good]);
        let results = store.update_data(
            "temp",
            HistoryUpdateMode::Replace,
            &[sample(at(2), 30.0), sample(at(9), 1.0)],
            None,
        );
        assert_eq!(
            results,
            vec![StatusCode::Good, StatusCode::BadNoEntryExists]
        );
        let results = store.update_data(
            "temp",
            HistoryUpdateMode::Update,
            &[sample(at(0), 10.0), sample(at(3), 4.0)],
            None,
        );
        assert_eq!(results, vec![StatusCode::Good, StatusCode::Good]);
        let results = store.update_data(
            "temp",
            HistoryUpdateMode::Remove,
            &[sample(at(3), 0.0), sample(at(9), 0.0)],
            None,
        );
        assert_eq!(
            results,
            vec![StatusCode::Good, StatusCode::BadNoEntryExists]
        );
        let page = store.read_raw_page("temp", None, None, 0, 0, false);
        let values: Vec<_> = page
            .samples
            .iter()
            .map(|sample| match sample.value {
                PointValue::Double(value) => value,
                _ => panic!("double expected"),
            })
            .collect();
        assert_eq!(values, vec![10.0, 2.0, 30.0]);
        assert_eq!(store.delete_raw("temp", Some(at(0)), Some(at(1))), 2);
        let page = store.read_raw_page("temp", None, None, 0, 0, false);
        assert_eq!(page.samples.len(), 1);
    }

    #[test]
    fn read_at_time_interpolates_holds_and_reports_before_first() {
        let config = points_config(
            "[history]\nenabled = true\ncapacity = 8\n",
            r#"
[[points]]
id = "temp"
parent = "Plant"
browse_name = "Temp"
display_name = "Temp"
data_type = "double"
initial_value = 0.0
access = "read_only"
"#,
        );
        let store = HistoryStore::from_config(&config).unwrap().unwrap();
        let start = UNIX_EPOCH + Duration::from_secs(5_000);
        let at = |secs: u64| start + Duration::from_secs(secs);
        store.update_data(
            "temp",
            HistoryUpdateMode::Insert,
            &[sample(at(0), 10.0), sample(at(2), 20.0)],
            None,
        );
        let request = [at(0) - Duration::from_secs(1), at(0), at(1), at(2), at(3)];

        let interpolated = store.read_at_time_page("temp", &request, false, 0);
        assert_eq!(interpolated.entries.len(), 5);
        assert!(interpolated.entries[0].sample.is_none());
        let values: Vec<_> = interpolated
            .entries
            .iter()
            .skip(1)
            .map(|entry| match entry.sample.as_ref().expect("sample").value {
                PointValue::Double(value) => value,
                _ => panic!("double expected"),
            })
            .collect();
        assert_eq!(values, vec![10.0, 15.0, 20.0, 20.0]);
        assert_eq!(
            interpolated.entries[2].sample.as_ref().unwrap().timestamp,
            at(1)
        );
        assert!(!interpolated.entries[0].interpolated);
        assert!(!interpolated.entries[1].interpolated);
        assert!(interpolated.entries[2].interpolated);
        assert!(!interpolated.entries[3].interpolated);
        assert!(interpolated.entries[4].interpolated);

        let simple = store.read_at_time_page("temp", &request, true, 0);
        assert!(simple.entries[2].interpolated);
        let values: Vec<_> = simple
            .entries
            .iter()
            .skip(1)
            .map(|entry| match entry.sample.as_ref().expect("sample").value {
                PointValue::Double(value) => value,
                _ => panic!("double expected"),
            })
            .collect();
        assert_eq!(values, vec![10.0, 10.0, 20.0, 20.0]);
    }

    #[test]
    fn modified_history_tracks_update_types_and_clear_keeps_raw() {
        let config = points_config(
            "[history]\nenabled = true\ncapacity = 8\n",
            r#"
[[points]]
id = "temp"
parent = "Plant"
browse_name = "Temp"
display_name = "Temp"
data_type = "double"
initial_value = 0.0
access = "read_only"
"#,
        );
        let store = HistoryStore::from_config(&config).unwrap().unwrap();
        let start = UNIX_EPOCH + Duration::from_secs(6_000);
        let at = |secs: u64| start + Duration::from_secs(secs);
        store.update_data(
            "temp",
            HistoryUpdateMode::Insert,
            &[sample(at(0), 1.0), sample(at(1), 2.0)],
            Some("operator"),
        );
        store.update_data(
            "temp",
            HistoryUpdateMode::Replace,
            &[sample(at(1), 2.5)],
            Some("operator"),
        );
        store.update_data(
            "temp",
            HistoryUpdateMode::Update,
            &[sample(at(2), 3.0)],
            None,
        );
        let page = store.read_modified_page("temp", None, None, 0, 0, false);
        let types: Vec<_> = page
            .samples
            .iter()
            .map(|sample| sample.modification.as_ref().unwrap().update_type)
            .collect();
        assert_eq!(
            types,
            vec![
                HistoryUpdateType::Insert,
                HistoryUpdateType::Replace,
                HistoryUpdateType::Update
            ]
        );
        assert_eq!(
            page.samples[0]
                .modification
                .as_ref()
                .unwrap()
                .user_name
                .as_deref(),
            Some("operator")
        );
        assert_eq!(store.clear_modified("temp", Some(at(0)), Some(at(1))), 2);
        let modified = store.read_modified_page("temp", None, None, 0, 0, false);
        assert_eq!(modified.samples.len(), 1);
        assert_eq!(
            modified.samples[0]
                .modification
                .as_ref()
                .unwrap()
                .update_type,
            HistoryUpdateType::Update
        );
        let raw = store.read_raw_page("temp", None, None, 0, 0, false);
        assert_eq!(raw.samples.len(), 3);
    }

    #[test]
    fn read_processed_aggregates_and_time_average_holds_value() {
        let config = points_config(
            "[history]\nenabled = true\ncapacity = 16\n",
            r#"
[[points]]
id = "temp"
parent = "Plant"
browse_name = "Temp"
display_name = "Temp"
data_type = "double"
initial_value = 0.0
access = "read_only"
"#,
        );
        let store = HistoryStore::from_config(&config).unwrap().unwrap();
        let start = UNIX_EPOCH + Duration::from_secs(7_000);
        let at = |secs: u64| start + Duration::from_secs(secs);
        store.update_data(
            "temp",
            HistoryUpdateMode::Insert,
            &[
                sample(at(0), 1.0),
                sample(at(1), 2.0),
                sample(at(2), 3.0),
                sample(at(3), 4.0),
            ],
            None,
        );
        let interval = Duration::from_secs(120);
        let average = store
            .read_processed_page(
                "temp",
                at(0),
                at(120),
                interval,
                AggregateKind::Average,
                AggregateConfig::default(),
                0,
            )
            .unwrap();
        assert_eq!(average.samples.len(), 1);
        assert_eq!(average.samples[0].value, AggregateValue::Double(2.5));
        let minimum = store
            .read_processed_page(
                "temp",
                at(0),
                at(120),
                interval,
                AggregateKind::Minimum,
                AggregateConfig::default(),
                0,
            )
            .unwrap();
        assert_eq!(minimum.samples[0].value, AggregateValue::Double(1.0));
        let maximum = store
            .read_processed_page(
                "temp",
                at(0),
                at(120),
                interval,
                AggregateKind::Maximum,
                AggregateConfig::default(),
                0,
            )
            .unwrap();
        assert_eq!(maximum.samples[0].value, AggregateValue::Double(4.0));
        let count = store
            .read_processed_page(
                "temp",
                at(0),
                at(120),
                interval,
                AggregateKind::Count,
                AggregateConfig::default(),
                0,
            )
            .unwrap();
        assert_eq!(count.samples[0].value, AggregateValue::UInt32(4));

        // 单样本 + 1ms 桶的 TimeAverage 保持最后值；1005 个桶触发分页。
        let single = HistoryStore::from_config(&config).unwrap().unwrap();
        single.update_data(
            "temp",
            HistoryUpdateMode::Insert,
            &[sample(at(0), 7.0)],
            None,
        );
        let page = single
            .read_processed_page(
                "temp",
                at(0),
                at(0) + Duration::from_millis(1005),
                Duration::from_millis(1),
                AggregateKind::TimeAverage,
                AggregateConfig::default(),
                0,
            )
            .unwrap();
        assert_eq!(page.samples.len(), MAX_VALUES_PER_READ);
        assert!(page.next_offset.is_some());
        let second = single
            .read_processed_page(
                "temp",
                at(0),
                at(0) + Duration::from_millis(1005),
                Duration::from_millis(1),
                AggregateKind::TimeAverage,
                AggregateConfig::default(),
                page.next_offset.unwrap(),
            )
            .unwrap();
        assert_eq!(second.samples.len(), 5);
        assert!(second.next_offset.is_none());
        match second.samples[0].value {
            AggregateValue::Double(value) => assert!((value - 7.0).abs() < 1e-9),
            other => panic!("预期 Double，实际 {other:?}"),
        }
    }

    #[test]
    fn sqlite_background_writer_flushes_while_store_stays_open() {
        let dir = temp_history_dir();
        let config = base_points("sqlite_path = \"data/history.sqlite3\"\n");
        let store = HistoryStore::from_config_in(&config, &dir)
            .unwrap()
            .unwrap();
        let start = UNIX_EPOCH + Duration::from_secs(12_000);
        for offset in 0..3 {
            let state = PointState {
                id: "temp".to_owned(),
                value: PointValue::Double(offset as f64),
                quality: PointQuality::Good,
                timestamp: start + Duration::from_secs(offset),
                received_at_mono: std::time::Instant::now(),
                received_at_wall: start + Duration::from_secs(offset),
                revision: offset,
            };
            store.record("temp", &state);
        }
        store.flush_sqlite();
        let observer = HistoryStore::from_config_in(&config, &dir)
            .unwrap()
            .unwrap();
        assert_eq!(observer.sample_count("temp"), 3);
        drop(observer);
        drop(store);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn aggregate_config_controls_quality_percentages_and_uncertain_values() {
        let config = base_points("");
        let store = HistoryStore::from_config(&config).unwrap().unwrap();
        let start = UNIX_EPOCH + Duration::from_secs(8_000);
        let at = |millis: u64| start + Duration::from_millis(millis);
        store.update_data(
            "temp",
            HistoryUpdateMode::Insert,
            &[
                sample(at(0), 1.0),
                sample_with_quality(at(10), 10.0, PointQuality::Bad),
                sample(at(20), 3.0),
            ],
            None,
        );
        let interval = Duration::from_millis(100);
        let aggregate = |aggregate_config| {
            store
                .read_processed_page(
                    "temp",
                    at(0),
                    at(100),
                    interval,
                    AggregateKind::Average,
                    aggregate_config,
                    0,
                )
                .unwrap()
        };

        let uncertain = aggregate(AggregateConfig::default());
        assert_eq!(uncertain.samples[0].value, AggregateValue::Double(2.0));
        assert_eq!(uncertain.samples[0].quality, PointQuality::Uncertain);

        // 三段时长 10ms / 10ms / 80ms，Bad 占 10%。
        let bad = aggregate(AggregateConfig {
            percent_data_bad: 10,
            ..AggregateConfig::default()
        });
        assert_eq!(bad.samples[0].quality, PointQuality::Bad);

        let good = aggregate(AggregateConfig {
            percent_data_good: 50,
            ..AggregateConfig::default()
        });
        assert_eq!(good.samples[0].quality, PointQuality::Good);

        let uncertain_store = HistoryStore::from_config(&config).unwrap().unwrap();
        uncertain_store.update_data(
            "temp",
            HistoryUpdateMode::Insert,
            &[
                sample(at(0), 1.0),
                sample_with_quality(at(10), 10.0, PointQuality::Uncertain),
                sample(at(20), 3.0),
            ],
            None,
        );
        let treat_as_bad = uncertain_store
            .read_processed_page(
                "temp",
                at(0),
                at(100),
                interval,
                AggregateKind::Average,
                AggregateConfig {
                    treat_uncertain_as_bad: true,
                    ..AggregateConfig::default()
                },
                0,
            )
            .unwrap();
        assert_eq!(treat_as_bad.samples[0].value, AggregateValue::Double(2.0));
        let keep_uncertain = uncertain_store
            .read_processed_page(
                "temp",
                at(0),
                at(100),
                interval,
                AggregateKind::Average,
                AggregateConfig::default(),
                0,
            )
            .unwrap();
        match keep_uncertain.samples[0].value {
            AggregateValue::Double(value) => {
                assert!((value - (14.0 / 3.0)).abs() < 1e-9);
            }
            other => panic!("预期 Double，实际 {other:?}"),
        }
    }

    #[test]
    fn aggregate_config_time_average_weights_hold_quality_duration() {
        let config = base_points("");
        let store = HistoryStore::from_config(&config).unwrap().unwrap();
        let start = UNIX_EPOCH + Duration::from_secs(8_050);
        let at = |millis: i128| {
            if millis >= 0 {
                start + Duration::from_millis(millis as u64)
            } else {
                start - Duration::from_millis((-millis) as u64)
            }
        };
        store.update_data(
            "temp",
            HistoryUpdateMode::Insert,
            &[
                sample(at(-100), 1.0),
                sample_with_quality(at(90), 10.0, PointQuality::Bad),
            ],
            None,
        );
        // 保持值覆盖 [0,90ms]，Bad 样本仅占 [90,100ms]：可用时长 90%。
        let default = store
            .read_processed_page(
                "temp",
                at(0),
                at(100),
                Duration::from_millis(100),
                AggregateKind::TimeAverage,
                AggregateConfig::default(),
                0,
            )
            .unwrap();
        assert_eq!(default.samples[0].value, AggregateValue::Double(1.0));
        assert_eq!(default.samples[0].quality, PointQuality::Uncertain);
        let good = store
            .read_processed_page(
                "temp",
                at(0),
                at(100),
                Duration::from_millis(100),
                AggregateKind::TimeAverage,
                AggregateConfig {
                    percent_data_good: 90,
                    ..AggregateConfig::default()
                },
                0,
            )
            .unwrap();
        assert_eq!(good.samples[0].quality, PointQuality::Good);
    }

    #[test]
    fn aggregate_config_sloped_extrapolation_extends_time_average() {
        let config = base_points("");
        let store = HistoryStore::from_config(&config).unwrap().unwrap();
        let start = UNIX_EPOCH + Duration::from_secs(8_100);
        let at = |millis: u64| start + Duration::from_millis(millis);
        store.update_data(
            "temp",
            HistoryUpdateMode::Insert,
            &[sample(at(0), 1.0), sample(at(50), 2.0)],
            None,
        );
        let interval = Duration::from_millis(100);
        let aggregate = |use_sloped_extrapolation| {
            store
                .read_processed_page(
                    "temp",
                    at(0),
                    at(100),
                    interval,
                    AggregateKind::TimeAverage,
                    AggregateConfig {
                        use_sloped_extrapolation,
                        ..AggregateConfig::default()
                    },
                    0,
                )
                .unwrap()
        };
        let stepped = aggregate(false);
        assert_eq!(stepped.samples[0].value, AggregateValue::Double(1.5));
        let sloped = aggregate(true);
        assert_eq!(sloped.samples[0].value, AggregateValue::Double(1.75));
    }

    #[test]
    fn aggregate_config_reads_details_and_server_defaults() {
        let details = AggregateConfiguration {
            use_server_capabilities_defaults: false,
            treat_uncertain_as_bad: true,
            percent_data_bad: 30,
            percent_data_good: 50,
            use_sloped_extrapolation: true,
        };
        let config = AggregateConfig::from_details(&details);
        assert!(config.treat_uncertain_as_bad);
        assert_eq!(config.percent_data_bad, 30);
        assert_eq!(config.percent_data_good, 50);
        assert!(config.use_sloped_extrapolation);

        let defaults = AggregateConfiguration {
            use_server_capabilities_defaults: true,
            ..details
        };
        let config = AggregateConfig::from_details(&defaults);
        assert!(!config.treat_uncertain_as_bad);
        assert_eq!(config.percent_data_bad, 100);
        assert_eq!(config.percent_data_good, 100);
        assert!(!config.use_sloped_extrapolation);
    }

    #[test]
    fn retention_drops_expired_samples_on_record_and_read() {
        let config = base_points("retention_secs = 1\n");
        let store = HistoryStore::from_config(&config).unwrap().unwrap();
        let now = SystemTime::now();
        let expired = now - Duration::from_secs(5);
        let state = |timestamp: SystemTime, value: f64| PointState {
            id: "temp".to_owned(),
            value: PointValue::Double(value),
            quality: PointQuality::Good,
            timestamp,
            received_at_mono: std::time::Instant::now(),
            received_at_wall: timestamp,
            revision: 1,
        };
        store.record("temp", &state(expired, 1.0));
        assert_eq!(store.sample_count("temp"), 0, "过期样本不应写入");
        store.record("temp", &state(now - Duration::from_millis(500), 2.0));
        store.record("temp", &state(now, 3.0));
        assert_eq!(store.sample_count("temp"), 2);
        let page = store.read_raw_page("temp", None, None, 0, 0, false);
        assert_eq!(page.samples.len(), 2);
    }

    #[test]
    fn retention_uses_receive_time_and_clamps_future_source_timestamps() {
        let config = base_points("retention_secs = 1\n");
        let store = HistoryStore::from_config(&config).unwrap().unwrap();
        let now = SystemTime::now();
        let state = |timestamp: SystemTime, received_at_wall: SystemTime, value: f64| PointState {
            id: "temp".to_owned(),
            value: PointValue::Double(value),
            quality: PointQuality::Good,
            timestamp,
            received_at_mono: std::time::Instant::now(),
            received_at_wall,
            revision: 1,
        };
        // 设备时钟落后：源时间在保留期之外，但服务端刚收到，应保留。
        store.record("temp", &state(now - Duration::from_secs(86_400), now, 1.0));
        // 设备时钟超前：源时间超过容差，钳制为接收时间，不会永久占用窗口。
        store.record("temp", &state(now + Duration::from_secs(86_400), now, 2.0));
        assert_eq!(store.sample_count("temp"), 2);
        let page = store.read_raw_page("temp", None, None, 0, 0, false);
        assert_eq!(page.samples.len(), 2);
        assert_eq!(page.samples[0].timestamp, now - Duration::from_secs(86_400));
        let clamped = page
            .samples
            .iter()
            .find(|sample| sample.value == PointValue::Double(2.0))
            .expect("clamped sample");
        assert_eq!(clamped.timestamp, now);

        // 周期清扫按接收时间淘汰：接收时间超过保留期的样本被移除。
        assert_eq!(store.sweep_expired_at(now + Duration::from_secs(5)), 2);
        assert_eq!(store.sample_count("temp"), 0);
    }

    #[test]
    fn update_data_checks_source_skew_and_receive_retention() {
        let config = base_points("retention_secs = 60\n");
        let store = HistoryStore::from_config(&config).unwrap().unwrap();
        let now = SystemTime::now();
        let entry = |timestamp: SystemTime, received_at: SystemTime, value: f64| HistorySample {
            timestamp,
            received_at,
            value: PointValue::Double(value),
            quality: PointQuality::Good,
            modification: None,
        };
        let results = store.update_data(
            "temp",
            HistoryUpdateMode::Insert,
            &[
                entry(now + Duration::from_secs(600), now, 1.0),
                entry(now, now - Duration::from_secs(120), 2.0),
                entry(now - Duration::from_secs(86_400), now, 3.0),
            ],
            None,
        );
        assert_eq!(
            results,
            vec![
                StatusCode::BadInvalidArgument,
                StatusCode::BadInvalidArgument,
                StatusCode::Good,
            ]
        );
        let page = store.read_raw_page("temp", None, None, 0, 0, false);
        assert_eq!(page.samples.len(), 1);
        assert_eq!(page.samples[0].timestamp, now - Duration::from_secs(86_400));
    }

    #[test]
    fn sweep_expired_removes_sqlite_rows_for_idle_points() {
        let dir = temp_history_dir();
        let config = base_points("retention_secs = 1\nsqlite_path = \"data/history.sqlite3\"\n");
        let store = HistoryStore::from_config_in(&config, &dir)
            .unwrap()
            .unwrap();
        let now = SystemTime::now();
        let state = PointState {
            id: "temp".to_owned(),
            value: PointValue::Double(1.0),
            quality: PointQuality::Good,
            timestamp: now,
            received_at_mono: std::time::Instant::now(),
            received_at_wall: now,
            revision: 1,
        };
        store.record("temp", &state);
        store.flush_sqlite();
        let db_path = dir.join("data/history.sqlite3");
        let count_rows = || -> i64 {
            rusqlite::Connection::open(&db_path)
                .unwrap()
                .query_row("SELECT COUNT(*) FROM history_samples", [], |row| row.get(0))
                .unwrap()
        };
        assert_eq!(count_rows(), 1);
        store.sweep_expired_at(now + Duration::from_secs(10));
        store.flush_sqlite();
        assert_eq!(count_rows(), 0);
    }

    #[test]
    fn sqlite_open_migrates_legacy_db_without_received_column() {
        let dir = temp_history_dir();
        let db_dir = dir.join("data");
        std::fs::create_dir_all(&db_dir).unwrap();
        let db_path = db_dir.join("history.sqlite3");
        {
            let connection = rusqlite::Connection::open(&db_path).unwrap();
            connection
                .execute_batch(
                    "CREATE TABLE history_samples (
                        id INTEGER PRIMARY KEY AUTOINCREMENT,
                        point_id TEXT NOT NULL,
                        timestamp_ns INTEGER NOT NULL,
                        value_json TEXT NOT NULL,
                        quality INTEGER NOT NULL,
                        update_type INTEGER NOT NULL DEFAULT 1
                    );
                    CREATE TABLE history_event_records (
                        event_id BLOB PRIMARY KEY,
                        source TEXT NOT NULL,
                        source_name TEXT NOT NULL,
                        event_type_blob BLOB NOT NULL,
                        source_node_blob BLOB NOT NULL,
                        time_ns INTEGER NOT NULL,
                        receive_time_ns INTEGER NOT NULL,
                        locale TEXT NOT NULL,
                        message TEXT NOT NULL,
                        severity INTEGER NOT NULL,
                        fields_blob BLOB NOT NULL
                    );",
                )
                .unwrap();
        }
        let config = base_points("retention_secs = 3600\nsqlite_path = \"data/history.sqlite3\"\n");
        let store = HistoryStore::from_config_in(&config, &dir)
            .unwrap()
            .unwrap();
        let now = SystemTime::now();
        let state = PointState {
            id: "temp".to_owned(),
            value: PointValue::Double(1.0),
            quality: PointQuality::Good,
            timestamp: now,
            received_at_mono: std::time::Instant::now(),
            received_at_wall: now,
            revision: 1,
        };
        store.record("temp", &state);
        assert_eq!(store.sample_count("temp"), 1);
    }

    #[test]
    fn merge_from_preserves_enabled_samples_and_applies_new_capacity() {
        let points = r#"
[[points]]
id = "temp"
parent = "Plant"
browse_name = "Temp"
display_name = "Temp"
data_type = "double"
initial_value = 0.0
access = "read_only"
"#;
        let old = HistoryStore::from_config(&points_config(
            "[history]\nenabled = true\ncapacity = 8\n",
            points,
        ))
        .unwrap()
        .unwrap();
        let start = UNIX_EPOCH + Duration::from_secs(9_000);
        old.update_data(
            "temp",
            HistoryUpdateMode::Insert,
            &[
                sample(start, 10.0),
                sample(start + Duration::from_secs(1), 20.0),
                sample(start + Duration::from_secs(2), 30.0),
            ],
            None,
        );
        let new = HistoryStore::from_config(&points_config(
            "[history]\nenabled = true\ncapacity = 2\n",
            points,
        ))
        .unwrap()
        .unwrap();
        new.merge_from(&old);
        new.merge_from(&old);
        let page = new.read_raw_page("temp", None, None, 0, 0, false);
        assert_eq!(page.samples.len(), 2, "应按新容量裁剪并避免重复合并");
        let values: Vec<_> = page
            .samples
            .iter()
            .map(|sample| match sample.value {
                PointValue::Double(value) => value,
                _ => panic!("double expected"),
            })
            .collect();
        assert_eq!(values, vec![20.0, 30.0]);
    }
    #[test]
    fn read_processed_supports_range_delta_total_and_duration_percent() {
        let config = points_config(
            "[history]\nenabled = true\ncapacity = 16\n",
            r#"
[[points]]
id = "temp"
parent = "Plant"
browse_name = "Temp"
display_name = "Temp"
data_type = "double"
initial_value = 0.0
access = "read_only"
"#,
        );
        let store = HistoryStore::from_config(&config).unwrap().unwrap();
        let start = UNIX_EPOCH + Duration::from_secs(8_000);
        let at = |secs: u64| start + Duration::from_secs(secs);
        store.update_data(
            "temp",
            HistoryUpdateMode::Insert,
            &[
                sample(at(0), 1.0),
                sample(at(1), 2.0),
                sample(at(2), 3.0),
                sample(at(3), 4.0),
            ],
            None,
        );
        let interval = Duration::from_secs(120);
        let read = |kind| {
            store
                .read_processed_page(
                    "temp",
                    at(0),
                    at(120),
                    interval,
                    kind,
                    AggregateConfig::default(),
                    0,
                )
                .unwrap()
        };
        let range = read(AggregateKind::Range);
        assert_eq!(range.samples[0].value, AggregateValue::Double(3.0));
        let delta = read(AggregateKind::Delta);
        assert_eq!(delta.samples[0].value, AggregateValue::Double(3.0));
        let total = read(AggregateKind::Total);
        match total.samples[0].value {
            AggregateValue::Double(value) => assert!((value - 474.0).abs() < 1e-9),
            other => panic!("预期 Double，实际 {other:?}"),
        }
        let duration_good = read(AggregateKind::DurationGood);
        match duration_good.samples[0].value {
            AggregateValue::Double(value) => assert!((value - 120_000.0).abs() < 1e-9),
            other => panic!("预期 Double，实际 {other:?}"),
        }
        let duration_bad = read(AggregateKind::DurationBad);
        assert_eq!(duration_bad.samples[0].value, AggregateValue::Double(0.0));
        let percent_good = read(AggregateKind::PercentGood);
        match percent_good.samples[0].value {
            AggregateValue::Double(value) => assert!((value - 100.0).abs() < 1e-9),
            other => panic!("预期 Double，实际 {other:?}"),
        }
        let percent_bad = read(AggregateKind::PercentBad);
        assert_eq!(percent_bad.samples[0].value, AggregateValue::Double(0.0));

        // 质量区间：0s Good、30s Bad、60s Good，120s 桶 -> Good 90s / Bad 30s。
        let mixed = HistoryStore::from_config(&config).unwrap().unwrap();
        mixed.update_data(
            "temp",
            HistoryUpdateMode::Insert,
            &[
                sample_with_quality(at(0), 1.0, PointQuality::Good),
                sample_with_quality(at(30), 99.0, PointQuality::Bad),
                sample_with_quality(at(60), 3.0, PointQuality::Good),
            ],
            None,
        );
        let read_mixed = |kind| {
            mixed
                .read_processed_page(
                    "temp",
                    at(0),
                    at(120),
                    interval,
                    kind,
                    AggregateConfig::default(),
                    0,
                )
                .unwrap()
        };
        let good = read_mixed(AggregateKind::DurationGood);
        match good.samples[0].value {
            AggregateValue::Double(value) => assert!((value - 90_000.0).abs() < 1e-9),
            other => panic!("预期 Double，实际 {other:?}"),
        }
        assert_eq!(good.samples[0].quality, PointQuality::Good);
        let bad = read_mixed(AggregateKind::DurationBad);
        match bad.samples[0].value {
            AggregateValue::Double(value) => assert!((value - 30_000.0).abs() < 1e-9),
            other => panic!("预期 Double，实际 {other:?}"),
        }
        let percent_good = read_mixed(AggregateKind::PercentGood);
        match percent_good.samples[0].value {
            AggregateValue::Double(value) => assert!((value - 75.0).abs() < 1e-9),
            other => panic!("预期 Double，实际 {other:?}"),
        }
        let percent_bad = read_mixed(AggregateKind::PercentBad);
        match percent_bad.samples[0].value {
            AggregateValue::Double(value) => assert!((value - 25.0).abs() < 1e-9),
            other => panic!("预期 Double，实际 {other:?}"),
        }
        let range = read_mixed(AggregateKind::Range);
        assert_eq!(range.samples[0].value, AggregateValue::Double(2.0));
        let delta = read_mixed(AggregateKind::Delta);
        assert_eq!(delta.samples[0].value, AggregateValue::Double(2.0));
    }
    #[test]
    fn read_processed_supports_interpolative_actual_time_and_worst_quality() {
        let config = points_config(
            "[history]\nenabled = true\ncapacity = 16\n",
            r#"
[[points]]
id = "temp"
parent = "Plant"
browse_name = "Temp"
display_name = "Temp"
data_type = "double"
initial_value = 0.0
access = "read_only"
"#,
        );
        let store = HistoryStore::from_config(&config).unwrap().unwrap();
        let start = UNIX_EPOCH + Duration::from_secs(9_000);
        let at = |secs: u64| start + Duration::from_secs(secs);
        store.update_data(
            "temp",
            HistoryUpdateMode::Insert,
            &[
                sample(at(0), 5.0),
                sample(at(10), 1.0),
                sample(at(20), 4.0),
                sample(at(30), 7.0),
                sample(at(40), 3.0),
            ],
            None,
        );
        let read = |begin: u64, end: u64, kind| {
            store
                .read_processed_page(
                    "temp",
                    at(begin),
                    at(end),
                    Duration::from_secs(end - begin),
                    kind,
                    AggregateConfig::default(),
                    0,
                )
                .unwrap()
        };
        let minimum = read(0, 40, AggregateKind::MinimumActualTime);
        assert_eq!(minimum.samples[0].value, AggregateValue::Double(1.0));
        assert_eq!(minimum.samples[0].timestamp, at(10));
        let maximum = read(0, 40, AggregateKind::MaximumActualTime);
        assert_eq!(maximum.samples[0].value, AggregateValue::Double(7.0));
        assert_eq!(maximum.samples[0].timestamp, at(30));
        let interpolated = read(5, 35, AggregateKind::Interpolative);
        match interpolated.samples[0].value {
            AggregateValue::Double(value) => assert!((value - 3.0).abs() < 1e-9),
            other => panic!("预期 Double，实际 {other:?}"),
        }
        assert_eq!(interpolated.samples[0].timestamp, at(5));

        let mixed = HistoryStore::from_config(&config).unwrap().unwrap();
        mixed.update_data(
            "temp",
            HistoryUpdateMode::Insert,
            &[
                sample_with_quality(at(0), 1.0, PointQuality::Good),
                sample_with_quality(at(10), 2.0, PointQuality::Uncertain),
                sample_with_quality(at(20), 3.0, PointQuality::Bad),
            ],
            None,
        );
        let worst = mixed
            .read_processed_page(
                "temp",
                at(0),
                at(40),
                Duration::from_secs(40),
                AggregateKind::WorstQuality,
                AggregateConfig::default(),
                0,
            )
            .unwrap();
        assert_eq!(
            worst.samples[0].value,
            AggregateValue::StatusCode(StatusCode::Bad)
        );
        assert_eq!(worst.samples[0].quality, PointQuality::Good);
        let uncertain_only = HistoryStore::from_config(&config).unwrap().unwrap();
        uncertain_only.update_data(
            "temp",
            HistoryUpdateMode::Insert,
            &[sample_with_quality(at(0), 1.0, PointQuality::Uncertain)],
            None,
        );
        let worst_uncertain = uncertain_only
            .read_processed_page(
                "temp",
                at(0),
                at(40),
                Duration::from_secs(40),
                AggregateKind::WorstQuality,
                AggregateConfig::default(),
                0,
            )
            .unwrap();
        assert_eq!(
            worst_uncertain.samples[0].value,
            AggregateValue::StatusCode(StatusCode::Uncertain)
        );
    }
    #[test]
    fn read_processed_supports_bounds_start_end_and_statistics() {
        let config = points_config(
            "[history]\nenabled = true\ncapacity = 16\n",
            r#"
[[points]]
id = "temp"
parent = "Plant"
browse_name = "Temp"
display_name = "Temp"
data_type = "double"
initial_value = 0.0
access = "read_only"
"#,
        );
        let store = HistoryStore::from_config(&config).unwrap().unwrap();
        let start = UNIX_EPOCH + Duration::from_secs(10_000);
        let at = |secs: u64| start + Duration::from_secs(secs);
        store.update_data(
            "temp",
            HistoryUpdateMode::Insert,
            &[
                sample(at(0), 10.0),
                sample(at(10), 20.0),
                sample(at(20), 30.0),
            ],
            None,
        );
        let read = |kind| {
            store
                .read_processed_page(
                    "temp",
                    at(0),
                    at(30),
                    Duration::from_secs(30),
                    kind,
                    AggregateConfig::default(),
                    0,
                )
                .unwrap()
        };
        let double = |kind| match read(kind).samples[0].value {
            AggregateValue::Double(value) => value,
            other => panic!("预期 Double，实际 {other:?}"),
        };
        let start_value = read(AggregateKind::Start);
        assert_eq!(start_value.samples[0].value, AggregateValue::Double(10.0));
        assert_eq!(start_value.samples[0].timestamp, at(0));
        let end_value = read(AggregateKind::End);
        assert_eq!(end_value.samples[0].value, AggregateValue::Double(30.0));
        assert_eq!(end_value.samples[0].timestamp, at(20));
        assert_eq!(double(AggregateKind::StartBound), 10.0);
        assert_eq!(double(AggregateKind::EndBound), 30.0);
        assert_eq!(double(AggregateKind::DeltaBounds), 20.0);
        assert!((double(AggregateKind::VariancePopulation) - 200.0 / 3.0).abs() < 1e-9);
        assert!((double(AggregateKind::VarianceSample) - 100.0).abs() < 1e-9);
        assert!(
            (double(AggregateKind::StandardDeviationPopulation) - (200.0_f64 / 3.0).sqrt()).abs()
                < 1e-9
        );
        assert!((double(AggregateKind::StandardDeviationSample) - 10.0).abs() < 1e-9);
        assert_eq!(read(AggregateKind::EndBound).samples[0].timestamp, at(0));
        assert_eq!(
            read(AggregateKind::Start).samples[0].quality,
            PointQuality::Good
        );

        // 单样本时样本方差/标准差按规范返回 0。
        let single = HistoryStore::from_config(&config).unwrap().unwrap();
        single.update_data(
            "temp",
            HistoryUpdateMode::Insert,
            &[sample(at(0), 42.0)],
            None,
        );
        let single_read = single
            .read_processed_page(
                "temp",
                at(0),
                at(10),
                Duration::from_secs(10),
                AggregateKind::VarianceSample,
                AggregateConfig::default(),
                0,
            )
            .unwrap();
        assert_eq!(single_read.samples[0].value, AggregateValue::Double(0.0));
    }
    #[test]
    fn read_processed_supports_state_aggregates_and_worst_quality2() {
        let config = points_config(
            "[history]\nenabled = true\ncapacity = 16\n",
            r#"
[[points]]
id = "pump"
parent = "Plant"
browse_name = "Pump"
display_name = "Pump"
data_type = "boolean"
initial_value = false
access = "read_only"
"#,
        );
        let store = HistoryStore::from_config(&config).unwrap().unwrap();
        let base = UNIX_EPOCH + Duration::from_secs(20_000);
        let at = |secs: u64| base + Duration::from_secs(secs);
        let bool_sample = |timestamp: SystemTime, value: bool| HistorySample {
            timestamp,
            received_at: timestamp,
            value: PointValue::Boolean(value),
            quality: PointQuality::Good,
            modification: None,
        };
        // 区间前 10s 的非 Bad 值作为前状态：false -> true -> false，共 2 次跳变。
        store.update_data(
            "pump",
            HistoryUpdateMode::Insert,
            &[
                bool_sample(at(0), false),
                bool_sample(at(10), false),
                bool_sample(at(20), true),
                bool_sample(at(30), true),
                bool_sample(at(40), false),
            ],
            None,
        );
        let read = |kind| {
            store
                .read_processed_page(
                    "pump",
                    at(10),
                    at(50),
                    Duration::from_secs(40),
                    kind,
                    AggregateConfig::default(),
                    0,
                )
                .unwrap()
        };
        assert_eq!(
            read(AggregateKind::NumberOfTransitions).samples[0].value,
            AggregateValue::Int32(2)
        );
        assert_eq!(
            read(AggregateKind::DurationInStateZero).samples[0].value,
            AggregateValue::Double(20_000.0)
        );
        assert_eq!(
            read(AggregateKind::DurationInStateNonZero).samples[0].value,
            AggregateValue::Double(20_000.0)
        );
        assert_eq!(
            read(AggregateKind::DurationInStateZero).samples[0].quality,
            PointQuality::Good
        );
        assert_eq!(
            read(AggregateKind::WorstQuality2).samples[0].value,
            AggregateValue::StatusCode(StatusCode::Good)
        );

        let single = HistoryStore::from_config(&config).unwrap().unwrap();
        single.update_data(
            "pump",
            HistoryUpdateMode::Insert,
            &[bool_sample(at(0), true)],
            None,
        );
        let transitions = single
            .read_processed_page(
                "pump",
                at(0),
                at(10),
                Duration::from_secs(10),
                AggregateKind::NumberOfTransitions,
                AggregateConfig::default(),
                0,
            )
            .unwrap();
        // 区间前没有非 Bad 值：按规范首个非 Bad 值计为一次跳变。
        assert_eq!(transitions.samples[0].value, AggregateValue::Int32(1));
    }
    #[test]
    fn read_processed_supports_bound_inclusive_second_series_aggregates() {
        let config = points_config(
            "[history]\nenabled = true\ncapacity = 16\n",
            r#"
[[points]]
id = "temp"
parent = "Plant"
browse_name = "Temp"
display_name = "Temp"
data_type = "double"
initial_value = 0.0
access = "read_only"
"#,
        );
        let store = HistoryStore::from_config(&config).unwrap().unwrap();
        let base = UNIX_EPOCH + Duration::from_secs(30_000);
        let at = |secs: u64| base + Duration::from_secs(secs);
        store.update_data(
            "temp",
            HistoryUpdateMode::Insert,
            &[
                sample(at(0), 2.0),
                sample(at(10), 20.0),
                sample(at(20), 30.0),
            ],
            None,
        );
        let read = |kind| {
            store
                .read_processed_page(
                    "temp",
                    at(5),
                    at(25),
                    Duration::from_secs(20),
                    kind,
                    AggregateConfig::default(),
                    0,
                )
                .unwrap()
        };
        let double = |kind| match read(kind).samples[0].value {
            AggregateValue::Double(value) => value,
            other => panic!("预期 Double，实际 {other:?}"),
        };
        // 区间起点 5s 的 StartBound 为 2.0（Stepped 保持），应参与 Minimum2 等聚合。
        assert_eq!(double(AggregateKind::Minimum2), 2.0);
        assert_eq!(double(AggregateKind::Maximum2), 30.0);
        assert_eq!(double(AggregateKind::Range2), 28.0);
        let min_actual = read(AggregateKind::MinimumActualTime2);
        assert_eq!(min_actual.samples[0].value, AggregateValue::Double(2.0));
        assert_eq!(min_actual.samples[0].timestamp, at(5));
        let max_actual = read(AggregateKind::MaximumActualTime2);
        assert_eq!(max_actual.samples[0].value, AggregateValue::Double(30.0));
        assert_eq!(max_actual.samples[0].timestamp, at(20));
        assert_eq!(read(AggregateKind::Minimum2).samples[0].timestamp, at(5));
        assert_eq!(read(AggregateKind::Range2).samples[0].timestamp, at(5));
    }
    #[test]
    fn read_processed_supports_simple_bound_time_average2_and_total2() {
        let config = points_config(
            "[history]\nenabled = true\ncapacity = 16\n",
            r#"
[[points]]
id = "temp"
parent = "Plant"
browse_name = "Temp"
display_name = "Temp"
data_type = "double"
initial_value = 0.0
access = "read_only"
"#,
        );
        let store = HistoryStore::from_config(&config).unwrap().unwrap();
        let base = UNIX_EPOCH + Duration::from_secs(40_000);
        let at = |secs: u64| base + Duration::from_secs(secs);
        store.update_data(
            "temp",
            HistoryUpdateMode::Insert,
            &[
                sample(at(0), 10.0),
                sample(at(10), 20.0),
                sample(at(20), 30.0),
            ],
            None,
        );
        let read = |kind| {
            store
                .read_processed_page(
                    "temp",
                    at(5),
                    at(25),
                    Duration::from_secs(20),
                    kind,
                    AggregateConfig::default(),
                    0,
                )
                .unwrap()
        };
        let expected_total = 10.0 * 5.0 + 20.0 * 10.0 + 30.0 * 5.0;
        assert_eq!(
            read(AggregateKind::Total2).samples[0].value,
            AggregateValue::Double(expected_total)
        );
        match read(AggregateKind::TimeAverage2).samples[0].value {
            AggregateValue::Double(value) => assert!((value - expected_total / 20.0).abs() < 1e-9),
            other => panic!("预期 Double，实际 {other:?}"),
        }

        // Bad 区间既不计入积分，也从 TimeAverage2 的分母中扣除。
        let mixed = HistoryStore::from_config(&config).unwrap().unwrap();
        mixed.update_data(
            "temp",
            HistoryUpdateMode::Insert,
            &[
                sample(at(0), 10.0),
                sample_with_quality(at(10), 20.0, PointQuality::Bad),
                sample(at(20), 30.0),
            ],
            None,
        );
        let total2 = mixed
            .read_processed_page(
                "temp",
                at(5),
                at(25),
                Duration::from_secs(20),
                AggregateKind::Total2,
                AggregateConfig::default(),
                0,
            )
            .unwrap();
        assert_eq!(total2.samples[0].value, AggregateValue::Double(200.0));
        let average2 = mixed
            .read_processed_page(
                "temp",
                at(5),
                at(25),
                Duration::from_secs(20),
                AggregateKind::TimeAverage2,
                AggregateConfig::default(),
                0,
            )
            .unwrap();
        match average2.samples[0].value {
            AggregateValue::Double(value) => assert!((value - 20.0).abs() < 1e-9),
            other => panic!("预期 Double，实际 {other:?}"),
        }
    }

    #[test]
    fn read_processed_annotation_count_returns_zero_for_every_interval() {
        let config = points_config(
            "[history]\nenabled = true\ncapacity = 16\n",
            r#"
[[points]]
id = "temp"
parent = "Plant"
browse_name = "Temp"
display_name = "Temp"
data_type = "double"
initial_value = 0.0
access = "read_only"
"#,
        );
        let store = HistoryStore::from_config(&config).unwrap().unwrap();
        let base = UNIX_EPOCH + Duration::from_secs(50_000);
        let at = |secs: u64| base + Duration::from_secs(secs);
        // 点位尚无历史记录时与其他聚合一致返回空页。
        let untracked = store
            .read_processed_page(
                "temp",
                at(0),
                at(30),
                Duration::from_secs(10),
                AggregateKind::AnnotationCount,
                AggregateConfig::default(),
                0,
            )
            .unwrap();
        assert!(untracked.samples.is_empty());

        // 有样本后，即使区间内无样本也不受值/质量影响，每个处理区间恒返回 UInt32(0)。
        store.update_data(
            "temp",
            HistoryUpdateMode::Insert,
            &[sample(at(0), 10.0), sample(at(10), 20.0)],
            None,
        );
        let empty = store
            .read_processed_page(
                "temp",
                at(40),
                at(70),
                Duration::from_secs(10),
                AggregateKind::AnnotationCount,
                AggregateConfig::default(),
                0,
            )
            .unwrap();
        assert_eq!(empty.samples.len(), 3);
        for (index, value) in empty.samples.iter().enumerate() {
            assert_eq!(value.value, AggregateValue::UInt32(0));
            assert_eq!(value.quality, PointQuality::Good);
            assert_eq!(value.timestamp, at(40 + index as u64 * 10));
        }

        let page = store
            .read_processed_page(
                "temp",
                at(0),
                at(30),
                Duration::from_secs(10),
                AggregateKind::AnnotationCount,
                AggregateConfig::default(),
                1,
            )
            .unwrap();
        assert_eq!(page.samples.len(), 2);
        assert!(
            page.samples
                .iter()
                .all(|sample| sample.value == AggregateValue::UInt32(0))
        );
        assert_eq!(page.next_offset, None);
        assert_eq!(page.samples[0].timestamp, at(10));
    }
}
