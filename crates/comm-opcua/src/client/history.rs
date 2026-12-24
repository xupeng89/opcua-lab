//! 客户端历史数据读取与更新（HistoryRead Raw/Modified/AtTime/Processed、HistoryUpdate）。
//!
//! 返回页结构保留 `continuation_point`，调用方可用 [`continue_history_raw`] 连续拉取；
//! 服务端本次仅实现内存原始历史，事件历史与持久化未迁移。

use std::time::SystemTime;

use opcua::{
    client::{HistoryReadAction, HistoryUpdateAction},
    types::{
        AggregateConfiguration, ByteString, DataValue, DateTime, DeleteEventDetails,
        DeleteRawModifiedDetails, EventFilter, HistoryData, HistoryEvent, HistoryModifiedData,
        HistoryReadValueId, HistoryUpdateType, NodeId, ObjectId, PerformUpdateType,
        ReadAtTimeDetails, ReadEventDetails, ReadProcessedDetails, ReadRawModifiedDetails,
        StatusCode, TimestampsToReturn, UpdateDataDetails, Variant,
    },
};
use thiserror::Error;

use crate::client::events::{EventNotification, event_filter_with_fields, parse_event_with_fields};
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

/// 支持的 `readProcessed` 聚合函数。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HistoryAggregate {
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

impl HistoryAggregate {
    /// 对应的 OPC UA `AggregateFunction` 节点 ID。
    #[must_use]
    pub fn node_id(self) -> NodeId {
        match self {
            Self::Interpolative => NodeId::from(ObjectId::AggregateFunction_Interpolative),
            Self::Average => NodeId::from(ObjectId::AggregateFunction_Average),
            Self::TimeAverage => NodeId::from(ObjectId::AggregateFunction_TimeAverage),
            Self::TimeAverage2 => NodeId::from(ObjectId::AggregateFunction_TimeAverage2),
            Self::Total => NodeId::from(ObjectId::AggregateFunction_Total),
            Self::Total2 => NodeId::from(ObjectId::AggregateFunction_Total2),
            Self::Minimum => NodeId::from(ObjectId::AggregateFunction_Minimum),
            Self::Maximum => NodeId::from(ObjectId::AggregateFunction_Maximum),
            Self::MinimumActualTime => NodeId::from(ObjectId::AggregateFunction_MinimumActualTime),
            Self::MaximumActualTime => NodeId::from(ObjectId::AggregateFunction_MaximumActualTime),
            Self::Minimum2 => NodeId::from(ObjectId::AggregateFunction_Minimum2),
            Self::Maximum2 => NodeId::from(ObjectId::AggregateFunction_Maximum2),
            Self::MinimumActualTime2 => {
                NodeId::from(ObjectId::AggregateFunction_MinimumActualTime2)
            }
            Self::MaximumActualTime2 => {
                NodeId::from(ObjectId::AggregateFunction_MaximumActualTime2)
            }
            Self::Range2 => NodeId::from(ObjectId::AggregateFunction_Range2),
            Self::Range => NodeId::from(ObjectId::AggregateFunction_Range),
            Self::Delta => NodeId::from(ObjectId::AggregateFunction_Delta),
            Self::AnnotationCount => NodeId::from(ObjectId::AggregateFunction_AnnotationCount),
            Self::Count => NodeId::from(ObjectId::AggregateFunction_Count),
            Self::NumberOfTransitions => {
                NodeId::from(ObjectId::AggregateFunction_NumberOfTransitions)
            }
            Self::Start => NodeId::from(ObjectId::AggregateFunction_Start),
            Self::End => NodeId::from(ObjectId::AggregateFunction_End),
            Self::StartBound => NodeId::from(ObjectId::AggregateFunction_StartBound),
            Self::EndBound => NodeId::from(ObjectId::AggregateFunction_EndBound),
            Self::DeltaBounds => NodeId::from(ObjectId::AggregateFunction_DeltaBounds),
            Self::DurationGood => NodeId::from(ObjectId::AggregateFunction_DurationGood),
            Self::DurationBad => NodeId::from(ObjectId::AggregateFunction_DurationBad),
            Self::PercentGood => NodeId::from(ObjectId::AggregateFunction_PercentGood),
            Self::PercentBad => NodeId::from(ObjectId::AggregateFunction_PercentBad),
            Self::DurationInStateZero => {
                NodeId::from(ObjectId::AggregateFunction_DurationInStateZero)
            }
            Self::DurationInStateNonZero => {
                NodeId::from(ObjectId::AggregateFunction_DurationInStateNonZero)
            }
            Self::WorstQuality => NodeId::from(ObjectId::AggregateFunction_WorstQuality),
            Self::WorstQuality2 => NodeId::from(ObjectId::AggregateFunction_WorstQuality2),
            Self::StandardDeviationSample => {
                NodeId::from(ObjectId::AggregateFunction_StandardDeviationSample)
            }
            Self::VarianceSample => NodeId::from(ObjectId::AggregateFunction_VarianceSample),
            Self::StandardDeviationPopulation => {
                NodeId::from(ObjectId::AggregateFunction_StandardDeviationPopulation)
            }
            Self::VariancePopulation => {
                NodeId::from(ObjectId::AggregateFunction_VariancePopulation)
            }
        }
    }
}

/// `readProcessed` 的 `AggregateConfiguration` 客户端配置。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HistoryAggregateConfiguration {
    /// 为 `true` 时忽略其余字段，使用服务端默认聚合配置。
    pub use_server_capabilities_defaults: bool,
    /// 把 Uncertain 质量视为不可用（默认按可用处理）。
    pub treat_uncertain_as_bad: bool,
    /// 桶内 Bad 数据时长占比达到该百分比时，聚合结果质量判为 Bad。
    pub percent_data_bad: u8,
    /// 桶内可用数据时长占比达到该百分比时，聚合结果质量判为 Good，否则 Uncertain。
    pub percent_data_good: u8,
    /// `TimeAverage` 在桶末尾用最后两个样本的斜率外推。
    pub use_sloped_extrapolation: bool,
}

impl Default for HistoryAggregateConfiguration {
    fn default() -> Self {
        Self {
            use_server_capabilities_defaults: true,
            treat_uncertain_as_bad: false,
            percent_data_bad: 100,
            percent_data_good: 100,
            use_sloped_extrapolation: false,
        }
    }
}

impl HistoryAggregateConfiguration {
    fn to_wire(self) -> AggregateConfiguration {
        AggregateConfiguration {
            use_server_capabilities_defaults: self.use_server_capabilities_defaults,
            treat_uncertain_as_bad: self.treat_uncertain_as_bad,
            percent_data_bad: self.percent_data_bad,
            percent_data_good: self.percent_data_good,
            use_sloped_extrapolation: self.use_sloped_extrapolation,
        }
    }
}

/// `readProcessed` 聚合读取参数。
#[derive(Debug, Clone)]
pub struct HistoryProcessedOptions {
    pub start_time: SystemTime,
    pub end_time: SystemTime,
    /// 分桶间隔（毫秒），必须大于 0。
    pub processing_interval_ms: f64,
    pub aggregate: HistoryAggregate,
    pub timestamps_to_return: TimestampsToReturn,
    pub aggregate_configuration: HistoryAggregateConfiguration,
}

/// 聚合读取历史值（`HistoryRead` processed），自动跟随 continuation point 直到读完。
pub async fn read_history_processed(
    client: &ClientHandle,
    node_id: impl Into<NodeRef>,
    options: &HistoryProcessedOptions,
) -> Result<HistoryReadPage, HistoryReadError> {
    let node_id = node_id.into().to_ua_node_id();
    let details = ReadProcessedDetails {
        start_time: system_time_to_datetime(options.start_time),
        end_time: system_time_to_datetime(options.end_time),
        processing_interval: options.processing_interval_ms,
        aggregate_type: Some(vec![options.aggregate.node_id()]),
        aggregate_configuration: options.aggregate_configuration.to_wire(),
    };
    let mut all_values = Vec::new();
    let mut continuation_point = ByteString::null();
    for _ in 0..1024 {
        let value_id = HistoryReadValueId {
            node_id: node_id.clone(),
            continuation_point: continuation_point.clone(),
            ..HistoryReadValueId::default()
        };
        let results = client
            .session()
            .history_read(
                HistoryReadAction::ReadProcessedDetails(details.clone()),
                options.timestamps_to_return,
                false,
                &[value_id],
            )
            .await
            .map_err(|error| HistoryReadError::Protocol {
                message: format!("{error}"),
            })?;
        let Some(result) = results.into_iter().next() else {
            return Err(HistoryReadError::Protocol {
                message: "HistoryRead 响应中没有结果".to_owned(),
            });
        };
        if result.status_code.is_bad() {
            return Err(HistoryReadError::Rejected {
                status_code: result.status_code.bits(),
                status_name: format!("{:?}", result.status_code),
            });
        }
        if !result.history_data.is_null() {
            let Some(data) = result.history_data.inner_as::<HistoryData>() else {
                return Err(HistoryReadError::Protocol {
                    message: "HistoryRead 响应不是 HistoryData".to_owned(),
                });
            };
            all_values.extend(
                data.data_values
                    .clone()
                    .unwrap_or_default()
                    .into_iter()
                    .map(history_value),
            );
        }
        if result.continuation_point.is_null_or_empty() {
            return Ok(HistoryReadPage {
                values: all_values,
                continuation_point: None,
            });
        }
        continuation_point = result.continuation_point;
    }
    Err(HistoryReadError::Protocol {
        message: "HistoryRead processed 分页次数超过上限".to_owned(),
    })
}

/// 修改历史中的修改元信息。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HistoryModificationInfo {
    pub modification_time: Option<DateTime>,
    /// OPC UA `HistoryUpdateType`：Insert / Replace / Update / Delete。
    pub update_type: HistoryUpdateType,
    /// 修改用户；匿名会话或实时采集样本为 `None`。
    pub user_name: Option<String>,
}

/// 一条修改历史（值 + 修改元信息）。
#[derive(Debug, Clone, PartialEq)]
pub struct HistoryModifiedValue {
    pub value: HistoryValue,
    pub modification: HistoryModificationInfo,
}

/// 一页修改历史读取结果。
#[derive(Debug, Clone, Default)]
pub struct HistoryModifiedPage {
    pub values: Vec<HistoryModifiedValue>,
    /// 下一页延续点；没有更多数据时为 `None`。
    pub continuation_point: Option<ByteString>,
}

/// 读取一页修改历史（`HistoryRead` rawModified 且 `isReadModified=true`）。
pub async fn read_history_modified(
    client: &ClientHandle,
    node_id: impl Into<NodeRef>,
    options: &HistoryReadOptions,
) -> Result<HistoryModifiedPage, HistoryReadError> {
    request_history_modified(client, node_id.into(), options, ByteString::null()).await
}

/// 使用上一页返回的 `continuation_point` 继续读取修改历史。
pub async fn continue_history_modified(
    client: &ClientHandle,
    node_id: impl Into<NodeRef>,
    options: &HistoryReadOptions,
    continuation_point: ByteString,
) -> Result<HistoryModifiedPage, HistoryReadError> {
    request_history_modified(client, node_id.into(), options, continuation_point).await
}

async fn request_history_modified(
    client: &ClientHandle,
    node_id: NodeRef,
    options: &HistoryReadOptions,
    continuation_point: ByteString,
) -> Result<HistoryModifiedPage, HistoryReadError> {
    let details = ReadRawModifiedDetails {
        is_read_modified: true,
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
    let Some(result) = results.into_iter().next() else {
        return Err(HistoryReadError::Protocol {
            message: "HistoryRead 响应中没有结果".to_owned(),
        });
    };
    if result.status_code.is_bad() {
        return Err(HistoryReadError::Rejected {
            status_code: result.status_code.bits(),
            status_name: format!("{:?}", result.status_code),
        });
    }
    let mut values = Vec::new();
    if !result.history_data.is_null() {
        let Some(data) = result.history_data.inner_as::<HistoryModifiedData>() else {
            return Err(HistoryReadError::Protocol {
                message: "HistoryRead 响应不是 HistoryModifiedData".to_owned(),
            });
        };
        let data_values = data.data_values.clone().unwrap_or_default();
        let infos = data.modification_infos.clone().unwrap_or_default();
        if data_values.len() != infos.len() {
            return Err(HistoryReadError::Protocol {
                message: format!(
                    "HistoryModifiedData 值与修改信息数量不一致: {} != {}",
                    data_values.len(),
                    infos.len()
                ),
            });
        }
        values.extend(
            data_values
                .into_iter()
                .zip(infos)
                .map(|(data_value, info)| HistoryModifiedValue {
                    value: history_value(data_value),
                    modification: HistoryModificationInfo {
                        modification_time: Some(info.modification_time),
                        update_type: info.update_type,
                        user_name: (!info.user_name.is_null()).then(|| info.user_name.to_string()),
                    },
                }),
        );
    }
    let continuation_point =
        (!result.continuation_point.is_null_or_empty()).then(|| result.continuation_point.clone());
    Ok(HistoryModifiedPage {
        values,
        continuation_point,
    })
}

/// 按请求时间列表读取历史值（`HistoryRead` atTime），自动跟随 continuation point 直到读完。
///
/// 返回的 `values` 与 `times` 一一对应；早于首条历史样本的位置返回 `BadNoData`。
pub async fn read_history_at_time(
    client: &ClientHandle,
    node_id: impl Into<NodeRef>,
    times: &[SystemTime],
    use_simple_bounds: bool,
    timestamps_to_return: TimestampsToReturn,
) -> Result<HistoryReadPage, HistoryReadError> {
    let node_id = node_id.into().to_ua_node_id();
    let details = ReadAtTimeDetails {
        req_times: Some(times.iter().copied().map(system_time_to_datetime).collect()),
        use_simple_bounds,
    };
    let mut all_values = Vec::new();
    let mut continuation_point = ByteString::null();
    for _ in 0..1024 {
        let value_id = HistoryReadValueId {
            node_id: node_id.clone(),
            continuation_point: continuation_point.clone(),
            ..HistoryReadValueId::default()
        };
        let results = client
            .session()
            .history_read(
                HistoryReadAction::ReadAtTimeDetails(details.clone()),
                timestamps_to_return,
                false,
                &[value_id],
            )
            .await
            .map_err(|error| HistoryReadError::Protocol {
                message: format!("{error}"),
            })?;
        let Some(result) = results.into_iter().next() else {
            return Err(HistoryReadError::Protocol {
                message: "HistoryRead 响应中没有结果".to_owned(),
            });
        };
        if result.status_code.is_bad() {
            return Err(HistoryReadError::Rejected {
                status_code: result.status_code.bits(),
                status_name: format!("{:?}", result.status_code),
            });
        }
        if !result.history_data.is_null() {
            let Some(data) = result.history_data.inner_as::<HistoryData>() else {
                return Err(HistoryReadError::Protocol {
                    message: "HistoryRead 响应不是 HistoryData".to_owned(),
                });
            };
            all_values.extend(
                data.data_values
                    .clone()
                    .unwrap_or_default()
                    .into_iter()
                    .map(history_value),
            );
        }
        if result.continuation_point.is_null_or_empty() {
            return Ok(HistoryReadPage {
                values: all_values,
                continuation_point: None,
            });
        }
        continuation_point = result.continuation_point;
    }
    Err(HistoryReadError::Protocol {
        message: "HistoryRead atTime 分页次数超过上限".to_owned(),
    })
}

/// 事件历史读取参数（`HistoryRead` events）。
#[derive(Debug, Clone)]
pub struct HistoryEventOptions {
    pub start_time: SystemTime,
    pub end_time: SystemTime,
    /// 每页最多返回的事件数；0 表示使用服务端默认上限（1000）。
    pub max_values_per_node: u32,
    /// severity 下限；大于 0 时下推到 WhereClause（Severity >= min_severity）。
    pub min_severity: u16,
    /// 额外选择的自定义事件字段名（按 ns0 BrowseName 匹配）。
    pub extra_fields: Vec<String>,
}

impl HistoryEventOptions {
    #[must_use]
    pub fn new(start_time: SystemTime, end_time: SystemTime) -> Self {
        Self {
            start_time,
            end_time,
            max_values_per_node: DEFAULT_HISTORY_MAX_VALUES,
            min_severity: 0,
            extra_fields: Vec::new(),
        }
    }
}

/// 读取事件源的历史事件，自动跟随 continuation point 直到读完。
pub async fn read_event_history(
    client: &ClientHandle,
    source: impl Into<NodeRef>,
    options: &HistoryEventOptions,
) -> Result<Vec<EventNotification>, HistoryReadError> {
    let filter = event_filter_with_fields(options.min_severity, &options.extra_fields);
    read_event_history_with_filter(
        client,
        source,
        options.start_time,
        options.end_time,
        options.max_values_per_node,
        &filter,
        &options.extra_fields,
    )
    .await
}

/// 使用调用方提供的 `EventFilter` 读取事件历史；返回事件按时间顺序展开。
pub async fn read_event_history_with_filter(
    client: &ClientHandle,
    source: impl Into<NodeRef>,
    start_time: SystemTime,
    end_time: SystemTime,
    max_values_per_node: u32,
    filter: &EventFilter,
    extra_fields: &[String],
) -> Result<Vec<EventNotification>, HistoryReadError> {
    let node_id = source.into().to_ua_node_id();
    let details = ReadEventDetails {
        num_values_per_node: max_values_per_node,
        start_time: system_time_to_datetime(start_time),
        end_time: system_time_to_datetime(end_time),
        filter: filter.clone(),
    };
    let mut events = Vec::new();
    let mut continuation_point = ByteString::null();
    for _ in 0..1024 {
        let value_id = HistoryReadValueId {
            node_id: node_id.clone(),
            continuation_point: continuation_point.clone(),
            ..HistoryReadValueId::default()
        };
        let results = client
            .session()
            .history_read(
                HistoryReadAction::ReadEventDetails(details.clone()),
                TimestampsToReturn::Both,
                false,
                &[value_id],
            )
            .await
            .map_err(|error| HistoryReadError::Protocol {
                message: format!("{error}"),
            })?;
        let Some(result) = results.into_iter().next() else {
            return Err(HistoryReadError::Protocol {
                message: "HistoryRead 响应中没有结果".to_owned(),
            });
        };
        if result.status_code.is_bad() {
            return Err(HistoryReadError::Rejected {
                status_code: result.status_code.bits(),
                status_name: format!("{:?}", result.status_code),
            });
        }
        if !result.history_data.is_null() {
            let Some(data) = result.history_data.inner_as::<HistoryEvent>() else {
                return Err(HistoryReadError::Protocol {
                    message: "HistoryRead 响应不是 HistoryEvent".to_owned(),
                });
            };
            for event in data.events.clone().unwrap_or_default() {
                let fields = event.event_fields.unwrap_or_default();
                events.push(parse_event_with_fields(&fields, extra_fields));
            }
        }
        if result.continuation_point.is_null_or_empty() {
            return Ok(events);
        }
        continuation_point = result.continuation_point;
    }
    Err(HistoryReadError::Protocol {
        message: "HistoryRead 事件分页次数超过上限".to_owned(),
    })
}

/// 按 EventId 删除事件历史；返回逐 ID 操作状态（未知 ID 为 `BadEventIdUnknown`）。
pub async fn delete_event_history(
    client: &ClientHandle,
    source: impl Into<NodeRef>,
    event_ids: &[Vec<u8>],
) -> Result<HistoryUpdateOutcome, HistoryUpdateError> {
    if event_ids.is_empty() {
        return Err(HistoryUpdateError::Protocol {
            message: "delete_event_history 至少需要一个 EventId".to_owned(),
        });
    }
    let node_id = source.into().to_ua_node_id();
    let details = DeleteEventDetails {
        node_id,
        event_ids: Some(event_ids.iter().cloned().map(ByteString::from).collect()),
    };
    request_history_update(client, HistoryUpdateAction::DeleteEventDetails(details)).await
}

/// 历史更新结果：`status` 为整体状态，`operation_results` 为逐条操作状态（如 updateData 的每条值）。
#[derive(Debug, Clone, Default, PartialEq)]
pub struct HistoryUpdateOutcome {
    pub status: StatusCode,
    pub operation_results: Vec<StatusCode>,
}

/// 历史更新失败分类。
#[derive(Debug, Error)]
pub enum HistoryUpdateError {
    #[error("历史更新被拒绝: {status_name}（0x{status_code:08X}）")]
    Rejected {
        status_code: u32,
        status_name: String,
    },

    #[error("历史更新协议错误: {message}")]
    Protocol { message: String },
}

impl HistoryUpdateError {
    #[must_use]
    pub fn status_code(&self) -> Option<u32> {
        match self {
            Self::Rejected { status_code, .. } => Some(*status_code),
            Self::Protocol { .. } => None,
        }
    }
}

/// 通过 `HistoryUpdate` 的 `updateData` 写入/替换/更新/删除历史值。
///
/// 整体请求被拒绝时返回 `Err(HistoryUpdateError::Rejected)`；请求被处理但个别值失败时返回
/// `Ok(outcome)`，失败原因在 `outcome.operation_results` 中逐条给出。
pub async fn update_history_data(
    client: &ClientHandle,
    node_id: impl Into<NodeRef>,
    perform: PerformUpdateType,
    values: Vec<DataValue>,
) -> Result<HistoryUpdateOutcome, HistoryUpdateError> {
    let node_id = node_id.into().to_ua_node_id();
    let details = UpdateDataDetails {
        node_id,
        perform_insert_replace: perform,
        update_values: Some(values),
    };
    request_history_update(client, HistoryUpdateAction::UpdateDataDetails(details)).await
}

/// 通过 `HistoryUpdate` 的 `deleteRawModified`（`isDeleteModified=true`）清除修改元信息，保留原始历史样本。
pub async fn clear_modified_history(
    client: &ClientHandle,
    node_id: impl Into<NodeRef>,
    start_time: SystemTime,
    end_time: SystemTime,
) -> Result<HistoryUpdateOutcome, HistoryUpdateError> {
    let node_id = node_id.into().to_ua_node_id();
    let details = DeleteRawModifiedDetails {
        node_id,
        is_delete_modified: true,
        start_time: system_time_to_datetime(start_time),
        end_time: system_time_to_datetime(end_time),
    };
    request_history_update(
        client,
        HistoryUpdateAction::DeleteRawModifiedDetails(details),
    )
    .await
}

/// 通过 `HistoryUpdate` 的 `deleteRawModified` 删除源时间闭区间 `[start_time, end_time]` 内的原始历史。
pub async fn delete_raw_modified_history(
    client: &ClientHandle,
    node_id: impl Into<NodeRef>,
    start_time: SystemTime,
    end_time: SystemTime,
) -> Result<HistoryUpdateOutcome, HistoryUpdateError> {
    let node_id = node_id.into().to_ua_node_id();
    let details = DeleteRawModifiedDetails {
        node_id,
        is_delete_modified: false,
        start_time: system_time_to_datetime(start_time),
        end_time: system_time_to_datetime(end_time),
    };
    request_history_update(
        client,
        HistoryUpdateAction::DeleteRawModifiedDetails(details),
    )
    .await
}

async fn request_history_update(
    client: &ClientHandle,
    action: HistoryUpdateAction,
) -> Result<HistoryUpdateOutcome, HistoryUpdateError> {
    let results = client
        .session()
        .history_update(&[action])
        .await
        .map_err(|error| HistoryUpdateError::Protocol {
            message: format!("{error}"),
        })?;
    let Some(result) = results.into_iter().next() else {
        return Err(HistoryUpdateError::Protocol {
            message: "HistoryUpdate 响应中没有结果".to_owned(),
        });
    };
    if result.status_code.is_bad() {
        return Err(HistoryUpdateError::Rejected {
            status_code: result.status_code.bits(),
            status_name: format!("{:?}", result.status_code),
        });
    }
    Ok(HistoryUpdateOutcome {
        status: result.status_code,
        operation_results: result.operation_results.unwrap_or_default(),
    })
}
