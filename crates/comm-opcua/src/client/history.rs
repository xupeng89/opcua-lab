//! 客户端 HistoryRead：直接调用 open62541 的 raw 迭代接口。
//!
//! 高层 `open62541-rs` 没有 History API，这里只做最小封装：一次同步读取，回调里把
//! `UA_DataValue` 深拷贝到 Rust Vec。P3 spike 用它验证服务端 readRaw 是否返回预期样本。

use anyhow::{Result, bail};
use open62541::{Client, DataType as _, ua};
use open62541_sys::{
    UA_Boolean, UA_Client, UA_Client_HistoryRead_raw, UA_ExtensionObject,
    UA_ExtensionObjectEncoding, UA_HistoryData, UA_String, UA_TimestampsToReturn,
};
use std::{ffi::c_void, ptr};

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
    let extension = unsafe { &*data };
    if extension.encoding.0 != UA_ExtensionObjectEncoding::UA_EXTENSIONOBJECT_DECODED.0 {
        return UA_Boolean::from(true);
    }

    // SAFETY: decoded 联合字段在 encoding 为 DECODED 时有效。
    let decoded = unsafe { extension.content.decoded.as_ref() };
    if decoded.data.is_null() {
        return UA_Boolean::from(true);
    }

    // SAFETY: 客户端 HistoryRead 的 decoded 内容固定为 UA_HistoryData。
    let history = unsafe { &*decoded.data.cast::<UA_HistoryData>() };
    if history.dataValuesSize == 0 || history.dataValues.is_null() {
        return UA_Boolean::from(true);
    }

    let collector = unsafe { &mut *context.cast::<Collector>() };
    for index in 0..history.dataValuesSize {
        // SAFETY: `dataValues` 指向 `dataValuesSize` 个有效元素。
        let value = unsafe { &*history.dataValues.add(index) };
        collector.values.push(ua::DataValue::raw_ref(value).clone());
    }

    UA_Boolean::from(true)
}
