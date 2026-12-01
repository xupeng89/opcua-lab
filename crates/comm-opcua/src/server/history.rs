//! 服务端历史数据：内存环形缓冲 + 原生 `UA_HistoryDatabase` 回调。
//!
//! 这是 P3 的 spike 实现：先把 HistoryRead 的最小链路打通，存储只保留每点位最近
//! `capacity` 条样本，进程退出即丢失。回调运行在 open62541 服务线程，只做内存读写，
//! 不跨线程 await，也不访问网络。

use comm_core::{PointQuality, PointState, PointValue};
use open62541::{DataType as _, Server, ua};
use open62541_sys::{
    UA_Array_new, UA_DataValue, UA_HistoryData, UA_HistoryDatabase, UA_HistoryReadResponse,
    UA_HistoryReadValueId, UA_ReadRawModifiedDetails, UA_RequestHeader, UA_Server,
    UA_TYPES, UA_TYPES_DATAVALUE, UA_TimestampsToReturn,
};
use std::{
    collections::{HashMap, VecDeque},
    ffi::c_void,
    ptr,
    sync::{Arc, Mutex},
    time::{SystemTime, UNIX_EPOCH},
};

/// 每个点位保留的样本数；与 TUI 事件队列一样，用固定上限防止长期运行吃满内存。
pub(crate) const DEFAULT_HISTORY_CAPACITY: usize = 1024;
/// 单次 HistoryRead 最多返回的样本数；客户端传 0 时也按这个上限截断。
pub(crate) const MAX_VALUES_PER_READ: usize = 1000;

#[derive(Debug, Clone)]
pub(crate) struct HistorySample {
    pub(crate) timestamp_ns: i128,
    pub(crate) value: PointValue,
    pub(crate) quality: PointQuality,
}

/// 所有 Server 实例共享的历史缓冲。键是点位配置里的 `point.id`，与 NodeId 字符串一致。
#[derive(Debug)]
pub(crate) struct HistoryStore {
    capacity: usize,
    points: Mutex<HashMap<String, VecDeque<HistorySample>>>,
}

impl HistoryStore {
    pub(crate) fn new(capacity: usize) -> Self {
        Self {
            capacity: capacity.max(1),
            points: Mutex::new(HashMap::new()),
        }
    }

    pub(crate) fn record(&self, point_id: &str, state: &PointState) {
        let timestamp_ns = unix_nanos(state.timestamp);
        let mut points = self.points.lock().unwrap_or_else(|err| err.into_inner());
        let samples = points.entry(point_id.to_owned()).or_default();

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
    pub(crate) fn read(
        &self,
        point_id: &str,
        start_ns: i128,
        end_ns: i128,
        max: usize,
    ) -> Vec<HistorySample> {
        let limit = if max == 0 {
            MAX_VALUES_PER_READ
        } else {
            max.min(MAX_VALUES_PER_READ)
        };
        let points = self.points.lock().unwrap_or_else(|err| err.into_inner());
        let Some(samples) = points.get(point_id) else {
            return Vec::new();
        };

        samples
            .iter()
            .filter(|sample| sample.timestamp_ns >= start_ns && sample.timestamp_ns <= end_ns)
            .take(limit)
            .cloned()
            .collect()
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
    _release_continuation_points: bool,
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

        let Some(point_id) = node_id_string(&node.nodeId) else {
            result.statusCode = open62541_sys::UA_STATUSCODE_BADNODEIDUNKNOWN;
            continue;
        };
        let samples = store.read(&point_id, start_ns, end_ns, max);
        if samples.is_empty() {
            result.statusCode = open62541_sys::UA_STATUSCODE_GOOD;
            continue;
        }

        let values = match build_values(&samples) {
            Some(values) => values,
            None => {
                result.statusCode = open62541_sys::UA_STATUSCODE_BADOUTOFMEMORY;
                continue;
            }
        };

        // SAFETY: `data` 是 open62541 预分配的 UA_HistoryData，数组由 UA_Array_new 分配，
        // 响应清理时会通过 UA_Array_delete 释放。
        unsafe {
            (*data).dataValuesSize = samples.len();
            (*data).dataValues = values;
        }
        result.statusCode = open62541_sys::UA_STATUSCODE_GOOD;
    }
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
}
