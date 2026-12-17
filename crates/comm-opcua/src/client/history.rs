//! 客户端 HistoryRead：直接调用 open62541 的 raw 接口。
//!
//! 高层 `open62541-rs` 没有 History API，这里做最小封装：
//! - `read_raw_history()` 使用 `UA_Client_HistoryRead_raw` 自动跟随 continuation point；
//! - `read_processed_average_history()` / `read_processed_history()` 手工构造
//!   `UA_HistoryReadRequest`，请求 Average/Minimum/Maximum/TimeAverage/Count 聚合，
//!   并自动跟随 continuation point；`read_processed_history_with_options()` 可指定
//!   `AggregateConfiguration` 质量阈值；
//! - `read_at_time_history()` / `read_at_time_history_with_bounds()` 请求指定时间点的历史值，
//!   支持 `useSimpleBounds`，并自动跟随 continuation point；
//! - `read_modified_history()` 请求修改历史；
//! - `read_event_history()` 请求事件历史（标准 BaseEventType 字段）；
//!   `read_event_history_with_filter()` 支持 `whereClause` 过滤；
//!   `read_event_history_with_fields()` 支持同时返回自定义 EventType 字段；
//! - `delete_event_history()` 按 EventId 删除事件历史；
//! - `update_history_data()` / `delete_raw_modified_history()` 提交 HistoryUpdate。
//!
//! 两者都在调用返回前把 `UA_DataValue` 深拷贝到 Rust Vec。

use anyhow::{Result, bail};
use open62541::{Client, DataType as _, ua};
use open62541_sys::{
    UA_Array_new, UA_Boolean, UA_ByteString, UA_Client, UA_Client_HistoryRead_raw,
    UA_Client_Service_historyRead, UA_Client_Service_historyUpdate, UA_DataValue,
    UA_DeleteEventDetails, UA_DeleteEventDetails_clear, UA_DeleteRawModifiedDetails,
    UA_DeleteRawModifiedDetails_clear, UA_ExtensionObject, UA_ExtensionObjectEncoding,
    UA_HistoryData, UA_HistoryEvent, UA_HistoryModifiedData, UA_HistoryReadRequest,
    UA_HistoryReadResponse_clear, UA_HistoryReadValueId, UA_HistoryReadValueId_clear,
    UA_HistoryUpdateRequest, UA_HistoryUpdateResponse_clear, UA_HistoryUpdateType,
    UA_NS0ID_AGGREGATEFUNCTION_AVERAGE, UA_PerformUpdateType, UA_ReadAtTimeDetails,
    UA_ReadEventDetails, UA_ReadEventDetails_clear, UA_ReadProcessedDetails,
    UA_ReadRawModifiedDetails, UA_String, UA_TYPES, UA_TYPES_BYTESTRING, UA_TYPES_DATAVALUE,
    UA_TYPES_DELETEEVENTDETAILS, UA_TYPES_DELETERAWMODIFIEDDETAILS, UA_TYPES_HISTORYDATA,
    UA_TYPES_HISTORYEVENT, UA_TYPES_HISTORYMODIFIEDDATA, UA_TYPES_READATTIMEDETAILS,
    UA_TYPES_READEVENTDETAILS, UA_TYPES_READPROCESSEDDETAILS, UA_TYPES_READRAWMODIFIEDDETAILS,
    UA_TYPES_UPDATEDATADETAILS, UA_TimestampsToReturn, UA_UpdateDataDetails,
    UA_UpdateDataDetails_clear,
};
use std::{ffi::c_void, ptr};

use super::events::{
    EventNotification, event_filter, event_filter_with_fields, event_filter_with_min_severity,
    parse_event_with_fields,
};

/// 聚合读取的质量配置；默认值等价于服务端能力默认值。
#[derive(Debug, Clone, Copy)]
pub struct AggregateOptions {
    pub treat_uncertain_as_bad: bool,
    pub percent_data_bad: u8,
    pub percent_data_good: u8,
    pub use_sloped_extrapolation: bool,
}

impl Default for AggregateOptions {
    fn default() -> Self {
        Self {
            treat_uncertain_as_bad: false,
            percent_data_bad: 100,
            percent_data_good: 100,
            use_sloped_extrapolation: false,
        }
    }
}

/// 读取指定节点的原始历史值，返回最旧样本优先。
///
/// `max_values == 0` 表示交给服务端默认上限；服务端仍会按自己的上限截断。
pub fn read_raw_history(
    client: &mut Client,
    node_id: &ua::NodeId,
    start: &ua::DateTime,
    end: &ua::DateTime,
    max_values: u32,
) -> Result<Vec<ua::DataValue>> {
    let mut collector = Collector::default();
    let context = ptr::from_mut(&mut collector).cast::<c_void>();

    // SAFETY: `client` 在调用期间存活；回调上下文指向栈上的 `collector`，调用返回后不再使用。
    let status = unsafe {
        UA_Client_HistoryRead_raw(
            client.as_mut_ptr(),
            node_id.as_ptr(),
            Some(
                collect
                    as unsafe extern "C" fn(
                        *mut UA_Client,
                        *const open62541_sys::UA_NodeId,
                        UA_Boolean,
                        *const UA_ExtensionObject,
                        *mut c_void,
                    ) -> UA_Boolean,
            ),
            start.clone().into_raw(),
            end.clone().into_raw(),
            UA_String::default(),
            UA_Boolean::from(false),
            max_values,
            UA_TimestampsToReturn::UA_TIMESTAMPSTORETURN_SOURCE,
            context,
        )
    };

    let status = ua::StatusCode::from_raw(status);
    if !status.is_good() {
        bail!("HistoryRead 失败: {status:?}");
    }

    Ok(collector.values)
}

/// 修改历史中的更新类型。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ModifiedHistoryUpdateType {
    Insert,
    Replace,
    Update,
    Delete,
}

/// 一条修改历史值及其修改信息。
#[derive(Debug, Clone)]
pub struct ModifiedHistoryEntry {
    pub value: ua::DataValue,
    pub modification_time_ns: i128,
    pub update_type: ModifiedHistoryUpdateType,
    pub user_name: String,
}

/// 读取指定节点的修改历史，返回数据值。
///
/// 需要修改类型、修改时间和用户信息时使用 [`read_modified_history_entries`]。
pub fn read_modified_history(
    client: &mut Client,
    node_id: &ua::NodeId,
    start: &ua::DateTime,
    end: &ua::DateTime,
    max_values: u32,
) -> Result<Vec<ua::DataValue>> {
    Ok(
        read_modified_history_entries(client, node_id, start, end, max_values)?
            .into_iter()
            .map(|entry| entry.value)
            .collect(),
    )
}

/// 读取指定节点的修改历史，并保留每条值的修改类型、修改时间和用户。
pub fn read_modified_history_entries(
    client: &mut Client,
    node_id: &ua::NodeId,
    start: &ua::DateTime,
    end: &ua::DateTime,
    max_values: u32,
) -> Result<Vec<ModifiedHistoryEntry>> {
    let mut entries = Vec::new();
    let mut continuation = None;
    for _ in 0..1024 {
        let (page, status, next) = request_modified_page(
            client,
            node_id,
            start,
            end,
            max_values,
            continuation.as_deref(),
        )?;
        if !status.is_good() {
            bail!("HistoryRead Modified 失败: {status:?}");
        }
        entries.extend(page);
        let Some(next) = next else {
            return Ok(entries);
        };
        continuation = Some(next);
    }
    bail!("HistoryRead Modified 分页次数超过上限")
}

/// 请求一页修改历史；返回本页值、节点状态和下一页 continuation point。
fn request_modified_page(
    client: &mut Client,
    node_id: &ua::NodeId,
    start: &ua::DateTime,
    end: &ua::DateTime,
    max_values: u32,
    continuation: Option<&[u8]>,
) -> Result<(Vec<ModifiedHistoryEntry>, ua::StatusCode, Option<Vec<u8>>)> {
    let mut details = UA_ReadRawModifiedDetails {
        isReadModified: UA_Boolean::from(true),
        startTime: start.clone().into_raw(),
        endTime: end.clone().into_raw(),
        numValuesPerNode: max_values,
        returnBounds: UA_Boolean::from(false),
    };
    let mut node = UA_HistoryReadValueId {
        nodeId: node_id.clone().into_raw(),
        ..UA_HistoryReadValueId::default()
    };
    if let Some(bytes) = continuation {
        node.continuationPoint = ua::ByteString::new(bytes).into_raw();
    }
    let mut extension = UA_ExtensionObject {
        encoding: UA_ExtensionObjectEncoding::UA_EXTENSIONOBJECT_DECODED,
        ..UA_ExtensionObject::default()
    };
    // SAFETY: type/data 指向调用期间存活的栈对象，C 侧只编码请求，不接管所有权。
    unsafe {
        let decoded = extension.content.decoded.as_mut();
        decoded.type_ = &UA_TYPES[UA_TYPES_READRAWMODIFIEDDETAILS as usize];
        decoded.data = ptr::from_mut(&mut details).cast::<c_void>();
    }

    let request = UA_HistoryReadRequest {
        historyReadDetails: extension,
        timestampsToReturn: UA_TimestampsToReturn::UA_TIMESTAMPSTORETURN_SOURCE,
        nodesToReadSize: 1,
        nodesToRead: ptr::from_mut(&mut node),
        ..UA_HistoryReadRequest::default()
    };
    // SAFETY: request 指向的 details/node 在调用期间存活；response 由本函数清理。
    let mut response = unsafe { UA_Client_Service_historyRead(client.as_mut_ptr(), request) };
    let service_status = ua::StatusCode::from_raw(response.responseHeader.serviceResult);
    let mut collector = ModifiedCollector::default();
    let mut result_status = service_status.clone();
    let mut next = None;

    if service_status.is_good() {
        if response.resultsSize == 0 || response.results.is_null() {
            result_status = ua::StatusCode::from_raw(open62541_sys::UA_STATUSCODE_BADNODATA);
        } else {
            // SAFETY: 响应有 `resultsSize` 个结果，当前只读第一个。
            let result = unsafe { &*response.results };
            result_status = ua::StatusCode::from_raw(result.statusCode);
            if result_status.is_good() {
                // SAFETY: `historyData` 是响应持有的 ExtensionObject，清理前有效。
                unsafe { append_modified_history_data(&result.historyData, &mut collector) };
                if let Some(bytes) = ua::ByteString::raw_ref(&result.continuationPoint).as_bytes()
                    && !bytes.is_empty()
                {
                    next = Some(bytes.to_vec());
                }
            }
        }
    }

    // SAFETY: response/node 都由本函数拥有，只清理一次。
    unsafe {
        UA_HistoryReadResponse_clear(&mut response);
        UA_HistoryReadValueId_clear(&mut node);
    }

    if !service_status.is_good() {
        bail!("HistoryRead Modified 服务失败: {service_status:?}");
    }
    Ok((collector.entries, result_status, next))
}

/// 把响应里的 `UA_HistoryModifiedData` 深拷贝到 collector；非预期类型直接忽略。
unsafe fn append_modified_history_data(
    data: *const UA_ExtensionObject,
    collector: &mut ModifiedCollector,
) {
    if data.is_null() {
        return;
    }
    // SAFETY: 回调参数/响应字段在调用期间有效。
    let extension = unsafe { &*data };
    if extension.encoding.0 != UA_ExtensionObjectEncoding::UA_EXTENSIONOBJECT_DECODED.0 {
        return;
    }

    // SAFETY: decoded 联合字段在 encoding 为 DECODED 时有效。
    let decoded = unsafe { extension.content.decoded.as_ref() };
    let modified_type = unsafe { &UA_TYPES[UA_TYPES_HISTORYMODIFIEDDATA as usize] };
    if decoded.data.is_null() || decoded.type_ != modified_type {
        return;
    }

    // SAFETY: 类型已确认是 UA_HistoryModifiedData。
    let history = unsafe { &*decoded.data.cast::<UA_HistoryModifiedData>() };
    if history.dataValuesSize == 0 || history.dataValues.is_null() {
        return;
    }
    let has_infos = history.modificationInfosSize == history.dataValuesSize
        && !history.modificationInfos.is_null();

    for index in 0..history.dataValuesSize {
        // SAFETY: `dataValues` 指向 `dataValuesSize` 个有效元素。
        let value = unsafe { &*history.dataValues.add(index) };
        let value = ua::DataValue::raw_ref(value).clone();
        let (modification_time_ns, update_type, user_name) = if has_infos {
            // SAFETY: `modificationInfos` 与 `dataValues` 等长且有效。
            let info = unsafe { &*history.modificationInfos.add(index) };
            (
                ua::DateTime::raw_ref(&info.modificationTime).as_unix_timestamp_nanos(),
                update_type_from_raw(info.updateType.clone()),
                ua::String::raw_ref(&info.userName)
                    .as_str()
                    .unwrap_or("")
                    .to_owned(),
            )
        } else {
            (
                value
                    .source_timestamp()
                    .map_or(0, ua::DateTime::as_unix_timestamp_nanos),
                ModifiedHistoryUpdateType::Insert,
                String::new(),
            )
        };
        collector.entries.push(ModifiedHistoryEntry {
            value,
            modification_time_ns,
            update_type,
            user_name,
        });
    }
}

fn update_type_from_raw(update_type: UA_HistoryUpdateType) -> ModifiedHistoryUpdateType {
    match update_type {
        UA_HistoryUpdateType::UA_HISTORYUPDATETYPE_REPLACE => ModifiedHistoryUpdateType::Replace,
        UA_HistoryUpdateType::UA_HISTORYUPDATETYPE_UPDATE => ModifiedHistoryUpdateType::Update,
        UA_HistoryUpdateType::UA_HISTORYUPDATETYPE_DELETE => ModifiedHistoryUpdateType::Delete,
        _ => ModifiedHistoryUpdateType::Insert,
    }
}

#[derive(Default)]
struct ModifiedCollector {
    entries: Vec<ModifiedHistoryEntry>,
}

/// 历史更新模式，对应 OPC UA `PerformUpdateType`。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HistoryUpdateMode {
    Insert,
    Replace,
    Update,
    Remove,
}

impl HistoryUpdateMode {
    fn raw(self) -> UA_PerformUpdateType {
        match self {
            Self::Insert => UA_PerformUpdateType::UA_PERFORMUPDATETYPE_INSERT,
            Self::Replace => UA_PerformUpdateType::UA_PERFORMUPDATETYPE_REPLACE,
            Self::Update => UA_PerformUpdateType::UA_PERFORMUPDATETYPE_UPDATE,
            Self::Remove => UA_PerformUpdateType::UA_PERFORMUPDATETYPE_REMOVE,
        }
    }
}

/// 写入历史值；返回每个数据值的操作状态。
///
/// 当前服务端只维护内存中的修改历史，SQLite 持久化不记录更新类型。
pub fn update_history_data(
    client: &mut Client,
    node_id: &ua::NodeId,
    values: &[ua::DataValue],
    mode: HistoryUpdateMode,
) -> Result<Vec<ua::StatusCode>> {
    if values.is_empty() {
        bail!("update_history_data 至少需要一个数据值");
    }
    let raw_values = unsafe { UA_Array_new(values.len(), &UA_TYPES[UA_TYPES_DATAVALUE as usize]) }
        .cast::<UA_DataValue>();
    if raw_values.is_null() {
        bail!("分配 HistoryUpdate 数据值失败");
    }
    for (index, value) in values.iter().enumerate() {
        // SAFETY: `raw_values` 有 `values.len()` 个槽位，逐个移交所有权。
        unsafe {
            ptr::write(raw_values.add(index), value.clone().into_raw());
        }
    }

    let mut details = UA_UpdateDataDetails {
        nodeId: node_id.clone().into_raw(),
        performInsertReplace: mode.raw(),
        updateValuesSize: values.len(),
        updateValues: raw_values,
    };
    let mut extension = UA_ExtensionObject {
        encoding: UA_ExtensionObjectEncoding::UA_EXTENSIONOBJECT_DECODED,
        ..UA_ExtensionObject::default()
    };
    // SAFETY: type/data 指向调用期间存活的栈对象，C 侧只编码请求，不接管所有权。
    unsafe {
        let decoded = extension.content.decoded.as_mut();
        decoded.type_ = &UA_TYPES[UA_TYPES_UPDATEDATADETAILS as usize];
        decoded.data = ptr::from_mut(&mut details).cast::<c_void>();
    }
    let request = UA_HistoryUpdateRequest {
        historyUpdateDetailsSize: 1,
        historyUpdateDetails: ptr::from_mut(&mut extension),
        ..UA_HistoryUpdateRequest::default()
    };

    // SAFETY: request 指向的 details/extension 在调用期间存活；response 由本函数清理。
    let mut response = unsafe { UA_Client_Service_historyUpdate(client.as_mut_ptr(), request) };
    let service_status = ua::StatusCode::from_raw(response.responseHeader.serviceResult);
    let mut result_status = service_status.clone();
    let mut statuses = Vec::new();
    if service_status.is_good() {
        if response.resultsSize == 0 || response.results.is_null() {
            result_status = ua::StatusCode::from_raw(open62541_sys::UA_STATUSCODE_BADNODATA);
        } else {
            // SAFETY: 响应有 `resultsSize` 个结果，当前只读第一个。
            let result = unsafe { &*response.results };
            result_status = ua::StatusCode::from_raw(result.statusCode);
            if result.operationResultsSize > 0 && !result.operationResults.is_null() {
                for index in 0..result.operationResultsSize {
                    // SAFETY: `operationResults` 指向 `operationResultsSize` 个状态码。
                    statuses.push(ua::StatusCode::from_raw(unsafe {
                        *result.operationResults.add(index)
                    }));
                }
            }
        }
    }

    // SAFETY: response/details 都由本函数拥有，只清理一次；extension 指向栈上 details。
    unsafe {
        UA_HistoryUpdateResponse_clear(&mut response);
        UA_UpdateDataDetails_clear(&mut details);
    }

    if !service_status.is_good() {
        bail!("HistoryUpdate UpdateData 服务失败: {service_status:?}");
    }
    if !result_status.is_good() {
        bail!("HistoryUpdate UpdateData 失败: {result_status:?}");
    }
    Ok(statuses)
}

/// 删除指定时间范围的历史；返回服务端结果状态。
pub fn delete_raw_modified_history(
    client: &mut Client,
    node_id: &ua::NodeId,
    start: &ua::DateTime,
    end: &ua::DateTime,
    is_delete_modified: bool,
) -> Result<ua::StatusCode> {
    let mut details = UA_DeleteRawModifiedDetails {
        nodeId: node_id.clone().into_raw(),
        isDeleteModified: UA_Boolean::from(is_delete_modified),
        startTime: start.clone().into_raw(),
        endTime: end.clone().into_raw(),
    };
    let mut extension = UA_ExtensionObject {
        encoding: UA_ExtensionObjectEncoding::UA_EXTENSIONOBJECT_DECODED,
        ..UA_ExtensionObject::default()
    };
    // SAFETY: type/data 指向调用期间存活的栈对象，C 侧只编码请求，不接管所有权。
    unsafe {
        let decoded = extension.content.decoded.as_mut();
        decoded.type_ = &UA_TYPES[UA_TYPES_DELETERAWMODIFIEDDETAILS as usize];
        decoded.data = ptr::from_mut(&mut details).cast::<c_void>();
    }
    let request = UA_HistoryUpdateRequest {
        historyUpdateDetailsSize: 1,
        historyUpdateDetails: ptr::from_mut(&mut extension),
        ..UA_HistoryUpdateRequest::default()
    };

    // SAFETY: request 指向的 details/extension 在调用期间存活；response 由本函数清理。
    let mut response = unsafe { UA_Client_Service_historyUpdate(client.as_mut_ptr(), request) };
    let service_status = ua::StatusCode::from_raw(response.responseHeader.serviceResult);
    let mut result_status = service_status.clone();
    if service_status.is_good() {
        if response.resultsSize == 0 || response.results.is_null() {
            result_status = ua::StatusCode::from_raw(open62541_sys::UA_STATUSCODE_BADNODATA);
        } else {
            // SAFETY: 响应有 `resultsSize` 个结果，当前只读第一个。
            let result = unsafe { &*response.results };
            result_status = ua::StatusCode::from_raw(result.statusCode);
        }
    }

    // SAFETY: response/details 都由本函数拥有，只清理一次；extension 指向栈上 details。
    unsafe {
        UA_HistoryUpdateResponse_clear(&mut response);
        UA_DeleteRawModifiedDetails_clear(&mut details);
    }

    if !service_status.is_good() {
        bail!("HistoryUpdate DeleteRawModified 服务失败: {service_status:?}");
    }
    if !result_status.is_good() {
        bail!("HistoryUpdate DeleteRawModified 失败: {result_status:?}");
    }
    Ok(result_status)
}

/// 按 EventId 删除事件历史；返回每个 EventId 的操作状态。
///
/// EventId 使用 [`EventNotification::event_id_bytes`]；未知 ID 返回 `BadEventIdUnknown`。
pub fn delete_event_history(
    client: &mut Client,
    node_id: &ua::NodeId,
    event_ids: &[&[u8]],
) -> Result<Vec<ua::StatusCode>> {
    if event_ids.is_empty() {
        bail!("delete_event_history 至少需要一个 EventId");
    }
    // SAFETY: 数组由 UA_Array_new 分配，随后交给 details，由 clear 统一释放。
    let raw_ids = unsafe { UA_Array_new(event_ids.len(), &UA_TYPES[UA_TYPES_BYTESTRING as usize]) }
        .cast::<UA_ByteString>();
    if raw_ids.is_null() {
        bail!("分配 DeleteEvents EventId 数组失败");
    }
    for (index, id) in event_ids.iter().enumerate() {
        // SAFETY: `raw_ids` 有 `event_ids.len()` 个槽位，逐个移交所有权。
        unsafe { ptr::write(raw_ids.add(index), ua::ByteString::new(id).into_raw()) };
    }

    let mut details = UA_DeleteEventDetails {
        nodeId: node_id.clone().into_raw(),
        eventIdsSize: event_ids.len(),
        eventIds: raw_ids,
    };
    let mut extension = UA_ExtensionObject {
        encoding: UA_ExtensionObjectEncoding::UA_EXTENSIONOBJECT_DECODED,
        ..UA_ExtensionObject::default()
    };
    // SAFETY: type/data 指向调用期间存活的栈对象，C 侧只编码请求，不接管所有权。
    unsafe {
        let decoded = extension.content.decoded.as_mut();
        decoded.type_ = &UA_TYPES[UA_TYPES_DELETEEVENTDETAILS as usize];
        decoded.data = ptr::from_mut(&mut details).cast::<c_void>();
    }
    let request = UA_HistoryUpdateRequest {
        historyUpdateDetailsSize: 1,
        historyUpdateDetails: ptr::from_mut(&mut extension),
        ..UA_HistoryUpdateRequest::default()
    };

    // SAFETY: request 指向的 details/extension 在调用期间存活；response 由本函数清理。
    let mut response = unsafe { UA_Client_Service_historyUpdate(client.as_mut_ptr(), request) };
    let service_status = ua::StatusCode::from_raw(response.responseHeader.serviceResult);
    let mut result_status = service_status.clone();
    let mut statuses = Vec::new();
    if service_status.is_good() {
        if response.resultsSize == 0 || response.results.is_null() {
            result_status = ua::StatusCode::from_raw(open62541_sys::UA_STATUSCODE_BADNODATA);
        } else {
            // SAFETY: 响应有 `resultsSize` 个结果，当前只读第一个。
            let result = unsafe { &*response.results };
            result_status = ua::StatusCode::from_raw(result.statusCode);
            if result.operationResultsSize > 0 && !result.operationResults.is_null() {
                for index in 0..result.operationResultsSize {
                    // SAFETY: `operationResults` 指向 `operationResultsSize` 个状态码。
                    statuses.push(ua::StatusCode::from_raw(unsafe {
                        *result.operationResults.add(index)
                    }));
                }
            }
        }
    }

    // SAFETY: response/details 都由本函数拥有，只清理一次；extension 指向栈上 details。
    unsafe {
        UA_HistoryUpdateResponse_clear(&mut response);
        UA_DeleteEventDetails_clear(&mut details);
    }

    if !service_status.is_good() {
        bail!("HistoryUpdate DeleteEvents 服务失败: {service_status:?}");
    }
    if !result_status.is_good() {
        bail!("HistoryUpdate DeleteEvents 失败: {result_status:?}");
    }
    Ok(statuses)
}

/// 读取事件源的标准 BaseEventType 历史事件。
///
/// 只选择 `EventId` / `EventType` / `SourceName` / `Time` / `ReceiveTime` /
/// `Severity` / `Message` 七个标准字段；服务端返回的事件按记录顺序排列。
pub fn read_event_history(
    client: &mut Client,
    node_id: &ua::NodeId,
    start: &ua::DateTime,
    end: &ua::DateTime,
    max_values: u32,
) -> Result<Vec<EventNotification>> {
    let filter = event_filter();
    read_event_history_with_filter(client, node_id, start, end, max_values, &filter)
}

/// 构造事件历史过滤器：保留 `Severity >= min_severity` 的事件。
pub fn event_history_filter(min_severity: u16) -> ua::EventFilter {
    event_filter_with_min_severity(min_severity)
}

/// 构造带自定义 EventType 字段的事件历史过滤器：
/// 选择标准七字段 + `extra_fields`，并保留 `Severity >= min_severity` 的事件。
pub fn event_history_filter_with_fields(
    min_severity: u16,
    extra_fields: &[String],
) -> ua::EventFilter {
    event_filter_with_fields(min_severity, extra_fields)
}

/// 使用调用方提供的 EventFilter 读取事件历史，支持 continuation point。
pub fn read_event_history_with_filter(
    client: &mut Client,
    node_id: &ua::NodeId,
    start: &ua::DateTime,
    end: &ua::DateTime,
    max_values: u32,
    filter: &ua::EventFilter,
) -> Result<Vec<EventNotification>> {
    read_event_history_pages(client, node_id, start, end, max_values, &[], filter)
}

/// 读取标准七字段 + 自定义 EventType 字段的历史事件。
///
/// `extra_fields` 应与服务端事件记录的字段名一致；返回的每个事件在
/// `EventNotification::extra_fields` 中按同一顺序给出展示文本。
pub fn read_event_history_with_fields(
    client: &mut Client,
    node_id: &ua::NodeId,
    start: &ua::DateTime,
    end: &ua::DateTime,
    max_values: u32,
    extra_fields: &[String],
) -> Result<Vec<EventNotification>> {
    let filter = event_history_filter_with_fields(0, extra_fields);
    read_event_history_with_filter_and_fields(
        client,
        node_id,
        start,
        end,
        max_values,
        &filter,
        extra_fields,
    )
}

/// 使用自定义 EventFilter（可含 WhereClause）并同时解析 `extra_fields` 的历史事件。
pub fn read_event_history_with_filter_and_fields(
    client: &mut Client,
    node_id: &ua::NodeId,
    start: &ua::DateTime,
    end: &ua::DateTime,
    max_values: u32,
    filter: &ua::EventFilter,
    extra_fields: &[String],
) -> Result<Vec<EventNotification>> {
    read_event_history_pages(
        client,
        node_id,
        start,
        end,
        max_values,
        extra_fields,
        filter,
    )
}

fn read_event_history_pages(
    client: &mut Client,
    node_id: &ua::NodeId,
    start: &ua::DateTime,
    end: &ua::DateTime,
    max_values: u32,
    extra_fields: &[String],
    filter: &ua::EventFilter,
) -> Result<Vec<EventNotification>> {
    let mut events = Vec::new();
    let mut continuation = None;
    for _ in 0..1024 {
        let (page, status, next) = request_event_page(
            client,
            node_id,
            start,
            end,
            max_values,
            continuation.as_deref(),
            filter,
            extra_fields,
        )?;
        if !status.is_good() {
            bail!("HistoryRead Event 失败: {status:?}");
        }
        events.extend(page);
        let Some(next) = next else {
            return Ok(events);
        };
        continuation = Some(next);
    }
    bail!("HistoryRead Event 分页次数超过上限")
}

#[allow(clippy::too_many_arguments)]
fn request_event_page(
    client: &mut Client,
    node_id: &ua::NodeId,
    start: &ua::DateTime,
    end: &ua::DateTime,
    max_values: u32,
    continuation: Option<&[u8]>,
    filter: &ua::EventFilter,
    extra_fields: &[String],
) -> Result<(Vec<EventNotification>, ua::StatusCode, Option<Vec<u8>>)> {
    let filter = filter.clone().into_raw();
    let mut details = UA_ReadEventDetails {
        numValuesPerNode: max_values,
        startTime: start.clone().into_raw(),
        endTime: end.clone().into_raw(),
        filter,
    };
    let mut node = UA_HistoryReadValueId {
        nodeId: node_id.clone().into_raw(),
        ..UA_HistoryReadValueId::default()
    };
    if let Some(bytes) = continuation {
        node.continuationPoint = ua::ByteString::new(bytes).into_raw();
    }
    let mut extension = UA_ExtensionObject {
        encoding: UA_ExtensionObjectEncoding::UA_EXTENSIONOBJECT_DECODED,
        ..UA_ExtensionObject::default()
    };
    // SAFETY: type/data 指向调用期间存活的栈对象，C 侧只编码请求，不接管所有权。
    unsafe {
        let decoded = extension.content.decoded.as_mut();
        decoded.type_ = &UA_TYPES[UA_TYPES_READEVENTDETAILS as usize];
        decoded.data = ptr::from_mut(&mut details).cast::<c_void>();
    }

    let request = UA_HistoryReadRequest {
        historyReadDetails: extension,
        timestampsToReturn: UA_TimestampsToReturn::UA_TIMESTAMPSTORETURN_SOURCE,
        nodesToReadSize: 1,
        nodesToRead: ptr::from_mut(&mut node),
        ..UA_HistoryReadRequest::default()
    };
    // SAFETY: request 指向的 details/node 在调用期间存活；response 由本函数清理。
    let mut response = unsafe { UA_Client_Service_historyRead(client.as_mut_ptr(), request) };
    let service_status = ua::StatusCode::from_raw(response.responseHeader.serviceResult);
    let mut events = Vec::new();
    let mut result_status = service_status.clone();
    let mut next = None;

    if service_status.is_good() {
        if response.resultsSize == 0 || response.results.is_null() {
            result_status = ua::StatusCode::from_raw(open62541_sys::UA_STATUSCODE_BADNODATA);
        } else {
            // SAFETY: 响应有 `resultsSize` 个结果，当前只读第一个。
            let result = unsafe { &*response.results };
            result_status = ua::StatusCode::from_raw(result.statusCode);
            if result_status.is_good() {
                // SAFETY: `historyData` 是响应持有的 ExtensionObject，清理前有效。
                unsafe {
                    append_event_history_data(&result.historyData, extra_fields, &mut events)
                };
                if let Some(bytes) = ua::ByteString::raw_ref(&result.continuationPoint).as_bytes()
                    && !bytes.is_empty()
                {
                    next = Some(bytes.to_vec());
                }
            }
        }
    }

    // SAFETY: response/node/details 都由本函数拥有，只清理一次。
    unsafe {
        UA_HistoryReadResponse_clear(&mut response);
        UA_HistoryReadValueId_clear(&mut node);
        UA_ReadEventDetails_clear(&mut details);
    }

    if !service_status.is_good() {
        bail!("HistoryRead Event 服务失败: {service_status:?}");
    }
    Ok((events, result_status, next))
}

/// 把响应里的 `UA_HistoryEvent` 深拷贝并解析为标准字段与自定义字段。
unsafe fn append_event_history_data(
    data: *const UA_ExtensionObject,
    extra_fields: &[String],
    events: &mut Vec<EventNotification>,
) {
    if data.is_null() {
        return;
    }
    // SAFETY: 响应字段在调用期间有效。
    let extension = unsafe { &*data };
    if extension.encoding.0 != UA_ExtensionObjectEncoding::UA_EXTENSIONOBJECT_DECODED.0 {
        return;
    }

    // SAFETY: decoded 联合字段在 encoding 为 DECODED 时有效。
    let decoded = unsafe { extension.content.decoded.as_ref() };
    // SAFETY: `UA_TYPES` 是 open62541 的只读类型表；比较只读取指针。
    let is_history_event = unsafe { decoded.type_ == &UA_TYPES[UA_TYPES_HISTORYEVENT as usize] };
    if decoded.data.is_null() || !is_history_event {
        return;
    }

    // SAFETY: 类型已确认是 UA_HistoryEvent。
    let history = unsafe { &*decoded.data.cast::<UA_HistoryEvent>() };
    if history.eventsSize == 0 || history.events.is_null() {
        return;
    }
    for index in 0..history.eventsSize {
        // SAFETY: `events` 指向 `eventsSize` 个有效元素。
        let event = unsafe { &*history.events.add(index) };
        let fields: Vec<_> = if event.eventFieldsSize == 0 || event.eventFields.is_null() {
            Vec::new()
        } else {
            // SAFETY: `eventFields` 指向 `eventFieldsSize` 个有效 Variant。
            unsafe {
                std::slice::from_raw_parts(event.eventFields, event.eventFieldsSize)
                    .iter()
                    .map(|field| ua::Variant::raw_ref(field).clone())
                    .collect()
            }
        };
        events.push(parse_event_with_fields(&fields, extra_fields));
    }
}

/// 读取指定节点按固定区间计算的 Average 聚合值。
///
/// `processing_interval_ms` 是 OPC UA `processingInterval`，单位毫秒，必须大于 0。
/// 当前服务端支持 Average / Minimum / Maximum / TimeAverage / Count；其他
/// aggregateType 返回 `BadAggregateNotSupported`。
pub fn read_processed_average_history(
    client: &mut Client,
    node_id: &ua::NodeId,
    start: &ua::DateTime,
    end: &ua::DateTime,
    processing_interval_ms: f64,
) -> Result<Vec<ua::DataValue>> {
    read_processed_history(
        client,
        node_id,
        start,
        end,
        processing_interval_ms,
        UA_NS0ID_AGGREGATEFUNCTION_AVERAGE,
    )
}

/// 读取指定节点按固定区间计算的聚合值；`aggregate_id` 是 OPC UA AggregateFunction 节点 ID。
pub fn read_processed_history(
    client: &mut Client,
    node_id: &ua::NodeId,
    start: &ua::DateTime,
    end: &ua::DateTime,
    processing_interval_ms: f64,
    aggregate_id: u32,
) -> Result<Vec<ua::DataValue>> {
    read_processed_history_with_options(
        client,
        node_id,
        start,
        end,
        processing_interval_ms,
        aggregate_id,
        AggregateOptions::default(),
    )
}

/// 读取聚合历史，并显式指定 AggregateConfiguration 的质量阈值。
pub fn read_processed_history_with_options(
    client: &mut Client,
    node_id: &ua::NodeId,
    start: &ua::DateTime,
    end: &ua::DateTime,
    processing_interval_ms: f64,
    aggregate_id: u32,
    options: AggregateOptions,
) -> Result<Vec<ua::DataValue>> {
    if !processing_interval_ms.is_finite() || processing_interval_ms <= 0.0 {
        bail!("processing_interval_ms 必须是正的有限数");
    }

    let mut values = Vec::new();
    let mut continuation = None;
    // 服务端每次最多返回 1000 个桶；这里跟随 continuation point，避免静默截断。
    for _ in 0..1024 {
        let (page, status, next) = request_processed_page(
            client,
            node_id,
            start,
            end,
            processing_interval_ms,
            aggregate_id,
            options,
            continuation.as_deref(),
        )?;
        if !status.is_good() {
            bail!("HistoryRead Processed 失败: {status:?}");
        }
        values.extend(page);
        let Some(next) = next else {
            return Ok(values);
        };
        continuation = Some(next);
    }
    bail!("HistoryRead Processed 分页次数超过上限")
}

/// 请求一页聚合结果；返回本页值、节点状态和下一页 continuation point。
#[allow(clippy::too_many_arguments)]
fn request_processed_page(
    client: &mut Client,
    node_id: &ua::NodeId,
    start: &ua::DateTime,
    end: &ua::DateTime,
    processing_interval_ms: f64,
    aggregate_id: u32,
    options: AggregateOptions,
    continuation: Option<&[u8]>,
) -> Result<(Vec<ua::DataValue>, ua::StatusCode, Option<Vec<u8>>)> {
    let mut aggregate_type = ua::NodeId::numeric(0, aggregate_id).into_raw();
    let mut details = UA_ReadProcessedDetails {
        startTime: start.clone().into_raw(),
        endTime: end.clone().into_raw(),
        processingInterval: processing_interval_ms,
        aggregateTypeSize: 1,
        aggregateType: &mut aggregate_type,
        aggregateConfiguration: open62541_sys::UA_AggregateConfiguration {
            useServerCapabilitiesDefaults: false,
            treatUncertainAsBad: options.treat_uncertain_as_bad,
            percentDataBad: options.percent_data_bad,
            percentDataGood: options.percent_data_good,
            useSlopedExtrapolation: options.use_sloped_extrapolation,
        },
    };
    let mut node = UA_HistoryReadValueId {
        nodeId: node_id.clone().into_raw(),
        ..UA_HistoryReadValueId::default()
    };
    if let Some(bytes) = continuation {
        node.continuationPoint = ua::ByteString::new(bytes).into_raw();
    }

    let mut extension = UA_ExtensionObject {
        encoding: UA_ExtensionObjectEncoding::UA_EXTENSIONOBJECT_DECODED,
        ..UA_ExtensionObject::default()
    };
    // SAFETY: union 在 encoding 为 DECODED 时使用 decoded 分支；type/data 都指向本次调用
    // 期间存活的栈对象，C 侧只编码请求，不接管所有权。
    unsafe {
        let decoded = extension.content.decoded.as_mut();
        decoded.type_ = &UA_TYPES[UA_TYPES_READPROCESSEDDETAILS as usize];
        decoded.data = ptr::from_mut(&mut details).cast::<c_void>();
    }

    let request = UA_HistoryReadRequest {
        historyReadDetails: extension,
        timestampsToReturn: UA_TimestampsToReturn::UA_TIMESTAMPSTORETURN_SOURCE,
        nodesToReadSize: 1,
        nodesToRead: ptr::from_mut(&mut node),
        ..UA_HistoryReadRequest::default()
    };

    // SAFETY: request 指向的 details/node 在调用期间存活；返回的 response 由本函数清理。
    let mut response = unsafe { UA_Client_Service_historyRead(client.as_mut_ptr(), request) };
    let service_status = ua::StatusCode::from_raw(response.responseHeader.serviceResult);
    let mut collector = Collector::default();
    let mut result_status = service_status.clone();
    let mut next = None;

    if service_status.is_good() {
        if response.resultsSize == 0 || response.results.is_null() {
            result_status = ua::StatusCode::from_raw(open62541_sys::UA_STATUSCODE_BADNODATA);
        } else {
            // SAFETY: 响应有 `resultsSize` 个结果，当前只读第一个。
            let result = unsafe { &*response.results };
            result_status = ua::StatusCode::from_raw(result.statusCode);
            if result_status.is_good() {
                // SAFETY: `historyData` 是响应持有的 ExtensionObject，清理前有效。
                unsafe { append_history_data(&result.historyData, &mut collector) };
                if let Some(bytes) = ua::ByteString::raw_ref(&result.continuationPoint).as_bytes()
                    && !bytes.is_empty()
                {
                    next = Some(bytes.to_vec());
                }
            }
        }
    }

    // SAFETY: response/node/aggregate_type 都由本函数拥有，只清理一次。
    unsafe {
        UA_HistoryReadResponse_clear(&mut response);
        UA_HistoryReadValueId_clear(&mut node);
        open62541_sys::UA_NodeId_clear(&mut aggregate_type);
    }

    if !service_status.is_good() {
        bail!("HistoryRead Processed 服务失败: {service_status:?}");
    }
    Ok((collector.values, result_status, next))
}
/// 读取指定时刻的历史值；每个请求时间返回最近一个不晚于该时刻的样本。
///
/// 找不到样本的时间点返回 `BadNoData` 的 `DataValue`，结果数组长度与 `times` 一致。
pub fn read_at_time_history(
    client: &mut Client,
    node_id: &ua::NodeId,
    times: &[ua::DateTime],
) -> Result<Vec<ua::DataValue>> {
    read_at_time_history_with_bounds(client, node_id, times, false)
}

/// 读取指定时间点的历史值，并显式指定 `useSimpleBounds`。
///
/// `use_simple_bounds = false` 时在前后样本之间线性插值；`true` 时保持前值。
pub fn read_at_time_history_with_bounds(
    client: &mut Client,
    node_id: &ua::NodeId,
    times: &[ua::DateTime],
    use_simple_bounds: bool,
) -> Result<Vec<ua::DataValue>> {
    if times.is_empty() {
        bail!("read_at_time_history 至少需要一个时间点");
    }

    let mut values = Vec::new();
    let mut continuation = None;
    // 服务端每次最多处理 1000 个请求时间；这里跟随 continuation point。
    for _ in 0..1024 {
        let (page, status, next) = request_at_time_page(
            client,
            node_id,
            times,
            continuation.as_deref(),
            use_simple_bounds,
        )?;
        if !status.is_good() {
            bail!("HistoryRead AtTime 失败: {status:?}");
        }
        values.extend(page);
        let Some(next) = next else {
            return Ok(values);
        };
        continuation = Some(next);
    }
    bail!("HistoryRead AtTime 分页次数超过上限")
}

/// 请求一页按时间点读取结果；返回本页值、节点状态和下一页 continuation point。
fn request_at_time_page(
    client: &mut Client,
    node_id: &ua::NodeId,
    times: &[ua::DateTime],
    continuation: Option<&[u8]>,
    use_simple_bounds: bool,
) -> Result<(Vec<ua::DataValue>, ua::StatusCode, Option<Vec<u8>>)> {
    let mut request_times = times
        .iter()
        .cloned()
        .map(ua::DateTime::into_raw)
        .collect::<Vec<_>>();
    let mut details = UA_ReadAtTimeDetails {
        reqTimesSize: request_times.len(),
        reqTimes: request_times.as_mut_ptr(),
        useSimpleBounds: UA_Boolean::from(use_simple_bounds),
    };
    let mut node = UA_HistoryReadValueId {
        nodeId: node_id.clone().into_raw(),
        ..UA_HistoryReadValueId::default()
    };
    if let Some(bytes) = continuation {
        node.continuationPoint = ua::ByteString::new(bytes).into_raw();
    }
    let mut extension = UA_ExtensionObject {
        encoding: UA_ExtensionObjectEncoding::UA_EXTENSIONOBJECT_DECODED,
        ..UA_ExtensionObject::default()
    };
    // SAFETY: type/data 指向调用期间存活的栈对象，C 侧只编码请求，不接管所有权。
    unsafe {
        let decoded = extension.content.decoded.as_mut();
        decoded.type_ = &UA_TYPES[UA_TYPES_READATTIMEDETAILS as usize];
        decoded.data = ptr::from_mut(&mut details).cast::<c_void>();
    }

    let request = UA_HistoryReadRequest {
        historyReadDetails: extension,
        timestampsToReturn: UA_TimestampsToReturn::UA_TIMESTAMPSTORETURN_SOURCE,
        nodesToReadSize: 1,
        nodesToRead: ptr::from_mut(&mut node),
        ..UA_HistoryReadRequest::default()
    };
    // SAFETY: request 指向的 details/node 在调用期间存活；response 由本函数清理。
    let mut response = unsafe { UA_Client_Service_historyRead(client.as_mut_ptr(), request) };
    let service_status = ua::StatusCode::from_raw(response.responseHeader.serviceResult);
    let mut collector = Collector::default();
    let mut result_status = service_status.clone();
    let mut next = None;

    if service_status.is_good() {
        if response.resultsSize == 0 || response.results.is_null() {
            result_status = ua::StatusCode::from_raw(open62541_sys::UA_STATUSCODE_BADNODATA);
        } else {
            // SAFETY: 响应有 `resultsSize` 个结果，当前只读第一个。
            let result = unsafe { &*response.results };
            result_status = ua::StatusCode::from_raw(result.statusCode);
            if result_status.is_good() {
                // SAFETY: `historyData` 是响应持有的 ExtensionObject，清理前有效。
                unsafe { append_history_data(&result.historyData, &mut collector) };
                if let Some(bytes) = ua::ByteString::raw_ref(&result.continuationPoint).as_bytes()
                    && !bytes.is_empty()
                {
                    next = Some(bytes.to_vec());
                }
            }
        }
    }

    // SAFETY: response/node 都由本函数拥有，只清理一次。
    unsafe {
        UA_HistoryReadResponse_clear(&mut response);
        UA_HistoryReadValueId_clear(&mut node);
    }
    drop(request_times);

    if !service_status.is_good() {
        bail!("HistoryRead AtTime 服务失败: {service_status:?}");
    }
    Ok((collector.values, result_status, next))
}
/// 把响应里的 `UA_HistoryData` 深拷贝到 collector；非预期类型直接忽略。
unsafe fn append_history_data(data: *const UA_ExtensionObject, collector: &mut Collector) {
    if data.is_null() {
        return;
    }
    // SAFETY: 回调参数/响应字段在调用期间有效。
    let extension = unsafe { &*data };
    if extension.encoding.0 != UA_ExtensionObjectEncoding::UA_EXTENSIONOBJECT_DECODED.0 {
        return;
    }

    // SAFETY: decoded 联合字段在 encoding 为 DECODED 时有效。
    let decoded = unsafe { extension.content.decoded.as_ref() };
    let history_type = unsafe { &UA_TYPES[UA_TYPES_HISTORYDATA as usize] };
    if decoded.data.is_null() || decoded.type_ != history_type {
        return;
    }

    // SAFETY: 类型已确认是 UA_HistoryData。
    let history = unsafe { &*decoded.data.cast::<UA_HistoryData>() };
    if history.dataValuesSize == 0 || history.dataValues.is_null() {
        return;
    }

    for index in 0..history.dataValuesSize {
        // SAFETY: `dataValues` 指向 `dataValuesSize` 个有效元素。
        let value = unsafe { &*history.dataValues.add(index) };
        collector.values.push(ua::DataValue::raw_ref(value).clone());
    }
}

#[derive(Default)]
struct Collector {
    values: Vec<ua::DataValue>,
}

unsafe extern "C" fn collect(
    _client: *mut UA_Client,
    _node_id: *const open62541_sys::UA_NodeId,
    _more_data_available: UA_Boolean,
    data: *const UA_ExtensionObject,
    context: *mut c_void,
) -> UA_Boolean {
    if data.is_null() || context.is_null() {
        return UA_Boolean::from(true);
    }

    // SAFETY: 回调参数在调用期间有效；上下文由 `read_raw_history` 保证。
    unsafe { append_history_data(data, &mut *context.cast::<Collector>()) };
    UA_Boolean::from(true)
}
