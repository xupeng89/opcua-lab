//! 客户端历史数据读取（HistoryRead Raw / Modified 的 Raw 子集）。
//!
//! 返回页结构保留 `continuation_point`，调用方可用 [`continue_history_raw`] 连续拉取；
//! 服务端本次仅实现内存原始历史，HistoryUpdate、事件历史与聚合读取未迁移。

use std::time::SystemTime;

use opcua::{
    client::HistoryReadAction,
    types::{
        ByteString, DataValue, DateTime, HistoryData, HistoryReadValueId, ReadRawModifiedDetails,
        StatusCode, TimestampsToReturn, Variant,
    },
};
use thiserror::Error;

use crate::client::handle::ClientHandle;
use crate::client::node_ref::NodeRef;
use crate::mapping::{datetime_to_system_time, system_time_to_datetime};

/// 未显式指定 `num_values_per_node` 时使用的默认页大小（与服务端单页上限一致）。
pub const DEFAULT_HISTORY_MAX_VALUES: u32 = 1000;

/// 原始历史读取参数。
#[derive(Debug, Clone)]
pub struct HistoryReadOptions {
    /// 起始源时间（含）；`None` 表示不设下界。
    pub start_time: Option<SystemTime>,
    /// 结束源时间（含）；`None` 表示不设上界。
    pub end_time: Option<SystemTime>,
    /// 每页最多返回的样本数；0 表示使用服务端默认上限。
    pub num_values_per_node: u32,
    /// 是否在起止边界各附加一条最近样本（OPC UA `returnBounds`）。
    pub return_bounds: bool,
    /// 返回哪些时间戳：Source / Server / Both / Neither。
    pub timestamps_to_return: TimestampsToReturn,
}

impl Default for HistoryReadOptions {
    fn default() -> Self {
        Self {
            start_time: None,
            end_time: None,
            num_values_per_node: DEFAULT_HISTORY_MAX_VALUES,
            return_bounds: false,
            timestamps_to_return: TimestampsToReturn::Both,
        }
    }
}

/// 一条历史样本（协议无关的客户端视图）。
#[derive(Debug, Clone, PartialEq)]
pub struct HistoryValue {
    pub value: Option<Variant>,
    pub status: StatusCode,
    pub source_timestamp: Option<DateTime>,
    pub server_timestamp: Option<DateTime>,
}

/// 一页历史读取结果。
#[derive(Debug, Clone, Default)]
pub struct HistoryReadPage {
    pub values: Vec<HistoryValue>,
    /// 下一页延续点；没有更多数据时为 `None`。
    pub continuation_point: Option<ByteString>,
}

/// 历史读取失败分类。
#[derive(Debug, Error)]
pub enum HistoryReadError {
    #[error("历史读取被拒绝: {status_name}（0x{status_code:08X}）")]
    Rejected {
        status_code: u32,
        status_name: String,
    },

    #[error("历史读取协议错误: {message}")]
    Protocol { message: String },
}

impl HistoryReadError {
    #[must_use]
    pub fn status_code(&self) -> Option<u32> {
        match self {
            Self::Rejected { status_code, .. } => Some(*status_code),
            Self::Protocol { .. } => None,
        }
    }
}

/// 读取一页原始历史。
pub async fn read_history_raw(
    client: &ClientHandle,
    node_id: impl Into<NodeRef>,
    options: &HistoryReadOptions,
) -> Result<HistoryReadPage, HistoryReadError> {
    request_history_raw(client, node_id.into(), options, ByteString::null()).await
}

/// 使用上一页返回的 `continuation_point` 继续读取下一页。
pub async fn continue_history_raw(
    client: &ClientHandle,
    node_id: impl Into<NodeRef>,
    options: &HistoryReadOptions,
    continuation_point: ByteString,
) -> Result<HistoryReadPage, HistoryReadError> {
    request_history_raw(client, node_id.into(), options, continuation_point).await
}

async fn request_history_raw(
    client: &ClientHandle,
    node_id: NodeRef,
    options: &HistoryReadOptions,
    continuation_point: ByteString,
) -> Result<HistoryReadPage, HistoryReadError> {
    let details = ReadRawModifiedDetails {
        is_read_modified: false,
        start_time: options
            .start_time
            .map(system_time_to_datetime)
            .unwrap_or_else(DateTime::null),
        end_time: options
            .end_time
            .map(system_time_to_datetime)
            .unwrap_or_else(DateTime::null),
        num_values_per_node: options.num_values_per_node,
        return_bounds: options.return_bounds,
    };
    let value_id = HistoryReadValueId {
        node_id: node_id.to_ua_node_id(),
        continuation_point,
        ..HistoryReadValueId::default()
    };
    let results = client
        .session()
        .history_read(
            HistoryReadAction::ReadRawModifiedDetails(details),
            options.timestamps_to_return,
            false,
            &[value_id],
        )
        .await
        .map_err(|error| HistoryReadError::Protocol {
            message: format!("{error}"),
        })?;
    let Some(results) = results.into_iter().next() else {
        return Err(HistoryReadError::Protocol {
            message: "HistoryRead 响应中没有结果".to_owned(),
        });
    };
    if results.status_code.is_bad() {
        return Err(HistoryReadError::Rejected {
            status_code: results.status_code.bits(),
            status_name: format!("{:?}", results.status_code),
        });
    }
    let values = if results.history_data.is_null() {
        Vec::new()
    } else {
        let Some(data) = results.history_data.inner_as::<HistoryData>() else {
            return Err(HistoryReadError::Protocol {
                message: "HistoryRead 响应不是 HistoryData".to_owned(),
            });
        };
        data.data_values
            .clone()
            .unwrap_or_default()
            .into_iter()
            .map(history_value)
            .collect()
    };
    let continuation_point = (!results.continuation_point.is_null_or_empty())
        .then(|| results.continuation_point.clone());
    Ok(HistoryReadPage {
        values,
        continuation_point,
    })
}

fn history_value(data_value: DataValue) -> HistoryValue {
    HistoryValue {
        value: data_value.value,
        status: data_value.status.unwrap_or(StatusCode::Good),
        source_timestamp: data_value.source_timestamp,
        server_timestamp: data_value.server_timestamp,
    }
}

/// 把一个历史 DataValue 的源时间戳转换为 `SystemTime`（供上层过滤/展示）。
#[must_use]
pub fn history_source_time(value: &HistoryValue) -> Option<SystemTime> {
    value
        .source_timestamp
        .as_ref()
        .and_then(datetime_to_system_time)
}
