//! 服务端历史数据：内存环形缓冲 + 原生 `UA_HistoryDatabase` 回调。
//!
//! 这是 P3 的 spike 实现：先把 HistoryRead 的最小链路打通，存储只保留每点位最近
//! `capacity` 条样本，进程退出即丢失。回调运行在 open62541 服务线程，只做内存读写，
//! 不跨线程 await，也不访问网络。

use comm_core::{PointQuality, PointState, PointValue};
use open62541::{DataType as _, Server, ua};
use open62541_sys::{
    UA_Array_new, UA_DataValue, UA_HistoryData, UA_HistoryDatabase, UA_HistoryReadResponse,
    UA_HistoryReadResult, UA_HistoryReadValueId, UA_ReadRawModifiedDetails, UA_RequestHeader,
    UA_Server, UA_TYPES, UA_TYPES_DATAVALUE, UA_TimestampsToReturn,
};
use std::{
    collections::{HashMap, VecDeque},
    ffi::c_void,
    ptr,
    sync::{Arc, Mutex},
    time::{SystemTime, UNIX_EPOCH},
};

/// 每个点位保留的样本数；与 TUI 事件队列一样，用固定上限防止长期运行吃满内存。
#[cfg(test)]
pub(crate) const DEFAULT_HISTORY_CAPACITY: usize = comm_config::DEFAULT_HISTORY_CAPACITY;
/// 单次 HistoryRead 最多返回的样本数；客户端传 0 时也按这个上限截断。
pub(crate) const MAX_VALUES_PER_READ: usize = 1000;

#[derive(Debug, Clone)]
pub(crate) struct HistorySample {
    pub(crate) timestamp_ns: i128,
    pub(crate) value: PointValue,
    pub(crate) quality: PointQuality,
}

#[derive(Debug, Default)]
pub(crate) struct HistoryPage {
    pub(crate) samples: Vec<HistorySample>,
    pub(crate) next_offset: Option<usize>,
}

/// 所有 Server 实例共享的历史缓冲。键是点位配置里的 `point.id`，与 NodeId 字符串一致。
#[derive(Debug)]
pub(crate) struct HistoryStore {
    enabled: bool,
    capacity: usize,
    retention_ns: Option<i128>,
    points: Mutex<HashMap<String, VecDeque<HistorySample>>>,
}

impl HistoryStore {
    #[cfg(test)]
    pub(crate) fn new(capacity: usize) -> Self {
        Self::with_retention(capacity, None)
    }

    #[cfg(test)]
    pub(crate) fn with_retention(capacity: usize, retention: Option<std::time::Duration>) -> Self {
        Self {
            enabled: true,
            capacity: capacity.max(1),
            retention_ns: retention
                .map(|duration| i128::try_from(duration.as_nanos()).unwrap_or(i128::MAX)),
            points: Mutex::new(HashMap::new()),
        }
    }

    pub(crate) fn from_config(config: &comm_config::HistoryConfig) -> Self {
        Self {
            enabled: config.enabled,
            capacity: config.capacity.max(1),
            retention_ns: config
                .retention_secs
                .map(|seconds| i128::from(seconds).saturating_mul(1_000_000_000)),
            points: Mutex::new(HashMap::new()),
        }
    }

    pub(crate) fn enabled(&self) -> bool {
        self.enabled
    }

    pub(crate) fn record(&self, point_id: &str, state: &PointState) {
        if !self.enabled {
            return;
        }
        let timestamp_ns = unix_nanos(state.timestamp);
        let cutoff_ns = self
            .retention_ns
            .map(|retention| unix_nanos(SystemTime::now()).saturating_sub(retention));
        if cutoff_ns.is_some_and(|cutoff| timestamp_ns < cutoff) {
            return;
        }

        let mut points = self.points.lock().unwrap_or_else(|err| err.into_inner());
        let samples = points.entry(point_id.to_owned()).or_default();

        if let Some(cutoff) = cutoff_ns {
            while samples
                .front()
                .is_some_and(|sample| sample.timestamp_ns < cutoff)
            {
                samples.pop_front();
            }
        }
        if samples.len() == self.capacity {
            samples.pop_front();
        }
        samples.push_back(HistorySample {
            timestamp_ns,
            value: state.value.clone(),
            quality: state.quality,
        });
    }

    /// 按时间范围读取，返回最旧的样本优先；`max == 0` 时使用默认上限。
    #[cfg(test)]
    pub(crate) fn read(
        &self,
        point_id: &str,
        start_ns: i128,
        end_ns: i128,
        max: usize,
    ) -> Vec<HistorySample> {
        self.read_page(point_id, start_ns, end_ns, max, 0).samples
    }

    /// 分页读取：`offset` 是本页之前已返回的样本数。
    pub(crate) fn read_page(
        &self,
        point_id: &str,
        start_ns: i128,
        end_ns: i128,
        max: usize,
        offset: usize,
    ) -> HistoryPage {
        let limit = if max == 0 {
            MAX_VALUES_PER_READ
        } else {
            max.min(MAX_VALUES_PER_READ)
        };
        let cutoff_ns = self
            .retention_ns
            .map(|retention| unix_nanos(SystemTime::now()).saturating_sub(retention));
        let points = self.points.lock().unwrap_or_else(|err| err.into_inner());
        let Some(samples) = points.get(point_id) else {
            return HistoryPage::default();
        };

        let mut matching = samples
            .iter()
            .filter(|sample| sample.timestamp_ns >= start_ns && sample.timestamp_ns <= end_ns)
            .filter(|sample| cutoff_ns.is_none_or(|cutoff| sample.timestamp_ns >= cutoff))
            .skip(offset);
        let samples = matching.by_ref().take(limit).cloned().collect::<Vec<_>>();
        let next_offset = matching.next().map(|_| offset + samples.len());

        HistoryPage {
            samples,
            next_offset,
        }
    }

    #[cfg(test)]
    pub(crate) fn len(&self, point_id: &str) -> usize {
        self.points
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .get(point_id)
            .map_or(0, VecDeque::len)
    }
}

fn unix_nanos(time: SystemTime) -> i128 {
    match time.duration_since(UNIX_EPOCH) {
        Ok(duration) => duration.as_nanos().cast_signed(),
        Err(error) => -error.duration().as_nanos().cast_signed(),
    }
}

/// 把历史数据库挂到 Server 配置上。`store` 同时由 `ServerRuntime` 持有，保证回调上下文
/// 在 Server 生命周期内有效。
pub(crate) fn install(server: &Server, store: &Arc<HistoryStore>) {
    if !store.enabled() {
        return;
    }
    let context = Arc::into_raw(Arc::clone(store)).cast_mut().cast::<c_void>();
    let database = UA_HistoryDatabase {
        context,
        clear: Some(clear),
        readRaw: Some(read_raw),
        ..UA_HistoryDatabase::default()
    };

    // SAFETY: 回调上下文由 `store` 的强引用保持；Server 删除时通过 `clear` 释放该引用。
    unsafe {
        server.set_history_database(database);
    }
}

unsafe extern "C" fn clear(database: *mut UA_HistoryDatabase) {
    if database.is_null() {
        return;
    }

    // SAFETY: `context` 由 `install()` 通过 `Arc::into_raw` 创建，所有权在这里收回。
    let context = unsafe { (*database).context };
    if !context.is_null() {
        drop(unsafe { Arc::from_raw(context.cast::<HistoryStore>()) });
        unsafe {
            (*database).context = ptr::null_mut();
        }
    }
}

unsafe extern "C" fn read_raw(
    _server: *mut UA_Server,
    context: *mut c_void,
    _session_id: *const open62541_sys::UA_NodeId,
    _session_context: *mut c_void,
    _request_header: *const UA_RequestHeader,
    details: *const UA_ReadRawModifiedDetails,
    _timestamps_to_return: UA_TimestampsToReturn,
    release_continuation_points: bool,
    nodes_to_read_size: usize,
    nodes_to_read: *const UA_HistoryReadValueId,
    response: *mut UA_HistoryReadResponse,
    history_data: *const *mut UA_HistoryData,
) {
    if context.is_null()
        || details.is_null()
        || nodes_to_read.is_null()
        || response.is_null()
        || history_data.is_null()
    {
        return;
    }

    // SAFETY: 参数由 open62541 在调用期间保证有效；上下文由 `install()` 持有。
    let store = unsafe { &*context.cast::<HistoryStore>() };
    let details = unsafe { &*details };
    // OPC UA 用 0 表示未指定时间边界。
    let start_ns = if details.startTime == 0 {
        i128::MIN
    } else {
        ua::DateTime::raw_ref(&details.startTime).as_unix_timestamp_nanos()
    };
    let end_ns = if details.endTime == 0 {
        i128::MAX
    } else {
        ua::DateTime::raw_ref(&details.endTime).as_unix_timestamp_nanos()
    };
    let max = usize::try_from(details.numValuesPerNode).unwrap_or(0);

    for index in 0..nodes_to_read_size {
        // SAFETY: 两个数组都由 open62541 按 `nodes_to_read_size` 分配。
        let node = unsafe { &*nodes_to_read.add(index) };
        let result = unsafe { &mut *(*response).results.add(index) };
        let data = unsafe { *history_data.add(index) };
        if data.is_null() {
            result.statusCode = open62541_sys::UA_STATUSCODE_BADOUTOFMEMORY;
            continue;
        }

        if release_continuation_points {
            result.statusCode = open62541_sys::UA_STATUSCODE_GOOD;
            continue;
        }

        let Some(point_id) = node_id_string(&node.nodeId) else {
            result.statusCode = open62541_sys::UA_STATUSCODE_BADNODEIDUNKNOWN;
            continue;
        };
        let offset = continuation_offset(&node.continuationPoint);
        let page = store.read_page(&point_id, start_ns, end_ns, max, offset);
        if page.samples.is_empty() {
            result.statusCode = open62541_sys::UA_STATUSCODE_GOOD;
            continue;
        }

        let values = match build_values(&page.samples) {
            Some(values) => values,
            None => {
                result.statusCode = open62541_sys::UA_STATUSCODE_BADOUTOFMEMORY;
                continue;
            }
        };

        // SAFETY: `data` 是 open62541 预分配的 UA_HistoryData，数组由 UA_Array_new 分配，
        // 响应清理时会通过 UA_Array_delete 释放。
        unsafe {
            (*data).dataValuesSize = page.samples.len();
            (*data).dataValues = values;
        }
        if let Some(next_offset) = page.next_offset {
            set_continuation(result, next_offset);
        }
        result.statusCode = open62541_sys::UA_STATUSCODE_GOOD;
    }
}

/// 从历史读取的 continuation point 中取回页偏移；无法解析时按第一页处理。
fn continuation_offset(raw: &open62541_sys::UA_ByteString) -> usize {
    let bytes = ua::ByteString::raw_ref(raw).as_bytes().unwrap_or(&[]);
    match <[u8; 8]>::try_from(bytes) {
        Ok(bytes) => usize::try_from(u64::from_be_bytes(bytes)).unwrap_or(0),
        Err(_) => 0,
    }
}

/// 把下一页的偏移编码到 continuation point，由响应清理逻辑释放内存。
fn set_continuation(result: &mut UA_HistoryReadResult, offset: usize) {
    let offset = u64::try_from(offset).unwrap_or(u64::MAX);
    result.continuationPoint = ua::ByteString::new(&offset.to_be_bytes()).into_raw();
}

fn node_id_string(node_id: &open62541_sys::UA_NodeId) -> Option<String> {
    // SAFETY: 回调收到的 NodeId 在调用期间有效。
    let node_id = ua::NodeId::raw_ref(node_id);
    let (_, identifier) = node_id.as_string()?;
    identifier.as_str().map(ToOwned::to_owned)
}

/// 构造 `UA_DataValue[]`，由响应清理逻辑通过 `UA_Array_delete` 释放。
fn build_values(samples: &[HistorySample]) -> Option<*mut UA_DataValue> {
    // 先完成所有转换，避免分配 C 数组后因单条失败留下半初始化槽位。
    let mut built = Vec::with_capacity(samples.len());
    for sample in samples {
        let variant = crate::data_source::point_value_variant(&sample.value)?;
        let status = crate::data_source::PointDataSource::quality_status(sample.quality);
        let mut value = ua::DataValue::new(variant).with_status(&status);
        if let Ok(timestamp) = ua::DateTime::try_from_unix_timestamp_nanos(sample.timestamp_ns) {
            value = value.with_source_timestamp(&timestamp);
        }
        built.push(value);
    }

    let values = unsafe { UA_Array_new(built.len(), &UA_TYPES[UA_TYPES_DATAVALUE as usize]) }
        .cast::<UA_DataValue>();
    if values.is_null() {
        return None;
    }

    for (index, value) in built.into_iter().enumerate() {
        // SAFETY: 数组有 `samples.len()` 个槽位，逐个写入拥有所有权的 DataValue。
        unsafe {
            ptr::write(values.add(index), value.into_raw());
        }
    }

    Some(values)
}

#[cfg(test)]
mod tests {
    use super::*;
    use comm_core::PointState;
    use std::time::Duration;

    fn state(value: f64, timestamp: SystemTime) -> PointState {
        PointState {
            id: "Temperature".into(),
            value: PointValue::Double(value),
            quality: PointQuality::Good,
            timestamp,
            revision: 0,
        }
    }

    #[test]
    fn ring_buffer_keeps_latest_samples() {
        let store = HistoryStore::new(3);
        let now = SystemTime::now();
        for value in 0..5 {
            store.record(
                "Temperature",
                &state(value as f64, now + Duration::from_millis(value)),
            );
        }

        assert_eq!(store.len("Temperature"), 3);
        let samples = store.read("Temperature", 0, i128::MAX, 0);
        assert_eq!(samples.len(), 3);
        assert_eq!(samples[0].value, PointValue::Double(2.0));
        assert_eq!(samples[2].value, PointValue::Double(4.0));
    }

    #[test]
    fn read_filters_by_time_range_and_limit() {
        let store = HistoryStore::new(10);
        let now = SystemTime::now();
        for value in 0..5 {
            store.record(
                "Temperature",
                &state(value as f64, now + Duration::from_millis(value)),
            );
        }

        let start = unix_nanos(now);
        let end = unix_nanos(now + Duration::from_millis(2));
        let samples = store.read("Temperature", start, end, 2);
        assert_eq!(samples.len(), 2);
        assert_eq!(samples[0].value, PointValue::Double(0.0));
        assert_eq!(samples[1].value, PointValue::Double(1.0));
    }

    #[test]
    fn missing_point_returns_empty() {
        let store = HistoryStore::new(10);
        assert!(store.read("Nope", 0, i128::MAX, 0).is_empty());
    }

    #[test]
    fn read_page_returns_next_offset() {
        let store = HistoryStore::new(10);
        let now = SystemTime::now();
        for value in 0..5 {
            store.record(
                "Temperature",
                &state(value as f64, now + Duration::from_millis(value)),
            );
        }

        let first = store.read_page("Temperature", 0, i128::MAX, 2, 0);
        assert_eq!(first.samples.len(), 2);
        assert_eq!(first.next_offset, Some(2));

        let second = store.read_page("Temperature", 0, i128::MAX, 2, first.next_offset.unwrap());
        assert_eq!(second.samples.len(), 2);
        assert_eq!(second.next_offset, Some(4));

        let last = store.read_page("Temperature", 0, i128::MAX, 2, second.next_offset.unwrap());
        assert_eq!(last.samples.len(), 1);
        assert_eq!(last.next_offset, None);
    }

    #[test]
    fn retention_excludes_expired_samples() {
        let store = HistoryStore::with_retention(10, Some(Duration::from_secs(1)));
        let now = SystemTime::now();
        store.record("Temperature", &state(0.0, now - Duration::from_secs(2)));
        store.record("Temperature", &state(1.0, now));

        let samples = store.read("Temperature", 0, i128::MAX, 0);
        assert_eq!(samples.len(), 1);
        assert_eq!(samples[0].value, PointValue::Double(1.0));
    }

    #[test]
    fn disabled_store_records_nothing() {
        let config = comm_config::HistoryConfig {
            enabled: false,
            ..comm_config::HistoryConfig::default()
        };
        let store = HistoryStore::from_config(&config);
        store.record("Temperature", &state(1.0, SystemTime::now()));

        assert!(!store.enabled());
        assert_eq!(store.len("Temperature"), 0);
    }
}
