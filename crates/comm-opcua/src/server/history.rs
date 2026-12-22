//! 服务端历史数据：内存环形缓冲 + 可选 SQLite 持久化 + 原生 `UA_HistoryDatabase` 回调。
//!
//! 回调运行在 open62541 服务线程，只做内存读写，不跨线程 await，也不访问网络或磁盘。
//! 配置 `sqlite_path` 时，写路径通过有界队列交给后台线程批量落盘，启动时从 SQLite
//! 恢复每个点位最近的样本；未配置时保持纯内存。

use crate::authorization::Authorization;
use anyhow::{Context, Result};
use comm_core::{PointQuality, PointState, PointValue};
use comm_points::EventFieldValue;
use open62541::{DataType as _, Server, ua};
use open62541_sys::{
    UA_Array_delete, UA_Array_new, UA_ContentFilterElement, UA_DataValue, UA_DeleteEventDetails,
    UA_DeleteRawModifiedDetails, UA_EMPTY_ARRAY_SENTINEL, UA_ElementOperand, UA_EventFilter,
    UA_ExtensionObject, UA_ExtensionObjectEncoding, UA_FilterOperator, UA_HistoryData,
    UA_HistoryDatabase, UA_HistoryEvent, UA_HistoryEventFieldList, UA_HistoryModifiedData,
    UA_HistoryReadResponse, UA_HistoryReadResult, UA_HistoryReadValueId, UA_HistoryUpdateResult,
    UA_LiteralOperand, UA_LocalizedText, UA_ModificationInfo, UA_NS0ID_AGGREGATEFUNCTION_AVERAGE,
    UA_NS0ID_AGGREGATEFUNCTION_COUNT, UA_NS0ID_AGGREGATEFUNCTION_MAXIMUM,
    UA_NS0ID_AGGREGATEFUNCTION_MINIMUM, UA_NS0ID_AGGREGATEFUNCTION_TIMEAVERAGE,
    UA_ReadAtTimeDetails, UA_ReadEventDetails, UA_ReadProcessedDetails, UA_ReadRawModifiedDetails,
    UA_RequestHeader, UA_Server, UA_SimpleAttributeOperand, UA_String, UA_TYPES, UA_TYPES_BOOLEAN,
    UA_TYPES_DATAVALUE, UA_TYPES_DOUBLE, UA_TYPES_ELEMENTOPERAND, UA_TYPES_FLOAT,
    UA_TYPES_HISTORYEVENTFIELDLIST, UA_TYPES_INT32, UA_TYPES_INT64, UA_TYPES_LITERALOPERAND,
    UA_TYPES_LOCALIZEDTEXT, UA_TYPES_MODIFICATIONINFO, UA_TYPES_SIMPLEATTRIBUTEOPERAND,
    UA_TYPES_STATUSCODE, UA_TYPES_STRING, UA_TYPES_UINT16, UA_TYPES_UINT32, UA_TYPES_VARIANT,
    UA_TimestampsToReturn, UA_UpdateDataDetails,
};
use rusqlite::{Connection, params};
use std::{
    cmp::Ordering,
    collections::{BTreeMap, HashMap, HashSet, VecDeque},
    ffi::c_void,
    fmt, fs,
    path::{Path, PathBuf},
    ptr,
    sync::{Arc, Condvar, Mutex, RwLock},
    thread::{self, JoinHandle},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

/// 跨代共享的历史存储槽：热重载换入新 store 后，已安装的回调与数据源立刻看到新值。
pub(crate) type HistorySlot = Arc<RwLock<Arc<HistoryStore>>>;

/// 读取槽位里当前的 `HistoryStore`（克隆一份 Arc，调用期间不受换槽影响）。
pub(crate) fn current_store(slot: &HistorySlot) -> Arc<HistoryStore> {
    Arc::clone(&slot.read().unwrap_or_else(|err| err.into_inner()))
}

/// 历史数据库回调的上下文：存储槽 + 是否需要会话权限校验。
struct HistoryContext {
    store: HistorySlot,
    require_auth: bool,
}

/// 每个点位保留的样本数；与 TUI 事件队列一样，用固定上限防止长期运行吃满内存。
#[cfg(test)]
pub(crate) const DEFAULT_HISTORY_CAPACITY: usize = comm_points::DEFAULT_HISTORY_CAPACITY;
/// 单次 HistoryRead 最多返回的样本数；客户端传 0 时也按这个上限截断。
pub(crate) const MAX_VALUES_PER_READ: usize = 1000;
/// SQLite 写队列长度；磁盘慢时丢最旧样本，绝不阻塞采集/服务线程。
const HISTORY_QUEUE_CAPACITY: usize = 4096;
/// 每写入这么多条，清理一次超出容量/保留时长的行。
const PRUNE_INTERVAL: usize = 128;
/// 单次 SQLite 事务最多写入的样本数。
const HISTORY_BATCH_SIZE: usize = 64;

#[derive(Debug, Clone)]
pub(crate) struct HistoryPointConfig {
    pub(crate) id: String,
    pub(crate) data_type: comm_points::PointDataType,
    pub(crate) sample_interval_ms: Option<u64>,
    pub(crate) deadband: Option<f64>,
}

#[derive(Debug, Clone, Copy)]
pub(crate) enum AggregateKind {
    Average,
    Minimum,
    Maximum,
    TimeAverage,
    Count,
}

const INFO_TYPE_DATAVALUE: u32 = 0x0000_0400;
const HISTORIAN_CALCULATED: u32 = 0x0000_0001;
const HISTORIAN_INTERPOLATED: u32 = 0x0000_0002;

#[derive(Debug, Clone, Copy)]
struct AggregateConfig {
    treat_uncertain_as_bad: bool,
    percent_data_bad: u8,
    percent_data_good: u8,
    use_sloped_extrapolation: bool,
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
    fn from_details(details: &UA_ReadProcessedDetails) -> Self {
        let config = &details.aggregateConfiguration;
        if config.useServerCapabilitiesDefaults {
            Self::default()
        } else {
            Self {
                treat_uncertain_as_bad: config.treatUncertainAsBad,
                percent_data_bad: config.percentDataBad,
                percent_data_good: config.percentDataGood,
                use_sloped_extrapolation: config.useSlopedExtrapolation,
            }
        }
    }

    fn usable(self, quality: PointQuality) -> bool {
        quality == PointQuality::Good
            || (!self.treat_uncertain_as_bad && quality == PointQuality::Uncertain)
    }

    /// 按桶内数据持续时间计算质量百分比。
    fn quality(self, usable_ns: i128, bad_ns: i128, total_ns: i128) -> PointQuality {
        if total_ns <= 0 {
            return PointQuality::Good;
        }
        let bad_percent = bad_ns.saturating_mul(100) / total_ns;
        let good_percent = usable_ns.saturating_mul(100) / total_ns;
        if bad_percent >= i128::from(self.percent_data_bad) {
            return PointQuality::Bad;
        }
        if good_percent >= i128::from(self.percent_data_good) {
            PointQuality::Good
        } else {
            PointQuality::Uncertain
        }
    }
}

#[derive(Debug, Clone)]
pub(crate) struct HistorySample {
    pub(crate) timestamp_ns: i128,
    pub(crate) value: PointValue,
    pub(crate) quality: PointQuality,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum HistoryUpdateType {
    Insert,
    Replace,
    Update,
    Delete,
}

#[derive(Debug, Clone)]
struct HistoryModification {
    time_ns: i128,
    update_type: HistoryUpdateType,
    user_name: String,
}

#[derive(Debug, Default)]
pub(crate) struct HistoryPage {
    pub(crate) samples: Vec<HistorySample>,
    pub(crate) next_offset: Option<usize>,
    /// 聚合分页首次计算出的有效起止时间；continuation point 用它固定桶边界。
    pub(crate) anchor: Option<(i128, i128)>,
}

#[derive(Debug)]
struct StoredSample {
    point_id: String,
    timestamp_ns: i128,
    value: PointValue,
    quality: PointQuality,
    modification: Option<HistoryModification>,
}

#[derive(Debug, Clone)]
struct StoredEvent {
    source: String,
    source_name: String,
    /// 实际 EventType NodeId；空值表示旧库，读取时回退 BaseEventType。
    event_type: String,
    timestamp_ns: i128,
    receive_time_ns: i128,
    severity: u16,
    message: String,
    extra_fields: BTreeMap<String, EventFieldValue>,
}

/// SQLite 后台线程要执行的变更；与内存更新保持同一顺序。
enum HistoryCommand {
    Sample(StoredSample),
    /// 先删除同时间戳的旧行再插入，用于 Replace / Update。
    Upsert(StoredSample),
    Event(StoredEvent),
    Delete {
        point_id: String,
        start_ns: i128,
        end_ns: i128,
    },
    /// 只清除修改元信息，保留 raw 样本。
    DeleteModifications {
        point_id: String,
        start_ns: i128,
        end_ns: i128,
    },
    /// 按 ReceiveTime（即 EventId 的编码来源）删除事件。
    DeleteEvents {
        source: String,
        receive_times_ns: Vec<i128>,
    },
}

/// 有界写队列。与 mpsc 的 `try_send` 不同，满时淘汰最旧样本，保留最新趋势。
struct HistoryQueue {
    capacity: usize,
    state: Mutex<HistoryQueueState>,
    ready: Condvar,
}

struct HistoryQueueState {
    commands: VecDeque<HistoryCommand>,
    closed: bool,
    dropped: u64,
}

impl HistoryQueue {
    fn new(capacity: usize) -> Self {
        Self {
            capacity: capacity.max(1),
            state: Mutex::new(HistoryQueueState {
                commands: VecDeque::new(),
                closed: false,
                dropped: 0,
            }),
            ready: Condvar::new(),
        }
    }

    /// 返回累计丢弃数（本次发生了淘汰时）；队列已关闭时返回 `None`。
    fn push(&self, command: HistoryCommand) -> Option<u64> {
        let mut state = self.state.lock().unwrap_or_else(|err| err.into_inner());
        if state.closed {
            return None;
        }
        let dropped = if state.commands.len() >= self.capacity {
            state.commands.pop_front();
            state.dropped += 1;
            Some(state.dropped)
        } else {
            None
        };
        state.commands.push_back(command);
        drop(state);
        self.ready.notify_one();
        dropped
    }

    fn pop(&self) -> Option<HistoryCommand> {
        let mut state = self.state.lock().unwrap_or_else(|err| err.into_inner());
        loop {
            if let Some(command) = state.commands.pop_front() {
                return Some(command);
            }
            if state.closed {
                return None;
            }
            state = self
                .ready
                .wait(state)
                .unwrap_or_else(|err| err.into_inner());
        }
    }

    fn try_pop(&self) -> Option<HistoryCommand> {
        self.state
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .commands
            .pop_front()
    }

    fn close(&self) {
        let mut state = self.state.lock().unwrap_or_else(|err| err.into_inner());
        state.closed = true;
        drop(state);
        self.ready.notify_all();
    }

    #[cfg(test)]
    fn len(&self) -> usize {
        self.state
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .commands
            .len()
    }

    #[cfg(test)]
    fn dropped(&self) -> u64 {
        self.state
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .dropped
    }
}

/// SQLite 后台写线程句柄；Drop 时关闭队列并等待线程收尾。
struct HistoryWriter {
    queue: Arc<HistoryQueue>,
    handle: Option<JoinHandle<()>>,
}

impl fmt::Debug for HistoryWriter {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("HistoryWriter")
            .finish_non_exhaustive()
    }
}

impl HistoryWriter {
    fn spawn(connection: Connection, capacity: usize, retention_ns: Option<i128>) -> Result<Self> {
        let queue = Arc::new(HistoryQueue::new(HISTORY_QUEUE_CAPACITY));
        let writer_queue = Arc::clone(&queue);
        let handle = thread::Builder::new()
            .name("history-sqlite".to_owned())
            .spawn(move || writer_loop(writer_queue, connection, capacity, retention_ns))
            .context("启动 History SQLite 写线程失败")?;
        Ok(Self {
            queue,
            handle: Some(handle),
        })
    }

    fn send(&self, sample: StoredSample) {
        self.send_command(HistoryCommand::Sample(sample));
    }

    fn send_upsert(&self, sample: StoredSample) {
        self.send_command(HistoryCommand::Upsert(sample));
    }

    fn send_event(&self, event: StoredEvent) {
        self.send_command(HistoryCommand::Event(event));
    }

    fn send_delete(&self, point_id: &str, start_ns: i128, end_ns: i128) {
        self.send_command(HistoryCommand::Delete {
            point_id: point_id.to_owned(),
            start_ns,
            end_ns,
        });
    }

    fn send_delete_modifications(&self, point_id: &str, start_ns: i128, end_ns: i128) {
        self.send_command(HistoryCommand::DeleteModifications {
            point_id: point_id.to_owned(),
            start_ns,
            end_ns,
        });
    }

    fn send_delete_events(&self, source: &str, receive_times_ns: Vec<i128>) {
        self.send_command(HistoryCommand::DeleteEvents {
            source: source.to_owned(),
            receive_times_ns,
        });
    }

    fn send_command(&self, command: HistoryCommand) {
        if let Some(dropped) = self.queue.push(command)
            && (dropped == 1 || dropped.is_multiple_of(1000))
        {
            comm_core::log_err!("[History] SQLite 队列满，已丢弃最旧变更，累计 {dropped} 条");
        }
    }
}

impl Drop for HistoryWriter {
    fn drop(&mut self) {
        // 先关闭队列，writer_loop 排空后退出；再 join 等最后一次清理完成。
        self.queue.close();
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

#[derive(Debug, Clone)]
struct HistoryEventRecord {
    source: String,
    /// 事件源对象的 display name；旧库为空时回退到 source ID。
    source_name: String,
    /// 触发事件的实际 EventType NodeId 文本；旧库为空时回退 BaseEventType。
    event_type: String,
    /// 事件发生时间（触发点位的源时间戳）。
    time_ns: i128,
    /// 服务端记录事件的时间；旧库为 0 时回退到 time_ns。
    receive_time_ns: i128,
    severity: u16,
    message: String,
    /// 自定义 EventType 字段的触发值；标准 BaseEventType 事件为空。
    extra_fields: BTreeMap<String, EventFieldValue>,
}

impl HistoryEventRecord {
    fn effective_source_name(&self) -> &str {
        if self.source_name.is_empty() {
            &self.source
        } else {
            &self.source_name
        }
    }

    fn effective_receive_time_ns(&self) -> i128 {
        if self.receive_time_ns == 0 {
            self.time_ns
        } else {
            self.receive_time_ns
        }
    }
}

#[derive(Debug)]
struct HistoryEventPage {
    events: Vec<HistoryEventRecord>,
    next_offset: Option<usize>,
}

/// `whereClause` 的受支持子集：标量比较、布尔/数组等值、字符串 Like、
/// 数值 Between、多值 InList，以及基于 ElementOperand 的 AND / OR / NOT 组合。
///
/// 保留元素 DAG 原地求值，并对同一条记录按元素索引记忆化，不把 ElementOperand
/// 展开成表达式树；多个操作数指向同一后续元素时，求值次数仍与元素数线性相关。
#[derive(Debug)]
struct EventWhereClause {
    nodes: Vec<FilterNode>,
    /// 兼容旧调用方：全部元素都是独立比较且没有逻辑操作时按 AND 合并。
    legacy_and: bool,
}

impl EventWhereClause {
    fn matches(&self, record: &HistoryEventRecord) -> bool {
        if self.nodes.is_empty() {
            return true;
        }
        // 0 = 未求值，1 = false，2 = true；元素数在解析阶段受 MAX_FILTER_ELEMENTS 限制。
        let mut memo = vec![0u8; self.nodes.len()];
        if self.legacy_and {
            return (0..self.nodes.len()).all(|index| self.eval(index, record, &mut memo));
        }
        self.eval(0, record, &mut memo)
    }

    fn eval(&self, index: usize, record: &HistoryEventRecord, memo: &mut [u8]) -> bool {
        match memo[index] {
            1 => return false,
            2 => return true,
            _ => {}
        }
        let value = match &self.nodes[index] {
            FilterNode::Compare(clause) => clause.matches(record),
            FilterNode::And(left, right) => {
                self.eval_operand(left, record, memo) && self.eval_operand(right, record, memo)
            }
            FilterNode::Or(left, right) => {
                self.eval_operand(left, record, memo) || self.eval_operand(right, record, memo)
            }
            FilterNode::Not(inner) => !self.eval_operand(inner, record, memo),
        };
        memo[index] = if value { 2 } else { 1 };
        value
    }

    fn eval_operand(
        &self,
        operand: &FilterOperandNode,
        record: &HistoryEventRecord,
        memo: &mut [u8],
    ) -> bool {
        match operand {
            FilterOperandNode::Element(index) => self.eval(*index, record, memo),
            FilterOperandNode::Bool(value) => *value,
            FilterOperandNode::BoolField(field) => matches!(
                record.extra_fields.get(field),
                Some(EventFieldValue::Boolean(true))
            ),
        }
    }
}

/// 解析后的 ContentFilter 元素；ElementOperand 只允许前向引用后续元素。
#[derive(Debug, Clone)]
enum FilterNode {
    Compare(EventFilterClause),
    And(FilterOperandNode, FilterOperandNode),
    Or(FilterOperandNode, FilterOperandNode),
    Not(FilterOperandNode),
}

impl FilterNode {
    /// 该节点直接引用的后续元素索引（非 ElementOperand 操作数忽略）。
    fn element_targets(&self) -> [Option<usize>; 2] {
        let target = |operand: &FilterOperandNode| match operand {
            FilterOperandNode::Element(index) => Some(*index),
            FilterOperandNode::Bool(_) | FilterOperandNode::BoolField(_) => None,
        };
        match self {
            Self::Compare(_) => [None, None],
            Self::And(left, right) | Self::Or(left, right) => [target(left), target(right)],
            Self::Not(inner) => [target(inner), None],
        }
    }
}

#[derive(Debug, Clone)]
enum FilterOperandNode {
    Element(usize),
    Bool(bool),
    BoolField(String),
}

#[derive(Debug, Clone)]
struct EventFilterClause {
    field: String,
    operator: EventFilterOp,
    value: EventFilterValue,
}

impl EventFilterClause {
    fn matches(&self, record: &HistoryEventRecord) -> bool {
        match &self.value {
            EventFilterValue::Range(min, max) => {
                let Some(actual) = event_numeric_field(record, &self.field) else {
                    return false;
                };
                compare_numbers(actual, EventFilterOp::GreaterThanOrEqual, *min)
                    && compare_numbers(actual, EventFilterOp::LessThanOrEqual, *max)
            }
            EventFilterValue::List(candidates) => candidates
                .iter()
                .any(|candidate| event_field_equals(record, &self.field, candidate)),
            _ => self.matches_scalar(record),
        }
    }

    fn matches_scalar(&self, record: &HistoryEventRecord) -> bool {
        match (self.field.as_str(), &self.value) {
            ("Severity", EventFilterValue::Number(expected)) => compare_numbers(
                EventNumber::Integer(i128::from(record.severity)),
                self.operator,
                *expected,
            ),
            ("SourceName", EventFilterValue::Text(expected)) => {
                self.operator == EventFilterOp::Equal && record.effective_source_name() == *expected
            }
            ("Message", EventFilterValue::Text(expected)) => {
                self.operator == EventFilterOp::Equal && record.message == *expected
            }
            ("SourceName", EventFilterValue::Like(pattern)) => {
                pattern.matches(record.effective_source_name())
            }
            ("Message", EventFilterValue::Like(pattern)) => pattern.matches(&record.message),
            (field, EventFilterValue::Number(expected)) => {
                let Some(actual) = event_numeric_field(record, field) else {
                    return false;
                };
                compare_numbers(actual, self.operator, *expected)
            }
            (field, EventFilterValue::Text(expected)) => {
                self.operator == EventFilterOp::Equal
                    && matches!(
                        record.extra_fields.get(field),
                        Some(EventFieldValue::String(actual)) if actual == expected
                    )
            }
            (field, EventFilterValue::Like(pattern)) => matches!(
                record.extra_fields.get(field),
                Some(EventFieldValue::String(actual)) if pattern.matches(actual)
            ),
            (field, EventFilterValue::Boolean(expected)) => {
                self.operator == EventFilterOp::Equal
                    && matches!(
                        record.extra_fields.get(field),
                        Some(EventFieldValue::Boolean(actual)) if actual == expected
                    )
            }
            (field, EventFilterValue::DoubleArray(expected)) => {
                self.operator == EventFilterOp::Equal
                    && matches!(
                        record.extra_fields.get(field),
                        Some(EventFieldValue::DoubleArray(actual))
                            if actual.len() == expected.len() && actual == expected
                    )
            }
            (field, EventFilterValue::Int32Array(expected)) => {
                self.operator == EventFilterOp::Equal
                    && matches!(
                        record.extra_fields.get(field),
                        Some(EventFieldValue::Int32Array(actual)) if actual == expected
                    )
            }
            _ => false,
        }
    }
}

fn event_numeric_field(record: &HistoryEventRecord, field: &str) -> Option<EventNumber> {
    if field == "Severity" {
        return Some(EventNumber::Integer(i128::from(record.severity)));
    }
    match record.extra_fields.get(field) {
        Some(EventFieldValue::Int32(value)) => Some(EventNumber::Integer(i128::from(*value))),
        Some(EventFieldValue::Int64(value)) => Some(EventNumber::Integer(i128::from(*value))),
        Some(EventFieldValue::Double(value)) => Some(EventNumber::Float(*value)),
        _ => None,
    }
}

fn event_field_equals(
    record: &HistoryEventRecord,
    field: &str,
    expected: &EventFilterValue,
) -> bool {
    match (field, expected) {
        ("Severity", EventFilterValue::Number(expected)) => compare_numbers(
            EventNumber::Integer(i128::from(record.severity)),
            EventFilterOp::Equal,
            *expected,
        ),
        ("SourceName", EventFilterValue::Text(expected)) => {
            record.effective_source_name() == *expected
        }
        ("Message", EventFilterValue::Text(expected)) => record.message == *expected,
        (field, EventFilterValue::Number(expected)) => event_numeric_field(record, field)
            .is_some_and(|actual| compare_numbers(actual, EventFilterOp::Equal, *expected)),
        (field, EventFilterValue::Text(expected)) => matches!(
            record.extra_fields.get(field),
            Some(EventFieldValue::String(actual)) if actual == expected
        ),
        (field, EventFilterValue::Boolean(expected)) => matches!(
            record.extra_fields.get(field),
            Some(EventFieldValue::Boolean(actual)) if actual == expected
        ),
        (field, EventFilterValue::DoubleArray(expected)) => matches!(
            record.extra_fields.get(field),
            Some(EventFieldValue::DoubleArray(actual))
                if actual.len() == expected.len() && actual == expected
        ),
        (field, EventFilterValue::Int32Array(expected)) => matches!(
            record.extra_fields.get(field),
            Some(EventFieldValue::Int32Array(actual)) if actual == expected
        ),
        _ => false,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum EventFilterOp {
    Equal,
    GreaterThan,
    GreaterThanOrEqual,
    LessThan,
    LessThanOrEqual,
    Like,
    Between,
    InList,
}

#[derive(Debug, Clone)]
enum EventFilterValue {
    Number(EventNumber),
    Text(String),
    Like(LikePattern),
    Boolean(bool),
    DoubleArray(Vec<f64>),
    Int32Array(Vec<i32>),
    /// Between 的闭区间上下界（[min, max]）。
    Range(EventNumber, EventNumber),
    /// InList 的候选值列表。
    List(Vec<EventFilterValue>),
}

/// 过滤器的数值：整数保留精确值，只有混入 Float/Double 时才提升为 f64。
#[derive(Debug, Clone, Copy)]
enum EventNumber {
    Integer(i128),
    Float(f64),
}

impl EventNumber {
    fn as_f64(self) -> f64 {
        match self {
            Self::Integer(value) => value as f64,
            Self::Float(value) => value,
        }
    }
}

/// OPC UA `Like` 通配符模式：`%` 任意长度、`_` 单字符、`\` 转义、
/// `[abc]` / `[a-z]` / `[^...]` 字符列表；大小写敏感。
#[derive(Debug, Clone)]
struct LikePattern {
    tokens: Vec<LikeToken>,
}

#[derive(Debug, Clone)]
enum LikeToken {
    AnySequence,
    AnyChar,
    Literal(char),
    Class {
        negated: bool,
        items: Vec<LikeClassItem>,
    },
}

#[derive(Debug, Clone)]
enum LikeClassItem {
    Char(char),
    Range(char, char),
}

impl LikePattern {
    fn parse(pattern: &str) -> Option<Self> {
        let mut chars = pattern.chars();
        let mut tokens = Vec::new();
        while let Some(ch) = chars.next() {
            match ch {
                '%' => tokens.push(LikeToken::AnySequence),
                '_' => tokens.push(LikeToken::AnyChar),
                '\\' => {
                    let escaped = chars.next().unwrap_or('\\');
                    tokens.push(LikeToken::Literal(escaped));
                }
                '[' => {
                    let mut negated = false;
                    let mut raw: Vec<(char, bool)> = Vec::new();
                    let mut closed = false;
                    while let Some(ch) = chars.next() {
                        match ch {
                            '\\' => {
                                let escaped = chars.next()?;
                                raw.push((escaped, true));
                            }
                            ']' if !raw.is_empty() => {
                                closed = true;
                                break;
                            }
                            '^' if raw.is_empty() && !negated => negated = true,
                            ch => raw.push((ch, false)),
                        }
                    }
                    if !closed || raw.is_empty() {
                        return None;
                    }
                    let mut items = Vec::new();
                    let mut index = 0;
                    while index < raw.len() {
                        if index + 2 < raw.len() && raw[index + 1] == ('-', false) {
                            let start = raw[index].0;
                            let end = raw[index + 2].0;
                            if start > end {
                                return None;
                            }
                            items.push(LikeClassItem::Range(start, end));
                            index += 3;
                        } else {
                            items.push(LikeClassItem::Char(raw[index].0));
                            index += 1;
                        }
                    }
                    if items.is_empty() {
                        return None;
                    }
                    tokens.push(LikeToken::Class { negated, items });
                }
                ch => tokens.push(LikeToken::Literal(ch)),
            }
        }
        Some(Self { tokens })
    }

    fn matches(&self, text: &str) -> bool {
        let chars: Vec<char> = text.chars().collect();
        let token_count = self.tokens.len();
        let char_count = chars.len();
        let mut matched = vec![vec![false; char_count + 1]; token_count + 1];
        matched[0][0] = true;
        for (token_index, token) in self.tokens.iter().enumerate() {
            match token {
                LikeToken::AnySequence => {
                    let (done, rest) = matched.split_at_mut(token_index + 1);
                    let current = &done[token_index];
                    let next = &mut rest[0];
                    let mut seen = false;
                    for (out, hit) in next.iter_mut().zip(current.iter()) {
                        seen |= *hit;
                        *out = seen;
                    }
                }
                LikeToken::AnyChar => {
                    for char_index in 0..char_count {
                        if matched[token_index][char_index] {
                            matched[token_index + 1][char_index + 1] = true;
                        }
                    }
                }
                LikeToken::Literal(expected) => {
                    for char_index in 0..char_count {
                        if matched[token_index][char_index] && chars[char_index] == *expected {
                            matched[token_index + 1][char_index + 1] = true;
                        }
                    }
                }
                LikeToken::Class { negated, items } => {
                    for char_index in 0..char_count {
                        if !matched[token_index][char_index] {
                            continue;
                        }
                        let contains = items.iter().any(|item| match item {
                            LikeClassItem::Char(expected) => chars[char_index] == *expected,
                            LikeClassItem::Range(start, end) => {
                                chars[char_index] >= *start && chars[char_index] <= *end
                            }
                        });
                        if contains != *negated {
                            matched[token_index + 1][char_index + 1] = true;
                        }
                    }
                }
            }
        }
        matched[token_count][char_count]
    }
}

/// 数值比较：同为整数时按 i128 精确比较；混合类型按 OPC UA 数值提升规则转为 f64。
fn compare_numbers(actual: EventNumber, operator: EventFilterOp, expected: EventNumber) -> bool {
    let ordering = match (actual, expected) {
        (EventNumber::Integer(left), EventNumber::Integer(right)) => left.partial_cmp(&right),
        (left, right) => left.as_f64().partial_cmp(&right.as_f64()),
    };
    matches!(
        (operator, ordering),
        (EventFilterOp::Equal, Some(Ordering::Equal))
            | (EventFilterOp::GreaterThan, Some(Ordering::Greater))
            | (
                EventFilterOp::GreaterThanOrEqual,
                Some(Ordering::Greater | Ordering::Equal)
            )
            | (EventFilterOp::LessThan, Some(Ordering::Less))
            | (
                EventFilterOp::LessThanOrEqual,
                Some(Ordering::Less | Ordering::Equal)
            )
    )
}

fn point_value_matches_data_type(
    value: &PointValue,
    data_type: comm_points::PointDataType,
) -> bool {
    use comm_points::PointDataType as T;
    matches!(
        (data_type, value),
        (T::Boolean, PointValue::Boolean(_))
            | (T::Int32 | T::Enum, PointValue::Int32(_))
            | (T::Int64, PointValue::Int64(_))
            | (T::Double, PointValue::Double(_))
            | (T::String, PointValue::String(_))
            | (T::DoubleArray, PointValue::DoubleArray(_))
            | (T::Int32Array, PointValue::Int32Array(_))
    )
}

/// 所有 Server 实例共享的历史缓冲。键是点位配置里的 `point.id`，与 NodeId 字符串一致。
#[derive(Debug)]
pub(crate) struct HistoryStore {
    enabled: bool,
    capacity: usize,
    retention_ns: Option<i128>,
    sample_interval_ns: Option<i128>,
    point_sample_intervals: HashMap<String, i128>,
    point_deadbands: HashMap<String, f64>,
    enabled_points: Option<HashSet<String>>,
    point_data_types: Option<HashMap<String, comm_points::PointDataType>>,
    points: Mutex<HashMap<String, VecDeque<HistorySample>>>,
    modifications: Mutex<HashMap<(String, i128), HistoryModification>>,
    /// 事件按时间有序存放；容量按事件源（source）独立计数，单源风暴不会挤掉其他源。
    events: Mutex<VecDeque<HistoryEventRecord>>,
    writer: Option<HistoryWriter>,
}

/// 按事件源各自保留最近 `capacity` 条，删除各源中较旧的多余记录。
fn trim_events(events: &mut VecDeque<HistoryEventRecord>, capacity: usize) {
    // 总量不超过单源配额时任何源都不可能超限，避免常见路径逐次扫描。
    if events.len() <= capacity {
        return;
    }
    let mut kept: HashMap<&str, usize> = HashMap::new();
    let mut keep = vec![false; events.len()];
    for (index, event) in events.iter().enumerate().rev() {
        let count = kept.entry(event.source.as_str()).or_default();
        if *count < capacity {
            *count += 1;
            keep[index] = true;
        }
    }
    if keep.iter().all(|keep| *keep) {
        return;
    }
    let mut index = 0;
    events.retain(|_| {
        let keep_current = keep[index];
        index += 1;
        keep_current
    });
}

impl HistoryStore {
    #[cfg(test)]
    pub(crate) fn new(capacity: usize) -> Self {
        Self::with_retention(capacity, None)
    }

    #[cfg(test)]
    pub(crate) fn with_retention(capacity: usize, retention: Option<Duration>) -> Self {
        Self {
            enabled: true,
            capacity: capacity.max(1),
            retention_ns: retention
                .map(|duration| i128::try_from(duration.as_nanos()).unwrap_or(i128::MAX)),
            sample_interval_ns: None,
            point_sample_intervals: HashMap::new(),
            point_deadbands: HashMap::new(),
            enabled_points: None,
            point_data_types: None,
            points: Mutex::new(HashMap::new()),
            modifications: Mutex::new(HashMap::new()),
            events: Mutex::new(VecDeque::new()),
            writer: None,
        }
    }

    pub(crate) fn from_config<I>(
        config: &comm_points::HistoryConfig,
        enabled_points: I,
        base_dir: &Path,
    ) -> Result<Self>
    where
        I: IntoIterator<Item = HistoryPointConfig>,
    {
        let capacity = config.capacity.max(1);
        let retention_ns = config
            .retention_secs
            .map(|seconds| i128::from(seconds).saturating_mul(1_000_000_000));
        let sample_interval_ns = config
            .sample_interval_ms
            .map(|millis| i128::from(millis).saturating_mul(1_000_000));
        let point_configs = enabled_points.into_iter().collect::<Vec<_>>();
        let point_sample_intervals = point_configs
            .iter()
            .filter_map(|point| {
                point.sample_interval_ms.map(|millis| {
                    (
                        point.id.clone(),
                        i128::from(millis).saturating_mul(1_000_000),
                    )
                })
            })
            .collect();
        let point_deadbands = point_configs
            .iter()
            .filter_map(|point| point.deadband.map(|deadband| (point.id.clone(), deadband)))
            .collect();
        let enabled_points = Some(
            point_configs
                .iter()
                .map(|point| point.id.clone())
                .collect::<HashSet<_>>(),
        );
        let point_data_types = Some(
            point_configs
                .iter()
                .map(|point| (point.id.clone(), point.data_type))
                .collect::<HashMap<_, _>>(),
        );
        let mut points = HashMap::new();
        let mut modifications = HashMap::new();
        let mut events = VecDeque::new();
        let mut writer = None;

        if config.enabled
            && let Some(raw_path) = config
                .sqlite_path
                .as_deref()
                .map(str::trim)
                .filter(|path| !path.is_empty())
        {
            let path = resolve_history_path(base_dir, raw_path);
            if let Some(parent) = path
                .parent()
                .filter(|parent| !parent.as_os_str().is_empty())
            {
                fs::create_dir_all(parent)
                    .with_context(|| format!("创建 History 目录失败: {}", parent.display()))?;
            }
            let connection = Connection::open(&path)
                .with_context(|| format!("打开 History SQLite 失败: {}", path.display()))?;
            configure_connection(&connection)?;
            init_schema(&connection)?;
            (points, modifications) = load_samples(&connection, capacity, retention_ns)?;
            if let Some(enabled_points) = &enabled_points {
                points.retain(|point_id, _| enabled_points.contains(point_id));
                modifications.retain(|(point_id, _), _| enabled_points.contains(point_id));
            }
            events = load_events(&connection, capacity, retention_ns)?;
            writer = Some(HistoryWriter::spawn(connection, capacity, retention_ns)?);
        }

        Ok(Self {
            enabled: config.enabled,
            capacity,
            retention_ns,
            sample_interval_ns,
            point_sample_intervals,
            point_deadbands,
            enabled_points,
            point_data_types,
            points: Mutex::new(points),
            modifications: Mutex::new(modifications),
            events: Mutex::new(events),
            writer,
        })
    }

    /// 将旧存储中仍启用的内存数据合并到新存储，供配置热重载保留尚未落盘的数据。
    /// 新合并的样本/事件同时投递到新存储写队列，使 SQLite 路径切换后历史窗口
    /// 落盘到新库、重启不丢失；同路径重载因时间戳去重不会新增，故不产生重复写入。
    pub(crate) fn merge_from(&self, old: &Self) {
        if std::ptr::eq(self, old) || !self.enabled {
            return;
        }
        let cutoff_ns = self
            .retention_ns
            .map(|retention| unix_nanos(SystemTime::now()).saturating_sub(retention));

        // 先合并修改元信息，供下面持久化样本时携带修改类型/用户。
        {
            let old_modifications = old
                .modifications
                .lock()
                .unwrap_or_else(|err| err.into_inner());
            let mut modifications = self
                .modifications
                .lock()
                .unwrap_or_else(|err| err.into_inner());
            for ((point_id, timestamp_ns), modification) in old_modifications.iter() {
                if self.point_enabled(point_id) {
                    modifications
                        .entry((point_id.clone(), *timestamp_ns))
                        .or_insert_with(|| modification.clone());
                }
            }
        }

        let mut added_samples = Vec::new();
        {
            let old_points = old.points.lock().unwrap_or_else(|err| err.into_inner());
            let mut points = self.points.lock().unwrap_or_else(|err| err.into_inner());
            for (point_id, old_samples) in old_points.iter() {
                if !self.point_enabled(point_id) {
                    continue;
                }
                let target = points.entry(point_id.clone()).or_default();
                for sample in old_samples {
                    if cutoff_ns.is_some_and(|cutoff| sample.timestamp_ns < cutoff) {
                        continue;
                    }
                    if target
                        .iter()
                        .any(|existing| existing.timestamp_ns == sample.timestamp_ns)
                    {
                        continue;
                    }
                    target.push_back(sample.clone());
                    added_samples.push((point_id.clone(), sample.clone()));
                }
                target
                    .make_contiguous()
                    .sort_unstable_by_key(|sample| sample.timestamp_ns);
                while target.len() > self.capacity {
                    target.pop_front();
                }
            }
        }

        let mut added_events = Vec::new();
        {
            let old_events = old.events.lock().unwrap_or_else(|err| err.into_inner());
            let mut events = self.events.lock().unwrap_or_else(|err| err.into_inner());
            for event in old_events.iter() {
                if cutoff_ns.is_some_and(|cutoff| event.time_ns < cutoff) {
                    continue;
                }
                if events.iter().any(|existing| {
                    existing.source == event.source
                        && existing.receive_time_ns == event.receive_time_ns
                        && existing.time_ns == event.time_ns
                        && existing.severity == event.severity
                        && existing.message == event.message
                }) {
                    continue;
                }
                events.push_back(event.clone());
                added_events.push(event.clone());
            }
            events
                .make_contiguous()
                .sort_unstable_by_key(|event| (event.time_ns, event.receive_time_ns));
            trim_events(&mut events, self.capacity);
        }

        // 合并数据落盘到新库。样本统一用 Upsert（先删同时间戳旧行再插入），
        // 即使新库文件已存在该时间戳（如容量收缩重载）也不会产生重复行。
        if let Some(writer) = &self.writer {
            let modifications = self
                .modifications
                .lock()
                .unwrap_or_else(|err| err.into_inner());
            for (point_id, sample) in added_samples {
                let modification = modifications
                    .get(&(point_id.clone(), sample.timestamp_ns))
                    .cloned();
                writer.send_upsert(StoredSample {
                    point_id,
                    timestamp_ns: sample.timestamp_ns,
                    value: sample.value,
                    quality: sample.quality,
                    modification,
                });
            }
            for event in added_events {
                writer.send_event(StoredEvent {
                    source: event.source,
                    source_name: event.source_name,
                    event_type: event.event_type,
                    timestamp_ns: event.time_ns,
                    receive_time_ns: event.receive_time_ns,
                    severity: event.severity,
                    message: event.message,
                    extra_fields: event.extra_fields,
                });
            }
        }
    }

    pub(crate) fn enabled(&self) -> bool {
        self.enabled
    }

    fn effective_sample_interval(&self, point_id: &str) -> Option<i128> {
        self.point_sample_intervals
            .get(point_id)
            .copied()
            .or(self.sample_interval_ns)
    }

    pub(crate) fn point_enabled(&self, point_id: &str) -> bool {
        self.enabled
            && self
                .enabled_points
                .as_ref()
                .is_none_or(|points| points.contains(point_id))
    }

    pub(crate) fn record(&self, point_id: &str, state: &PointState) {
        if !self.point_enabled(point_id) {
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
        // 样本始终按时间戳有序（HistoryUpdate 可补录任意时间），用插入点前一条样本
        // 做采样间隔和死区判断，避免未来或乱序时间戳阻塞后续实时记录。
        let insert_at = samples.partition_point(|sample| sample.timestamp_ns <= timestamp_ns);
        let previous = samples
            .iter()
            .take(insert_at)
            .rev()
            .find(|sample| cutoff_ns.is_none_or(|cutoff| sample.timestamp_ns >= cutoff));

        if let Some(interval) = self.effective_sample_interval(point_id)
            && let Some(last) = previous
            && timestamp_ns.saturating_sub(last.timestamp_ns) < interval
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

        let mut evicted = Vec::new();
        if let Some(cutoff) = cutoff_ns {
            while samples
                .front()
                .is_some_and(|sample| sample.timestamp_ns < cutoff)
            {
                if let Some(sample) = samples.pop_front() {
                    evicted.push(sample.timestamp_ns);
                }
            }
        }
        if samples.len() == self.capacity
            && let Some(sample) = samples.pop_front()
        {
            evicted.push(sample.timestamp_ns);
        }
        let insert_at = samples.partition_point(|sample| sample.timestamp_ns <= timestamp_ns);
        samples.insert(
            insert_at,
            HistorySample {
                timestamp_ns,
                value: state.value.clone(),
                quality: state.quality,
            },
        );
        drop(points);

        let modification = HistoryModification {
            time_ns: unix_nanos(SystemTime::now()),
            update_type: HistoryUpdateType::Insert,
            user_name: String::new(),
        };
        {
            let mut modifications = self
                .modifications
                .lock()
                .unwrap_or_else(|err| err.into_inner());
            for timestamp in evicted {
                modifications.remove(&(point_id.to_owned(), timestamp));
            }
            modifications.insert((point_id.to_owned(), timestamp_ns), modification.clone());
        }

        if let Some(writer) = &self.writer {
            writer.send(StoredSample {
                point_id: point_id.to_owned(),
                timestamp_ns,
                value: state.value.clone(),
                quality: state.quality,
                modification: Some(modification),
            });
        }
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

    /// 应用一条历史更新。返回 OPC UA 状态码，供 HistoryUpdate 的逐条结果使用。
    ///
    /// 样本变更和修改类型/时间/用户都通过 `HistoryCommand` 投递给 SQLite 后台线程，
    /// 重启后 `readModified` 仍能恢复修改信息。
    fn apply_update(
        &self,
        point_id: &str,
        timestamp_ns: i128,
        value: PointValue,
        quality: PointQuality,
        update_type: HistoryUpdateType,
        user_name: &str,
    ) -> open62541_sys::UA_StatusCode {
        if !self.point_enabled(point_id) {
            return open62541_sys::UA_STATUSCODE_BADNODEIDUNKNOWN;
        }
        if let Some(data_type) = self
            .point_data_types
            .as_ref()
            .and_then(|types| types.get(point_id).copied())
            && !point_value_matches_data_type(&value, data_type)
        {
            return open62541_sys::UA_STATUSCODE_BADTYPEMISMATCH;
        }
        let cutoff_ns = self
            .retention_ns
            .map(|retention| unix_nanos(SystemTime::now()).saturating_sub(retention));
        if cutoff_ns.is_some_and(|cutoff| timestamp_ns < cutoff) {
            return open62541_sys::UA_STATUSCODE_BADINVALIDARGUMENT;
        }
        let stored_value = value.clone();

        let mut points = self.points.lock().unwrap_or_else(|err| err.into_inner());
        // 首次 HistoryUpdate 可能早于任何实时写入；点位已通过 point_enabled 校验，
        // 此时应创建空的环形缓冲，而不是返回 BadNodeIdUnknown。
        let samples = points.entry(point_id.to_owned()).or_default();
        let existing = samples
            .iter()
            .position(|sample| sample.timestamp_ns == timestamp_ns);
        let mut evicted = None;

        match update_type {
            HistoryUpdateType::Insert => {
                if existing.is_some() {
                    return open62541_sys::UA_STATUSCODE_BADENTRYEXISTS;
                }
                if samples.len() == self.capacity {
                    evicted = samples.pop_front().map(|sample| sample.timestamp_ns);
                }
                let index = samples.partition_point(|sample| sample.timestamp_ns < timestamp_ns);
                samples.insert(
                    index,
                    HistorySample {
                        timestamp_ns,
                        value,
                        quality,
                    },
                );
            }
            HistoryUpdateType::Replace | HistoryUpdateType::Update => {
                let Some(index) = existing else {
                    return open62541_sys::UA_STATUSCODE_BADNOENTRYEXISTS;
                };
                samples[index] = HistorySample {
                    timestamp_ns,
                    value,
                    quality,
                };
            }
            HistoryUpdateType::Delete => {
                let Some(index) = existing else {
                    return open62541_sys::UA_STATUSCODE_BADNOENTRYEXISTS;
                };
                samples.remove(index);
            }
        }

        let mut modifications = self
            .modifications
            .lock()
            .unwrap_or_else(|err| err.into_inner());
        let key = (point_id.to_owned(), timestamp_ns);
        if let Some(evicted) = evicted {
            modifications.remove(&(point_id.to_owned(), evicted));
        }
        let modification = if matches!(update_type, HistoryUpdateType::Delete) {
            modifications.remove(&key);
            None
        } else {
            let modification = HistoryModification {
                time_ns: unix_nanos(SystemTime::now()),
                update_type,
                user_name: user_name.to_owned(),
            };
            modifications.insert(key, modification.clone());
            Some(modification)
        };
        drop(modifications);
        drop(points);

        if let Some(writer) = &self.writer {
            let stored = StoredSample {
                point_id: point_id.to_owned(),
                timestamp_ns,
                value: stored_value,
                quality,
                modification,
            };
            match update_type {
                HistoryUpdateType::Insert => writer.send(stored),
                HistoryUpdateType::Replace | HistoryUpdateType::Update => {
                    writer.send_upsert(stored);
                }
                HistoryUpdateType::Delete => {
                    writer.send_delete(point_id, timestamp_ns, timestamp_ns);
                }
            }
        }
        open62541_sys::UA_STATUSCODE_GOOD
    }

    /// 删除指定时间范围内的 raw 样本及其修改记录（isDeleteModified=false）。
    fn delete_range(
        &self,
        point_id: &str,
        start_ns: i128,
        end_ns: i128,
    ) -> open62541_sys::UA_StatusCode {
        if !self.point_enabled(point_id) {
            return open62541_sys::UA_STATUSCODE_BADNODEIDUNKNOWN;
        }
        {
            let mut points = self.points.lock().unwrap_or_else(|err| err.into_inner());
            if let Some(samples) = points.get_mut(point_id) {
                samples.retain(|sample| {
                    sample.timestamp_ns < start_ns || sample.timestamp_ns > end_ns
                });
            }
        }

        let mut modifications = self
            .modifications
            .lock()
            .unwrap_or_else(|err| err.into_inner());
        modifications.retain(|(id, timestamp), _| {
            id != point_id || *timestamp < start_ns || *timestamp > end_ns
        });
        drop(modifications);
        if let Some(writer) = &self.writer {
            writer.send_delete(point_id, start_ns, end_ns);
        }
        open62541_sys::UA_STATUSCODE_GOOD
    }

    /// 删除修改历史：只清除修改元信息，raw 样本保持不变。
    fn delete_modified_range(
        &self,
        point_id: &str,
        start_ns: i128,
        end_ns: i128,
    ) -> open62541_sys::UA_StatusCode {
        if !self.point_enabled(point_id) {
            return open62541_sys::UA_STATUSCODE_BADNODEIDUNKNOWN;
        }

        let mut modifications = self
            .modifications
            .lock()
            .unwrap_or_else(|err| err.into_inner());
        modifications.retain(|(id, timestamp), _| {
            id != point_id || *timestamp < start_ns || *timestamp > end_ns
        });
        drop(modifications);
        if let Some(writer) = &self.writer {
            writer.send_delete_modifications(point_id, start_ns, end_ns);
        }
        open62541_sys::UA_STATUSCODE_GOOD
    }

    /// 按 EventId（记录时间的 16 字节大端编码）删除事件源的事件；返回实际删除的 EventId 集合。
    fn delete_events(&self, source: &str, receive_times_ns: &[i128]) -> HashSet<i128> {
        let wanted: HashSet<i128> = receive_times_ns.iter().copied().collect();
        let mut removed = HashSet::new();
        let mut events = self.events.lock().unwrap_or_else(|err| err.into_inner());
        events.retain(|event| {
            let event_id = event.effective_receive_time_ns();
            if event.source == source && wanted.contains(&event_id) {
                removed.insert(event_id);
                false
            } else {
                true
            }
        });
        drop(events);
        if !removed.is_empty()
            && let Some(writer) = &self.writer
        {
            writer.send_delete_events(source, removed.iter().copied().collect());
        }
        removed
    }

    fn modification(&self, point_id: &str, timestamp_ns: i128) -> Option<HistoryModification> {
        self.modifications
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .get(&(point_id.to_owned(), timestamp_ns))
            .cloned()
    }

    /// 记录一条内部事件；历史关闭时忽略。配置 SQLite 时通过写队列落盘。
    #[cfg(test)]
    pub(crate) fn record_event(
        &self,
        source: &str,
        source_name: &str,
        severity: u16,
        message: &str,
        time_ns: i128,
    ) {
        let base_event_type = ua::NodeId::ns0(open62541_sys::UA_NS0ID_BASEEVENTTYPE);
        self.record_event_with_fields(
            source,
            source_name,
            severity,
            message,
            time_ns,
            &base_event_type,
            BTreeMap::new(),
        );
    }

    /// 记录一条带自定义 EventType 字段值的事件；历史关闭时忽略。
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn record_event_with_fields(
        &self,
        source: &str,
        source_name: &str,
        severity: u16,
        message: &str,
        time_ns: i128,
        event_type: &ua::NodeId,
        extra_fields: BTreeMap<String, EventFieldValue>,
    ) {
        if !self.enabled {
            return;
        }
        let cutoff_ns = self
            .retention_ns
            .map(|retention| unix_nanos(SystemTime::now()).saturating_sub(retention));
        if cutoff_ns.is_some_and(|cutoff| time_ns < cutoff) {
            return;
        }
        let mut events = self.events.lock().unwrap_or_else(|err| err.into_inner());
        let record = HistoryEventRecord {
            source: source.to_owned(),
            source_name: source_name.to_owned(),
            event_type: event_type.to_string(),
            time_ns,
            receive_time_ns: unix_nanos(SystemTime::now()),
            severity,
            message: message.to_owned(),
            extra_fields,
        };
        // 事件 Time 取点位源时间戳，可能早于已记录事件（多点位监控同一轮触发）；
        // 按 (Time, ReceiveTime) 有序插入，保证 ReadEvent 与重启后的时间顺序一致。
        let insert_at = events.partition_point(|existing| {
            (existing.time_ns, existing.receive_time_ns) <= (record.time_ns, record.receive_time_ns)
        });
        events.insert(insert_at, record.clone());
        trim_events(&mut events, self.capacity);
        drop(events);
        if let Some(writer) = &self.writer {
            writer.send_event(StoredEvent {
                source: record.source,
                source_name: record.source_name,
                event_type: record.event_type,
                timestamp_ns: record.time_ns,
                receive_time_ns: record.receive_time_ns,
                severity: record.severity,
                message: record.message,
                extra_fields: record.extra_fields,
            });
        }
    }

    /// 读取一个事件源的事件，按 (Time, ReceiveTime) 升序分页。
    fn read_event_page(
        &self,
        source: &str,
        start_ns: i128,
        end_ns: i128,
        max: usize,
        offset: usize,
        where_clause: Option<&EventWhereClause>,
    ) -> HistoryEventPage {
        let limit = if max == 0 {
            MAX_VALUES_PER_READ
        } else {
            max.min(MAX_VALUES_PER_READ)
        };
        let cutoff_ns = self
            .retention_ns
            .map(|retention| unix_nanos(SystemTime::now()).saturating_sub(retention));
        let events = self.events.lock().unwrap_or_else(|err| err.into_inner());
        let mut matched = events
            .iter()
            .filter(|event| {
                event.source == source
                    && event.time_ns >= start_ns
                    && event.time_ns <= end_ns
                    && cutoff_ns.is_none_or(|cutoff| event.time_ns >= cutoff)
                    && where_clause.is_none_or(|filter| filter.matches(event))
            })
            .skip(offset);
        let selected: Vec<_> = matched.by_ref().take(limit).cloned().collect();
        let next_offset = if matched.next().is_some() {
            Some(offset + selected.len())
        } else {
            None
        };
        HistoryEventPage {
            events: selected,
            next_offset,
        }
    }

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
            anchor: None,
        }
    }

    /// 只分页返回带修改元信息的样本，供 readModified 使用。
    fn read_modified_page(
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
        let modifications = self
            .modifications
            .lock()
            .unwrap_or_else(|err| err.into_inner());

        let mut matching = samples
            .iter()
            .filter(|sample| sample.timestamp_ns >= start_ns && sample.timestamp_ns <= end_ns)
            .filter(|sample| cutoff_ns.is_none_or(|cutoff| sample.timestamp_ns >= cutoff))
            .filter(|sample| {
                modifications.contains_key(&(point_id.to_owned(), sample.timestamp_ns))
            })
            .skip(offset);
        let samples = matching.by_ref().take(limit).cloned().collect::<Vec<_>>();
        let next_offset = matching.next().map(|_| offset + samples.len());

        HistoryPage {
            samples,
            next_offset,
            anchor: None,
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

    /// 返回指定时刻的样本；`use_simple_bounds` 为 true 时保持前值，否则线性插值。
    #[cfg(test)]
    pub(crate) fn at_time_sample(
        &self,
        point_id: &str,
        timestamp_ns: i128,
        use_simple_bounds: bool,
    ) -> Option<HistorySample> {
        self.at_time_sample_with_origin(point_id, timestamp_ns, use_simple_bounds)
            .map(|(sample, _)| sample)
    }

    fn at_time_sample_with_origin(
        &self,
        point_id: &str,
        timestamp_ns: i128,
        use_simple_bounds: bool,
    ) -> Option<(HistorySample, bool)> {
        let cutoff_ns = self
            .retention_ns
            .map(|retention| unix_nanos(SystemTime::now()).saturating_sub(retention));
        let points = self.points.lock().unwrap_or_else(|err| err.into_inner());
        let samples = points.get(point_id)?;
        let available =
            |sample: &&HistorySample| cutoff_ns.is_none_or(|cutoff| sample.timestamp_ns >= cutoff);
        if let Some(exact) = samples
            .iter()
            .filter(available)
            .find(|sample| sample.timestamp_ns == timestamp_ns)
        {
            return Some((exact.clone(), false));
        }
        let before = samples
            .iter()
            .filter(available)
            .filter(|sample| sample.quality != PointQuality::Bad)
            .filter(|sample| sample.timestamp_ns < timestamp_ns)
            .max_by_key(|sample| sample.timestamp_ns);
        let before = before?;
        if use_simple_bounds {
            return Some((
                HistorySample {
                    timestamp_ns,
                    value: before.value.clone(),
                    quality: before.quality,
                },
                true,
            ));
        }
        let after = samples
            .iter()
            .filter(available)
            .filter(|sample| sample.quality != PointQuality::Bad)
            .find(|sample| sample.timestamp_ns > timestamp_ns);
        let Some(after) = after else {
            // 末尾之后没有可插值样本，按 stepped 外推保持最后一个值。
            return Some((
                HistorySample {
                    timestamp_ns,
                    value: before.value.clone(),
                    quality: before.quality,
                },
                true,
            ));
        };
        let value = interpolate_value(
            &before.value,
            &after.value,
            timestamp_ns,
            before.timestamp_ns,
            after.timestamp_ns,
        )
        .unwrap_or_else(|| before.value.clone());
        Some((
            HistorySample {
                timestamp_ns,
                value,
                quality: worse_quality(before.quality, after.quality),
            },
            true,
        ))
    }

    /// 按固定区间计算聚合值；空桶跳过，最多返回 `MAX_VALUES_PER_READ` 个桶。
    #[cfg(test)]
    pub(crate) fn aggregate(
        &self,
        point_id: &str,
        start_ns: i128,
        end_ns: i128,
        interval_ns: i128,
        kind: AggregateKind,
    ) -> Vec<HistorySample> {
        self.aggregate_page(
            point_id,
            start_ns,
            end_ns,
            interval_ns,
            kind,
            0,
            MAX_VALUES_PER_READ,
        )
        .samples
    }

    /// 聚合读取的一页；`offset` 是起始桶序号，`next_offset` 用于 continuation point。
    #[cfg(test)]
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn aggregate_page(
        &self,
        point_id: &str,
        start_ns: i128,
        end_ns: i128,
        interval_ns: i128,
        kind: AggregateKind,
        offset: usize,
        max: usize,
    ) -> HistoryPage {
        self.aggregate_page_with_config(
            point_id,
            start_ns,
            end_ns,
            interval_ns,
            kind,
            AggregateConfig::default(),
            offset,
            max,
        )
    }

    #[cfg(test)]
    #[allow(clippy::too_many_arguments)]
    fn aggregate_page_with_config(
        &self,
        point_id: &str,
        start_ns: i128,
        end_ns: i128,
        interval_ns: i128,
        kind: AggregateKind,
        config: AggregateConfig,
        offset: usize,
        max: usize,
    ) -> HistoryPage {
        self.aggregate_page_anchored(
            point_id,
            start_ns,
            end_ns,
            interval_ns,
            kind,
            config,
            offset,
            max,
            None,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn aggregate_page_anchored(
        &self,
        point_id: &str,
        start_ns: i128,
        end_ns: i128,
        interval_ns: i128,
        kind: AggregateKind,
        config: AggregateConfig,
        offset: usize,
        max: usize,
        anchor: Option<(i128, i128)>,
    ) -> HistoryPage {
        if interval_ns <= 0 || start_ns > end_ns {
            return HistoryPage::default();
        }
        let points = self.points.lock().unwrap_or_else(|err| err.into_inner());
        let Some(samples) = points.get(point_id) else {
            return HistoryPage::default();
        };
        let cutoff_ns = self
            .retention_ns
            .map(|retention| unix_nanos(SystemTime::now()).saturating_sub(retention));
        let available = |timestamp_ns: i128| cutoff_ns.is_none_or(|cutoff| timestamp_ns >= cutoff);
        let Some(first_ns) = samples
            .iter()
            .map(|sample| sample.timestamp_ns)
            .filter(|timestamp_ns| available(*timestamp_ns))
            .min()
        else {
            return HistoryPage::default();
        };
        let Some(last_ns) = samples
            .iter()
            .map(|sample| sample.timestamp_ns)
            .filter(|timestamp_ns| available(*timestamp_ns))
            .max()
        else {
            return HistoryPage::default();
        };
        // `0` 时间在 HistoryRead 里表示未指定边界；用首尾样本替换哨兵值，避免按
        // i128::MIN..i128::MAX 分桶。显式边界保留，分桶仍从请求起点对齐。后续页
        // 使用 continuation point 携带的锚点，避免 retention 淘汰首样本后桶边界漂移。
        let (start_ns, end_ns) = if let Some((anchor_start, anchor_end)) = anchor {
            (anchor_start, anchor_end)
        } else {
            (
                if start_ns == i128::MIN {
                    first_ns
                } else {
                    start_ns
                },
                if end_ns == i128::MAX { last_ns } else { end_ns },
            )
        };
        if start_ns > end_ns {
            return HistoryPage::default();
        }

        let max = max.max(1);
        let bucket_at = |index: usize| {
            i128::try_from(index)
                .ok()
                .and_then(|index| index.checked_mul(interval_ns))
                .and_then(|delta| start_ns.checked_add(delta))
        };
        let empty_page = || HistoryPage {
            samples: Vec::new(),
            next_offset: None,
            anchor: Some((start_ns, end_ns)),
        };
        let Some(mut bucket_start) = bucket_at(offset) else {
            return empty_page();
        };
        let mut result = Vec::new();
        let mut next_offset = None;
        let mut bucket_index = offset;
        if bucket_start > end_ns {
            return empty_page();
        }
        if matches!(kind, AggregateKind::TimeAverage) {
            // TimeAverage 在首个可用数值样本之前没有保持值，直接跳到该样本所在桶，
            // 避免从很早的显式 startTime 开始逐桶空转。
            let Some(first_usable_ns) = samples
                .iter()
                .filter(|sample| available(sample.timestamp_ns))
                .filter(|sample| config.usable(sample.quality))
                .filter(|sample| numeric_value(&sample.value).is_some())
                .map(|sample| sample.timestamp_ns)
                .min()
            else {
                return empty_page();
            };
            let first_bucket = if first_usable_ns <= start_ns {
                0
            } else {
                (first_usable_ns - start_ns) / interval_ns
            };
            if first_bucket > bucket_index as i128 {
                let Ok(first_bucket) = usize::try_from(first_bucket) else {
                    return empty_page();
                };
                let Some(first_bucket_start) = bucket_at(first_bucket) else {
                    return empty_page();
                };
                bucket_index = first_bucket;
                bucket_start = first_bucket_start;
                if bucket_start > end_ns {
                    return empty_page();
                }
            }
        }
        while bucket_start <= end_ns {
            if result.len() >= max {
                // TimeAverage 会持续保持上一个样本，空桶后仍可能有结果；其他聚合只在
                // 还有样本覆盖后续时间时才继续分页。
                let has_more = matches!(kind, AggregateKind::TimeAverage)
                    || samples.iter().any(|sample| {
                        available(sample.timestamp_ns)
                            && sample.timestamp_ns >= bucket_start
                            && sample.timestamp_ns <= end_ns
                    });
                if has_more {
                    next_offset = Some(bucket_index);
                }
                break;
            }

            let bucket_end = bucket_start.saturating_add(interval_ns);
            let is_last = bucket_end > end_ns || bucket_end == i128::MAX;
            if !matches!(kind, AggregateKind::TimeAverage) {
                // 非 TimeAverage 聚合只在含样本的桶产出结果，空桶直接跳到下一个
                // 样本所在桶，避免显式大时间范围下逐桶空转。
                let next_sample =
                    samples
                        .iter()
                        .map(|sample| sample.timestamp_ns)
                        .find(|timestamp_ns| {
                            available(*timestamp_ns)
                                && *timestamp_ns >= bucket_start
                                && *timestamp_ns <= end_ns
                        });
                let Some(next_sample) = next_sample else {
                    break;
                };
                if next_sample >= bucket_end {
                    let Ok(jump) = usize::try_from((next_sample - start_ns) / interval_ns) else {
                        break;
                    };
                    let Some(jump_start) = bucket_at(jump) else {
                        break;
                    };
                    if jump <= bucket_index || jump_start <= bucket_start {
                        break;
                    }
                    bucket_index = jump;
                    bucket_start = jump_start;
                    continue;
                }
            }
            if bucket_index >= offset {
                let mut sum = 0.0;
                let mut minimum = f64::INFINITY;
                let mut maximum = f64::NEG_INFINITY;
                let mut count = 0usize;
                let mut total = 0usize;
                let mut total_ns = 0i128;
                let mut usable_ns = 0i128;
                let mut bad_ns = 0i128;
                // TimeAverage 用上一个桶末尾的样本作为桶起点的保持值；同时保留
                // 再前一个样本，供 useSlopedExtrapolation 计算斜率。
                let (mut current, mut previous) = if matches!(kind, AggregateKind::TimeAverage) {
                    let mut iter = samples
                        .iter()
                        .rev()
                        .filter(|sample| available(sample.timestamp_ns))
                        .filter(|sample| {
                            sample.timestamp_ns <= bucket_start && config.usable(sample.quality)
                        })
                        .filter_map(|sample| {
                            numeric_value(&sample.value)
                                .map(|value| (value, sample.timestamp_ns, sample.quality))
                        });
                    (iter.next(), iter.next())
                } else {
                    (None, None)
                };
                let mut segment_start = bucket_start;
                let mut weighted_sum = 0.0;
                let mut weighted_ns = 0i128;
                let bucket_limit = bucket_end.min(end_ns);
                // TimeAverage 的桶首保持值也属于本桶数据，先把它的质量时长计入。
                if matches!(kind, AggregateKind::TimeAverage)
                    && let Some((_, _, quality)) = current
                {
                    let first_ns = samples
                        .iter()
                        .find(|sample| {
                            available(sample.timestamp_ns)
                                && sample.timestamp_ns >= bucket_start
                                && (sample.timestamp_ns < bucket_end
                                    || (is_last && sample.timestamp_ns <= end_ns))
                        })
                        .map(|sample| sample.timestamp_ns)
                        .unwrap_or(bucket_limit);
                    let width = first_ns - bucket_start;
                    if width > 0 {
                        total_ns += width;
                        if config.usable(quality) {
                            usable_ns += width;
                        } else {
                            bad_ns += width;
                        }
                    }
                }
                let mut bucket_samples = samples
                    .iter()
                    .filter(|sample| {
                        available(sample.timestamp_ns)
                            && sample.timestamp_ns >= bucket_start
                            && (sample.timestamp_ns < bucket_end
                                || (is_last && sample.timestamp_ns <= end_ns))
                    })
                    .peekable();
                while let Some(sample) = bucket_samples.next() {
                    total += 1;
                    let sample_end = bucket_samples
                        .peek()
                        .map_or(bucket_limit, |next| next.timestamp_ns.min(bucket_limit));
                    let width = sample_end - sample.timestamp_ns;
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
                    if matches!(kind, AggregateKind::TimeAverage) {
                        if let Some((previous_value, previous_ns, previous_quality)) = current
                            && previous_ns < sample.timestamp_ns
                        {
                            let width = sample.timestamp_ns - segment_start;
                            if width > 0 {
                                weighted_sum += previous_value * width as f64;
                                weighted_ns += width;
                            }
                            previous = Some((previous_value, previous_ns, previous_quality));
                        }
                        current = Some((value, sample.timestamp_ns, sample.quality));
                        segment_start = sample.timestamp_ns;
                    }
                    sum += value;
                    minimum = minimum.min(value);
                    maximum = maximum.max(value);
                    count += 1;
                }
                if matches!(kind, AggregateKind::TimeAverage)
                    && let Some((current_value, current_ns, _)) = current
                {
                    let segment_end = bucket_end.min(end_ns);
                    let width = segment_end - segment_start;
                    if width > 0 {
                        let (start_value, end_value) = if config.use_sloped_extrapolation
                            && let Some((previous_value, previous_ns, _)) = previous
                            && current_ns > previous_ns
                        {
                            let slope = (current_value - previous_value)
                                / (current_ns - previous_ns) as f64;
                            (
                                current_value + slope * (segment_start - current_ns) as f64,
                                current_value + slope * (segment_end - current_ns) as f64,
                            )
                        } else {
                            (current_value, current_value)
                        };
                        weighted_sum += (start_value + end_value) / 2.0 * width as f64;
                        weighted_ns += width;
                    }
                }
                let quality = config.quality(usable_ns, bad_ns, total_ns);
                let value = match kind {
                    AggregateKind::Count if total > 0 => Some(total as f64),
                    AggregateKind::Average if count > 0 => Some(sum / count as f64),
                    AggregateKind::Minimum if count > 0 => Some(minimum),
                    AggregateKind::Maximum if count > 0 => Some(maximum),
                    AggregateKind::TimeAverage if weighted_ns > 0 => {
                        Some(weighted_sum / weighted_ns as f64)
                    }
                    AggregateKind::TimeAverage if count > 0 => Some(sum / count as f64),
                    _ => None,
                };
                if let Some(value) = value {
                    result.push(HistorySample {
                        timestamp_ns: bucket_start,
                        value: PointValue::Double(value),
                        quality,
                    });
                }
            }

            if is_last {
                break;
            }
            bucket_index = bucket_index.saturating_add(1);
            bucket_start = bucket_end;
        }
        HistoryPage {
            samples: result,
            next_offset,
            anchor: Some((start_ns, end_ns)),
        }
    }
}

fn worse_quality(left: PointQuality, right: PointQuality) -> PointQuality {
    match (left, right) {
        (PointQuality::Bad, _) | (_, PointQuality::Bad) => PointQuality::Bad,
        (PointQuality::Uncertain, _) | (_, PointQuality::Uncertain) => PointQuality::Uncertain,
        _ => PointQuality::Good,
    }
}

/// 在两个同类型数值之间做线性插值；非数值或类型不一致时让调用方回退到前值。
fn interpolate_value(
    before: &PointValue,
    after: &PointValue,
    timestamp_ns: i128,
    before_ns: i128,
    after_ns: i128,
) -> Option<PointValue> {
    let span = after_ns - before_ns;
    if span <= 0 {
        return None;
    }
    let ratio = (timestamp_ns - before_ns) as f64 / span as f64;
    match (before, after) {
        (PointValue::Double(before), PointValue::Double(after)) => {
            let delta = after - before;
            // 两端接近 ±f64::MAX 时差值与加法可能溢出为 Infinity；改用凸组合并拒绝
            // 非有限结果，避免 ReadAtTime 生成违反写入约束的 NaN/Infinity。
            let value = if delta.is_finite() {
                before + delta * ratio
            } else {
                before * (1.0 - ratio) + after * ratio
            };
            value.is_finite().then_some(PointValue::Double(value))
        }
        (PointValue::Int32(before), PointValue::Int32(after)) => Some(PointValue::Int32(
            (f64::from(*before) + (f64::from(*after) - f64::from(*before)) * ratio).round() as i32,
        )),
        (PointValue::Int64(before), PointValue::Int64(after)) => Some(PointValue::Int64(
            (*before as f64 + (*after as f64 - *before as f64) * ratio).round() as i64,
        )),
        _ => None,
    }
}

/// 死区判断：Int64 对先用整数精确求差，避免超过 2^53 的相邻值转 f64 后相等被误丢弃；
/// 其他数值类型沿用 f64 差值比较。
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

fn numeric_value(value: &PointValue) -> Option<f64> {
    match value {
        PointValue::Double(value) => Some(*value),
        PointValue::Int32(value) => Some(f64::from(*value)),
        PointValue::Int64(value) => Some(*value as f64),
        _ => None,
    }
}

pub(crate) fn unix_nanos(time: SystemTime) -> i128 {
    match time.duration_since(UNIX_EPOCH) {
        Ok(duration) => duration.as_nanos().cast_signed(),
        Err(error) => -error.duration().as_nanos().cast_signed(),
    }
}

fn resolve_history_path(base_dir: &Path, raw: &str) -> PathBuf {
    let path = Path::new(raw);
    if path.is_absolute() {
        path.to_owned()
    } else {
        base_dir.join(path)
    }
}

fn configure_connection(connection: &Connection) -> Result<()> {
    connection
        .busy_timeout(Duration::from_millis(500))
        .context("设置 History SQLite busy_timeout 失败")?;
    connection
        .execute_batch("PRAGMA journal_mode=WAL; PRAGMA synchronous=NORMAL;")
        .context("配置 History SQLite 失败")?;
    Ok(())
}

fn init_schema(connection: &Connection) -> Result<()> {
    connection
        .execute_batch(
            "CREATE TABLE IF NOT EXISTS history_samples (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                point_id TEXT NOT NULL,
                timestamp_ns INTEGER NOT NULL,
                value_json TEXT NOT NULL,
                quality INTEGER NOT NULL,
                update_type INTEGER NOT NULL DEFAULT 1,
                modification_time_ns INTEGER NOT NULL DEFAULT 0,
                user_name TEXT NOT NULL DEFAULT ''
            );
            CREATE INDEX IF NOT EXISTS idx_history_samples_point_time
                ON history_samples (point_id, timestamp_ns);
            CREATE TABLE IF NOT EXISTS history_events (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                source TEXT NOT NULL,
                source_name TEXT NOT NULL DEFAULT '',
                event_type TEXT NOT NULL DEFAULT '',
                timestamp_ns INTEGER NOT NULL,
                receive_time_ns INTEGER NOT NULL DEFAULT 0,
                severity INTEGER NOT NULL,
                message TEXT NOT NULL,
                extra_fields_json TEXT NOT NULL DEFAULT '{}'
            );
            CREATE INDEX IF NOT EXISTS idx_history_events_source_time
                ON history_events (source, timestamp_ns);",
        )
        .context("创建 History SQLite 表失败")?;
    ensure_history_columns(connection)
}

/// 旧版本表没有修改元信息列；启动时按列名补列，保留已有 raw 样本。
fn ensure_history_columns(connection: &Connection) -> Result<()> {
    let existing = connection
        .prepare("PRAGMA table_info(history_samples)")?
        .query_map([], |row| row.get::<_, String>(1))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    for (name, definition) in [
        ("update_type", "INTEGER NOT NULL DEFAULT 1"),
        ("modification_time_ns", "INTEGER NOT NULL DEFAULT 0"),
        ("user_name", "TEXT NOT NULL DEFAULT ''"),
    ] {
        if !existing.iter().any(|column| column == name) {
            connection
                .execute(
                    &format!("ALTER TABLE history_samples ADD COLUMN {name} {definition}"),
                    [],
                )
                .with_context(|| format!("补充 History SQLite 列失败: {name}"))?;
        }
    }

    let event_columns = connection
        .prepare("PRAGMA table_info(history_events)")?
        .query_map([], |row| row.get::<_, String>(1))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    for (name, definition) in [
        ("source_name", "TEXT NOT NULL DEFAULT ''"),
        ("event_type", "TEXT NOT NULL DEFAULT ''"),
        ("receive_time_ns", "INTEGER NOT NULL DEFAULT 0"),
        ("extra_fields_json", "TEXT NOT NULL DEFAULT '{}'"),
    ] {
        if !event_columns.iter().any(|column| column == name) {
            connection
                .execute(
                    &format!("ALTER TABLE history_events ADD COLUMN {name} {definition}"),
                    [],
                )
                .with_context(|| format!("补充 History SQLite 列失败: {name}"))?;
        }
    }
    Ok(())
}

type LoadedHistory = (
    HashMap<String, VecDeque<HistorySample>>,
    HashMap<(String, i128), HistoryModification>,
);

fn load_samples(
    connection: &Connection,
    capacity: usize,
    retention_ns: Option<i128>,
) -> Result<LoadedHistory> {
    let cutoff = retention_ns
        .map(|retention| to_sqlite_ns(unix_nanos(SystemTime::now()).saturating_sub(retention)));
    let point_ids = connection
        .prepare("SELECT DISTINCT point_id FROM history_samples")?
        .query_map([], |row| row.get::<_, String>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;

    let limit = i64::try_from(capacity).unwrap_or(i64::MAX);
    let cutoff = cutoff.unwrap_or(i64::MIN);
    let mut points = HashMap::new();
    let mut modifications = HashMap::new();

    for point_id in point_ids {
        let mut statement = connection.prepare(
            "SELECT timestamp_ns, value_json, quality, update_type,
                    modification_time_ns, user_name
             FROM history_samples
             WHERE point_id = ?1 AND timestamp_ns >= ?2
             ORDER BY timestamp_ns DESC
             LIMIT ?3",
        )?;
        let rows = statement.query_map(params![&point_id, cutoff, limit], |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, u8>(2)?,
                row.get::<_, u8>(3)?,
                row.get::<_, i64>(4)?,
                row.get::<_, String>(5)?,
            ))
        })?;

        let mut samples = VecDeque::new();
        for row in rows {
            let (timestamp_ns, value_json, quality, update_type, modification_time_ns, user_name) =
                row?;
            let value = match serde_json::from_str::<PointValue>(&value_json) {
                Ok(value) => value,
                Err(error) => {
                    comm_core::log_err!(
                        "[History] 跳过无法解析的 SQLite 样本 point={point_id}: {error}"
                    );
                    continue;
                }
            };
            let timestamp_ns = i128::from(timestamp_ns);
            if update_type != update_type_code(HistoryUpdateType::Insert)
                || modification_time_ns != 0
                || !user_name.is_empty()
            {
                modifications.insert(
                    (point_id.clone(), timestamp_ns),
                    HistoryModification {
                        time_ns: if modification_time_ns == 0 {
                            timestamp_ns
                        } else {
                            i128::from(modification_time_ns)
                        },
                        update_type: update_type_from_code(update_type),
                        user_name,
                    },
                );
            }
            samples.push_front(HistorySample {
                timestamp_ns,
                value,
                quality: quality_from_code(quality),
            });
        }

        if !samples.is_empty() {
            points.insert(point_id, samples);
        }
    }

    Ok((points, modifications))
}

fn load_events(
    connection: &Connection,
    capacity: usize,
    retention_ns: Option<i128>,
) -> Result<VecDeque<HistoryEventRecord>> {
    let cutoff = retention_ns
        .map(|retention| to_sqlite_ns(unix_nanos(SystemTime::now()).saturating_sub(retention)))
        .unwrap_or(i64::MIN);
    let limit = i64::try_from(capacity).unwrap_or(i64::MAX);
    let mut statement = connection.prepare(
        "SELECT source, source_name, timestamp_ns, receive_time_ns, severity, message,
                extra_fields_json, event_type
         FROM (
             SELECT source, source_name, timestamp_ns, receive_time_ns, severity, message,
                    extra_fields_json, event_type, id,
                    ROW_NUMBER() OVER (
                        PARTITION BY source
                        ORDER BY timestamp_ns DESC, receive_time_ns DESC, id DESC
                    ) AS rn
             FROM history_events
             WHERE timestamp_ns >= ?1
         )
         WHERE rn <= ?2
         ORDER BY timestamp_ns ASC, receive_time_ns ASC, id ASC",
    )?;
    let rows = statement.query_map(params![cutoff, limit], |row| {
        let raw: String = row.get(6)?;
        let extra_fields: BTreeMap<String, EventFieldValue> = serde_json::from_str(&raw)
            .unwrap_or_else(|error| {
                comm_core::log_err!("[History] 解析事件扩展字段失败: {error}");
                BTreeMap::new()
            });
        Ok(HistoryEventRecord {
            source: row.get(0)?,
            source_name: row.get(1)?,
            event_type: row.get(7)?,
            time_ns: i128::from(row.get::<_, i64>(2)?),
            receive_time_ns: i128::from(row.get::<_, i64>(3)?),
            severity: row.get(4)?,
            message: row.get(5)?,
            extra_fields,
        })
    })?;
    let mut events = VecDeque::new();
    for row in rows {
        events.push_back(row?);
    }
    Ok(events)
}

fn writer_loop(
    queue: Arc<HistoryQueue>,
    mut connection: Connection,
    capacity: usize,
    retention_ns: Option<i128>,
) {
    let mut writes = 0usize;
    let mut batch = Vec::with_capacity(HISTORY_BATCH_SIZE);

    while let Some(command) = queue.pop() {
        batch.push(command);
        while batch.len() < HISTORY_BATCH_SIZE {
            let Some(command) = queue.try_pop() else {
                break;
            };
            batch.push(command);
        }

        match write_batch(&mut connection, &batch) {
            Ok(inserted) => writes += inserted,
            Err(error) => comm_core::log_err!("[History] 批量写入 SQLite 失败: {error}"),
        }
        batch.clear();

        if writes.is_multiple_of(PRUNE_INTERVAL)
            && let Err(error) = prune(&connection, capacity, retention_ns)
        {
            comm_core::log_err!("[History] 清理 SQLite 失败: {error}");
        }
    }

    if let Err(error) = prune(&connection, capacity, retention_ns) {
        comm_core::log_err!("[History] 退出前清理 SQLite 失败: {error}");
    }
}

fn write_batch(
    connection: &mut Connection,
    commands: &[HistoryCommand],
) -> rusqlite::Result<usize> {
    let transaction = connection.transaction()?;
    let mut written = 0;
    for command in commands {
        match command {
            HistoryCommand::Sample(sample) => {
                insert_sample(&transaction, sample)?;
                written += 1;
            }
            HistoryCommand::Event(event) => {
                insert_event(&transaction, event)?;
                written += 1;
            }
            HistoryCommand::Upsert(sample) => {
                transaction.execute(
                    "DELETE FROM history_samples
                     WHERE point_id = ?1 AND timestamp_ns = ?2",
                    params![&sample.point_id, to_sqlite_ns(sample.timestamp_ns)],
                )?;
                insert_sample(&transaction, sample)?;
                written += 1;
            }
            HistoryCommand::Delete {
                point_id,
                start_ns,
                end_ns,
            } => {
                transaction.execute(
                    "DELETE FROM history_samples
                     WHERE point_id = ?1 AND timestamp_ns >= ?2 AND timestamp_ns <= ?3",
                    params![point_id, to_sqlite_ns(*start_ns), to_sqlite_ns(*end_ns)],
                )?;
            }
            HistoryCommand::DeleteModifications {
                point_id,
                start_ns,
                end_ns,
            } => {
                transaction.execute(
                    "UPDATE history_samples
                     SET update_type = 1, modification_time_ns = 0, user_name = ''
                     WHERE point_id = ?1 AND timestamp_ns >= ?2 AND timestamp_ns <= ?3",
                    params![point_id, to_sqlite_ns(*start_ns), to_sqlite_ns(*end_ns)],
                )?;
            }
            HistoryCommand::DeleteEvents {
                source,
                receive_times_ns,
            } => {
                for receive_time_ns in receive_times_ns {
                    // 旧库迁移出的行 receive_time_ns = 0，EventId 回退用 timestamp_ns
                    // 编码（effective_receive_time_ns）；删除时同样匹配该回退，
                    // 否则内存已删而 SQLite 残留，重启后事件复活。
                    transaction.execute(
                        "DELETE FROM history_events
                         WHERE source = ?1
                           AND (receive_time_ns = ?2
                                OR (receive_time_ns = 0 AND timestamp_ns = ?2))",
                        params![source, to_sqlite_ns(*receive_time_ns)],
                    )?;
                }
            }
        }
    }
    transaction.commit()?;
    Ok(written)
}

fn insert_event(connection: &Connection, event: &StoredEvent) -> rusqlite::Result<()> {
    let extra_fields_json = serde_json::to_string(&event.extra_fields).unwrap_or_else(|error| {
        comm_core::log_err!("[History] 序列化事件扩展字段失败: {error}");
        "{}".to_owned()
    });
    connection.execute(
        "INSERT INTO history_events
         (source, source_name, event_type, timestamp_ns, receive_time_ns, severity, message,
          extra_fields_json)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
        params![
            &event.source,
            &event.source_name,
            &event.event_type,
            to_sqlite_ns(event.timestamp_ns),
            to_sqlite_ns(event.receive_time_ns),
            event.severity,
            &event.message,
            extra_fields_json,
        ],
    )?;
    Ok(())
}

fn insert_sample(connection: &Connection, sample: &StoredSample) -> rusqlite::Result<()> {
    let value_json = match serde_json::to_string(&sample.value) {
        Ok(value) => value,
        Err(error) => {
            comm_core::log_err!("[History] 序列化样本失败: {error}");
            return Ok(());
        }
    };
    let (update_type, modification_time_ns, user_name) =
        sample
            .modification
            .as_ref()
            .map_or((HistoryUpdateType::Insert, 0, ""), |modification| {
                (
                    modification.update_type,
                    to_sqlite_ns(modification.time_ns),
                    modification.user_name.as_str(),
                )
            });
    connection.execute(
        "INSERT INTO history_samples
            (point_id, timestamp_ns, value_json, quality,
             update_type, modification_time_ns, user_name)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
        params![
            &sample.point_id,
            to_sqlite_ns(sample.timestamp_ns),
            value_json,
            quality_code(sample.quality),
            update_type_code(update_type),
            modification_time_ns,
            user_name,
        ],
    )?;
    Ok(())
}

fn prune(
    connection: &Connection,
    capacity: usize,
    retention_ns: Option<i128>,
) -> rusqlite::Result<()> {
    if let Some(retention) = retention_ns {
        let cutoff = to_sqlite_ns(unix_nanos(SystemTime::now()).saturating_sub(retention));
        connection.execute(
            "DELETE FROM history_samples WHERE timestamp_ns < ?1",
            params![cutoff],
        )?;
    }

    let limit = i64::try_from(capacity).unwrap_or(i64::MAX);
    connection.execute(
        "DELETE FROM history_samples
         WHERE id NOT IN (
             SELECT id FROM (
                 SELECT id,
                        ROW_NUMBER() OVER (
                            PARTITION BY point_id
                            ORDER BY timestamp_ns DESC, id DESC
                        ) AS rn
                 FROM history_samples
             ) WHERE rn <= ?1
         )",
        params![limit],
    )?;

    if let Some(retention) = retention_ns {
        let cutoff = to_sqlite_ns(unix_nanos(SystemTime::now()).saturating_sub(retention));
        connection.execute(
            "DELETE FROM history_events WHERE timestamp_ns < ?1",
            params![cutoff],
        )?;
    }
    connection.execute(
        "DELETE FROM history_events
         WHERE id NOT IN (
             SELECT id FROM (
                 SELECT id,
                        ROW_NUMBER() OVER (
                            PARTITION BY source
                            ORDER BY timestamp_ns DESC, receive_time_ns DESC, id DESC
                        ) AS rn
                 FROM history_events
             ) WHERE rn <= ?1
         )",
        params![limit],
    )?;
    Ok(())
}

fn to_sqlite_ns(timestamp_ns: i128) -> i64 {
    i64::try_from(timestamp_ns).unwrap_or(if timestamp_ns.is_negative() {
        i64::MIN
    } else {
        i64::MAX
    })
}

fn quality_code(quality: PointQuality) -> u8 {
    match quality {
        PointQuality::Good => 0,
        PointQuality::Uncertain => 1,
        PointQuality::Bad => 2,
    }
}

fn quality_from_code(code: u8) -> PointQuality {
    match code {
        0 => PointQuality::Good,
        1 => PointQuality::Uncertain,
        _ => PointQuality::Bad,
    }
}

fn update_type_code(update_type: HistoryUpdateType) -> u8 {
    match update_type {
        HistoryUpdateType::Insert => 1,
        HistoryUpdateType::Replace => 2,
        HistoryUpdateType::Update => 3,
        HistoryUpdateType::Delete => 4,
    }
}

fn update_type_from_code(code: u8) -> HistoryUpdateType {
    match code {
        2 => HistoryUpdateType::Replace,
        3 => HistoryUpdateType::Update,
        4 => HistoryUpdateType::Delete,
        _ => HistoryUpdateType::Insert,
    }
}

/// 把历史数据库挂到 Server 配置上。`store` 槽同时由 `ServerRuntime` 持有，保证回调上下文
/// 在 Server 生命周期内有效；槽里的当前 store 在热重载后可替换。
pub(crate) fn install(server: &Server, store: &HistorySlot, require_auth: bool) {
    let context = Arc::new(HistoryContext {
        store: Arc::clone(store),
        require_auth,
    });
    let database = UA_HistoryDatabase {
        context: Arc::into_raw(context).cast_mut().cast::<c_void>(),
        clear: Some(clear),
        readRaw: Some(read_raw),
        readModified: Some(read_modified),
        readEvent: Some(read_event),
        readProcessed: Some(read_processed),
        readAtTime: Some(read_at_time),
        updateData: Some(update_data),
        deleteRawModified: Some(delete_raw_modified),
        deleteEvent: Some(delete_event),
        ..UA_HistoryDatabase::default()
    };

    // SAFETY: 回调上下文由 `HistoryContext` 的强引用保持；Server 删除时通过 `clear` 释放。
    unsafe {
        server.set_history_database(database);
    }
}

/// 历史被配置关闭时拒绝所有历史读写回调，保持“关闭即不支持历史”的外部语义。
unsafe fn reject_read_when_disabled(
    response: *mut UA_HistoryReadResponse,
    nodes_to_read_size: usize,
    store: &HistoryStore,
) -> bool {
    if store.enabled() {
        return false;
    }
    for index in 0..nodes_to_read_size {
        // SAFETY: 结果数组由 open62541 按 `nodes_to_read_size` 分配。
        let result = unsafe { &mut *(*response).results.add(index) };
        result.statusCode = open62541_sys::UA_STATUSCODE_BADHISTORYOPERATIONUNSUPPORTED;
    }
    true
}

unsafe extern "C" fn clear(database: *mut UA_HistoryDatabase) {
    if database.is_null() {
        return;
    }

    // SAFETY: `context` 由 `install()` 通过 `Arc::into_raw` 创建，所有权在这里收回。
    let context = unsafe { (*database).context };
    if !context.is_null() {
        drop(unsafe { Arc::from_raw(context.cast::<HistoryContext>()) });
        unsafe {
            (*database).context = ptr::null_mut();
        }
    }
}

unsafe extern "C" fn read_raw(
    _server: *mut UA_Server,
    context: *mut c_void,
    _session_id: *const open62541_sys::UA_NodeId,
    session_context: *mut c_void,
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
    let context = unsafe { &*context.cast::<HistoryContext>() };
    let store = current_store(&context.store);
    if unsafe { reject_read_when_disabled(response, nodes_to_read_size, store.as_ref()) } {
        return;
    }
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

        // 与普通 Read 一致：配置了 security.users 时，HistoryRead 也按点位 read_roles 校验。
        if context.require_auth
            && !Authorization::history_read_allowed(
                session_context,
                ua::NodeId::raw_ref(&node.nodeId),
            )
        {
            result.statusCode = open62541_sys::UA_STATUSCODE_BADUSERACCESSDENIED;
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

/// 修改历史读取：只返回带修改元信息的样本（`updateData` 写过的），
/// 并按记录的类型映射 INSERT / REPLACE / UPDATE / DELETE。
///
/// `deleteRawModified` 删除的区间直接从存储移除，因此不会再出现在结果里；
/// 修改者信息取 `updateData` 写入时记录的用户名，没有记录时留空。
unsafe extern "C" fn read_modified(
    _server: *mut UA_Server,
    context: *mut c_void,
    _session_id: *const open62541_sys::UA_NodeId,
    session_context: *mut c_void,
    _request_header: *const UA_RequestHeader,
    details: *const UA_ReadRawModifiedDetails,
    _timestamps_to_return: UA_TimestampsToReturn,
    release_continuation_points: bool,
    nodes_to_read_size: usize,
    nodes_to_read: *const UA_HistoryReadValueId,
    response: *mut UA_HistoryReadResponse,
    history_data: *const *mut UA_HistoryModifiedData,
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
    let context = unsafe { &*context.cast::<HistoryContext>() };
    let store = current_store(&context.store);
    if unsafe { reject_read_when_disabled(response, nodes_to_read_size, store.as_ref()) } {
        return;
    }
    let details = unsafe { &*details };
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

        if context.require_auth
            && !Authorization::history_read_allowed(
                session_context,
                ua::NodeId::raw_ref(&node.nodeId),
            )
        {
            result.statusCode = open62541_sys::UA_STATUSCODE_BADUSERACCESSDENIED;
            continue;
        }

        let Some(point_id) = node_id_string(&node.nodeId) else {
            result.statusCode = open62541_sys::UA_STATUSCODE_BADNODEIDUNKNOWN;
            continue;
        };
        let offset = continuation_offset(&node.continuationPoint);
        let page = store.read_modified_page(&point_id, start_ns, end_ns, max, offset);
        if page.samples.is_empty() {
            result.statusCode = open62541_sys::UA_STATUSCODE_GOOD;
            continue;
        }

        let infos = match build_modification_infos(store.as_ref(), &point_id, &page.samples) {
            Some(infos) => infos,
            None => {
                result.statusCode = open62541_sys::UA_STATUSCODE_BADOUTOFMEMORY;
                continue;
            }
        };
        let values = match build_values(&page.samples) {
            Some(values) => values,
            None => {
                if !infos.is_null() {
                    // SAFETY: `infos` 由 `build_modification_infos` 分配，尚未交给响应。
                    unsafe {
                        UA_Array_delete(
                            infos.cast::<c_void>(),
                            page.samples.len(),
                            &UA_TYPES[UA_TYPES_MODIFICATIONINFO as usize],
                        );
                    }
                }
                result.statusCode = open62541_sys::UA_STATUSCODE_BADOUTOFMEMORY;
                continue;
            }
        };

        // SAFETY: `data` 是 open62541 预分配的 UA_HistoryModifiedData，两个数组均由
        // UA_Array_new 分配，响应清理时通过 UA_Array_delete 释放。
        unsafe {
            (*data).dataValuesSize = page.samples.len();
            (*data).dataValues = values;
            (*data).modificationInfosSize = page.samples.len();
            (*data).modificationInfos = infos;
        }
        if let Some(next_offset) = page.next_offset {
            set_continuation(result, next_offset);
        }
        result.statusCode = open62541_sys::UA_STATUSCODE_GOOD;
    }
}

/// 为每个样本构造修改信息；数组由响应清理逻辑释放。
fn build_modification_infos(
    store: &HistoryStore,
    point_id: &str,
    samples: &[HistorySample],
) -> Option<*mut UA_ModificationInfo> {
    if samples.is_empty() {
        return Some(ptr::null_mut());
    }
    let mut built = Vec::with_capacity(samples.len());
    for sample in samples {
        let modification = store.modification(point_id, sample.timestamp_ns);
        let timestamp_ns = modification
            .as_ref()
            .map_or(sample.timestamp_ns, |modification| modification.time_ns);
        let update_type = match modification
            .as_ref()
            .map_or(HistoryUpdateType::Insert, |modification| {
                modification.update_type
            }) {
            HistoryUpdateType::Insert => {
                open62541_sys::UA_HistoryUpdateType::UA_HISTORYUPDATETYPE_INSERT
            }
            HistoryUpdateType::Replace => {
                open62541_sys::UA_HistoryUpdateType::UA_HISTORYUPDATETYPE_REPLACE
            }
            HistoryUpdateType::Update => {
                open62541_sys::UA_HistoryUpdateType::UA_HISTORYUPDATETYPE_UPDATE
            }
            HistoryUpdateType::Delete => {
                open62541_sys::UA_HistoryUpdateType::UA_HISTORYUPDATETYPE_DELETE
            }
        };
        let modification_time = ua::DateTime::try_from_unix_timestamp_nanos(timestamp_ns).ok()?;
        let user_name = ua::String::new(
            modification
                .as_ref()
                .map_or("", |modification| modification.user_name.as_str()),
        )
        .ok()?;
        built.push((
            modification_time.into_raw(),
            update_type,
            user_name.into_raw(),
        ));
    }

    let infos =
        unsafe { UA_Array_new(samples.len(), &UA_TYPES[UA_TYPES_MODIFICATIONINFO as usize]) }
            .cast::<UA_ModificationInfo>();
    if infos.is_null() {
        return None;
    }
    for (index, (modification_time, update_type, user_name)) in built.into_iter().enumerate() {
        // SAFETY: 数组有 `samples.len()` 个槽位，逐个写入拥有所有权的字符串。
        unsafe {
            ptr::write(
                infos.add(index),
                UA_ModificationInfo {
                    modificationTime: modification_time,
                    updateType: update_type,
                    userName: user_name,
                },
            );
        }
    }
    Some(infos)
}

unsafe extern "C" fn update_data(
    _server: *mut UA_Server,
    context: *mut c_void,
    _session_id: *const open62541_sys::UA_NodeId,
    session_context: *mut c_void,
    _request_header: *const UA_RequestHeader,
    details: *const UA_UpdateDataDetails,
    result: *mut UA_HistoryUpdateResult,
) {
    if context.is_null() || details.is_null() || result.is_null() {
        return;
    }
    // SAFETY: 参数由 open62541 在调用期间保证有效；上下文由 `install()` 持有。
    let context = unsafe { &*context.cast::<HistoryContext>() };
    let store = current_store(&context.store);
    let details = unsafe { &*details };
    let result = unsafe { &mut *result };
    if !store.enabled() {
        result.statusCode = open62541_sys::UA_STATUSCODE_BADHISTORYOPERATIONUNSUPPORTED;
        return;
    }

    if context.require_auth
        && !Authorization::history_update_allowed(
            session_context,
            ua::NodeId::raw_ref(&details.nodeId),
        )
    {
        result.statusCode = open62541_sys::UA_STATUSCODE_BADUSERACCESSDENIED;
        return;
    }

    let Some(point_id) = node_id_string(&details.nodeId) else {
        result.statusCode = open62541_sys::UA_STATUSCODE_BADNODEIDUNKNOWN;
        return;
    };
    let user_name = Authorization::history_user_name(session_context);
    let update_type = match details.performInsertReplace {
        open62541_sys::UA_PerformUpdateType::UA_PERFORMUPDATETYPE_INSERT => {
            HistoryUpdateType::Insert
        }
        open62541_sys::UA_PerformUpdateType::UA_PERFORMUPDATETYPE_REPLACE => {
            HistoryUpdateType::Replace
        }
        open62541_sys::UA_PerformUpdateType::UA_PERFORMUPDATETYPE_UPDATE => {
            HistoryUpdateType::Update
        }
        open62541_sys::UA_PerformUpdateType::UA_PERFORMUPDATETYPE_REMOVE => {
            HistoryUpdateType::Delete
        }
        _ => {
            result.statusCode = open62541_sys::UA_STATUSCODE_BADINVALIDARGUMENT;
            return;
        }
    };
    if details.updateValuesSize == 0 || details.updateValues.is_null() {
        result.statusCode = open62541_sys::UA_STATUSCODE_BADINVALIDARGUMENT;
        return;
    }

    let statuses = unsafe {
        UA_Array_new(
            details.updateValuesSize,
            &UA_TYPES[UA_TYPES_STATUSCODE as usize],
        )
    }
    .cast::<open62541_sys::UA_StatusCode>();
    if statuses.is_null() {
        result.statusCode = open62541_sys::UA_STATUSCODE_BADOUTOFMEMORY;
        return;
    }

    for index in 0..details.updateValuesSize {
        // SAFETY: `updateValues` 指向 `updateValuesSize` 个有效 DataValue。
        let status = match update_value_parts(unsafe { &*details.updateValues.add(index) }) {
            Some((timestamp_ns, value, quality)) => store_apply_update(
                store.as_ref(),
                &point_id,
                timestamp_ns,
                value,
                quality,
                update_type,
                &user_name,
            ),
            None => open62541_sys::UA_STATUSCODE_BADINVALIDARGUMENT,
        };
        // SAFETY: `statuses` 有 `updateValuesSize` 个槽位。
        unsafe { ptr::write(statuses.add(index), status) };
    }

    result.statusCode = open62541_sys::UA_STATUSCODE_GOOD;
    result.operationResultsSize = details.updateValuesSize;
    result.operationResults = statuses;
}

unsafe extern "C" fn delete_raw_modified(
    _server: *mut UA_Server,
    context: *mut c_void,
    _session_id: *const open62541_sys::UA_NodeId,
    session_context: *mut c_void,
    _request_header: *const UA_RequestHeader,
    details: *const UA_DeleteRawModifiedDetails,
    result: *mut UA_HistoryUpdateResult,
) {
    if context.is_null() || details.is_null() || result.is_null() {
        return;
    }
    // SAFETY: 参数由 open62541 在调用期间保证有效；上下文由 `install()` 持有。
    let context = unsafe { &*context.cast::<HistoryContext>() };
    let store = current_store(&context.store);
    let details = unsafe { &*details };
    let result = unsafe { &mut *result };
    if !store.enabled() {
        result.statusCode = open62541_sys::UA_STATUSCODE_BADHISTORYOPERATIONUNSUPPORTED;
        return;
    }

    if context.require_auth
        && !Authorization::history_update_allowed(
            session_context,
            ua::NodeId::raw_ref(&details.nodeId),
        )
    {
        result.statusCode = open62541_sys::UA_STATUSCODE_BADUSERACCESSDENIED;
        return;
    }

    let Some(point_id) = node_id_string(&details.nodeId) else {
        result.statusCode = open62541_sys::UA_STATUSCODE_BADNODEIDUNKNOWN;
        return;
    };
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
    if details.isDeleteModified {
        result.statusCode =
            store_delete_modified_range(store.as_ref(), &point_id, start_ns, end_ns);
        return;
    }
    result.statusCode = store_delete_range(store.as_ref(), &point_id, start_ns, end_ns);
}

/// DeleteEvents：按 EventId（即记录时间 ReceiveTime 的 16 字节大端编码）删除事件。
/// 每个 EventId 单独返回操作状态；未知或格式非法的 ID 返回 `BadEventIdUnknown`。
unsafe extern "C" fn delete_event(
    _server: *mut UA_Server,
    context: *mut c_void,
    _session_id: *const open62541_sys::UA_NodeId,
    session_context: *mut c_void,
    _request_header: *const UA_RequestHeader,
    details: *const UA_DeleteEventDetails,
    result: *mut UA_HistoryUpdateResult,
) {
    if context.is_null() || details.is_null() || result.is_null() {
        return;
    }
    // SAFETY: 参数由 open62541 在调用期间保证有效；上下文由 `install()` 持有。
    let context = unsafe { &*context.cast::<HistoryContext>() };
    let store = current_store(&context.store);
    let details = unsafe { &*details };
    let result = unsafe { &mut *result };
    if !store.enabled() {
        result.statusCode = open62541_sys::UA_STATUSCODE_BADHISTORYOPERATIONUNSUPPORTED;
        return;
    }

    if context.require_auth
        && !Authorization::history_update_allowed(
            session_context,
            ua::NodeId::raw_ref(&details.nodeId),
        )
    {
        result.statusCode = open62541_sys::UA_STATUSCODE_BADUSERACCESSDENIED;
        return;
    }

    let Some(source) = node_id_string(&details.nodeId) else {
        result.statusCode = open62541_sys::UA_STATUSCODE_BADNODEIDUNKNOWN;
        return;
    };
    if details.eventIdsSize == 0 || details.eventIds.is_null() {
        result.statusCode = open62541_sys::UA_STATUSCODE_BADNOTHINGTODO;
        return;
    }

    // SAFETY: eventIds 按 eventIdsSize 指向有效数组。
    let ids = unsafe { std::slice::from_raw_parts(details.eventIds, details.eventIdsSize) };
    let timestamps: Vec<Option<i128>> = ids
        .iter()
        .map(|id| {
            // SAFETY: id 来自调用期间有效的请求。
            let bytes = ua::ByteString::raw_ref(id).as_bytes()?;
            let bytes: [u8; 16] = bytes.try_into().ok()?;
            Some(i128::from_be_bytes(bytes))
        })
        .collect();
    let wanted: Vec<i128> = timestamps.iter().flatten().copied().collect();
    let removed = store.delete_events(&source, &wanted);

    // SAFETY: 状态码数组由 UA_Array_new 分配，响应清理时释放。
    let statuses = unsafe {
        UA_Array_new(ids.len(), &UA_TYPES[UA_TYPES_STATUSCODE as usize])
            .cast::<open62541_sys::UA_StatusCode>()
    };
    if statuses.is_null() {
        result.statusCode = open62541_sys::UA_STATUSCODE_BADOUTOFMEMORY;
        return;
    }
    for (index, timestamp) in timestamps.iter().enumerate() {
        let status = match timestamp {
            Some(timestamp) if removed.contains(timestamp) => open62541_sys::UA_STATUSCODE_GOOD,
            _ => open62541_sys::UA_STATUSCODE_BADEVENTIDUNKNOWN,
        };
        // SAFETY: statuses 有 ids.len() 个槽位。
        unsafe { ptr::write(statuses.add(index), status) };
    }
    result.operationResultsSize = ids.len();
    result.operationResults = statuses;
    result.statusCode = open62541_sys::UA_STATUSCODE_GOOD;
}

#[allow(clippy::too_many_arguments)]
fn store_apply_update(
    store: &HistoryStore,
    point_id: &str,
    timestamp_ns: i128,
    value: PointValue,
    quality: PointQuality,
    update_type: HistoryUpdateType,
    user_name: &str,
) -> open62541_sys::UA_StatusCode {
    store.apply_update(
        point_id,
        timestamp_ns,
        value,
        quality,
        update_type,
        user_name,
    )
}

fn store_delete_range(
    store: &HistoryStore,
    point_id: &str,
    start_ns: i128,
    end_ns: i128,
) -> open62541_sys::UA_StatusCode {
    store.delete_range(point_id, start_ns, end_ns)
}

fn store_delete_modified_range(
    store: &HistoryStore,
    point_id: &str,
    start_ns: i128,
    end_ns: i128,
) -> open62541_sys::UA_StatusCode {
    store.delete_modified_range(point_id, start_ns, end_ns)
}

fn update_value_parts(value: &UA_DataValue) -> Option<(i128, PointValue, PointQuality)> {
    // SAFETY: 回调参数在调用期间有效。
    let value = ua::DataValue::raw_ref(value);
    let timestamp_ns = value.source_timestamp()?.as_unix_timestamp_nanos();
    let point_value = point_value_from_variant(value.value()?)?;
    let quality = value.status().map_or(PointQuality::Good, |status| {
        if status.is_good() {
            PointQuality::Good
        } else if status.is_uncertain() {
            PointQuality::Uncertain
        } else {
            PointQuality::Bad
        }
    });
    Some((timestamp_ns, point_value, quality))
}

fn point_value_from_variant(variant: &ua::Variant) -> Option<PointValue> {
    if let Some(value) = variant.to_scalar::<ua::Boolean>() {
        return Some(PointValue::Boolean(value.value()));
    }
    if let Some(value) = variant.to_scalar::<ua::Int32>() {
        return Some(PointValue::Int32(value.value()));
    }
    if let Some(value) = variant.to_scalar::<ua::Int64>() {
        return Some(PointValue::Int64(value.value()));
    }
    if let Some(value) = variant.to_scalar::<ua::Double>() {
        let value = value.value();
        return value.is_finite().then_some(PointValue::Double(value));
    }
    if let Some(value) = variant.to_scalar::<ua::String>() {
        return value
            .as_str()
            .filter(|value| !value.contains('\0'))
            .map(|value| PointValue::String(value.to_owned()));
    }
    if let Some(values) = variant.to_array::<ua::Double>() {
        let values = values.iter().map(|value| value.value()).collect::<Vec<_>>();
        return values
            .iter()
            .all(|value| value.is_finite())
            .then_some(PointValue::DoubleArray(values));
    }
    if let Some(values) = variant.to_array::<ua::Int32>() {
        return Some(PointValue::Int32Array(
            values.iter().map(|value| value.value()).collect(),
        ));
    }
    None
}

unsafe extern "C" fn read_event(
    _server: *mut UA_Server,
    context: *mut c_void,
    _session_id: *const open62541_sys::UA_NodeId,
    session_context: *mut c_void,
    _request_header: *const UA_RequestHeader,
    details: *const UA_ReadEventDetails,
    _timestamps_to_return: UA_TimestampsToReturn,
    release_continuation_points: bool,
    nodes_to_read_size: usize,
    nodes_to_read: *const UA_HistoryReadValueId,
    response: *mut UA_HistoryReadResponse,
    history_data: *const *mut UA_HistoryEvent,
) {
    if context.is_null()
        || details.is_null()
        || response.is_null()
        || nodes_to_read.is_null()
        || history_data.is_null()
    {
        return;
    }

    // SAFETY: 参数由 open62541 在调用期间保证有效；上下文由 `install()` 持有。
    let context = unsafe { &*context.cast::<HistoryContext>() };
    let store = current_store(&context.store);
    if unsafe { reject_read_when_disabled(response, nodes_to_read_size, store.as_ref()) } {
        return;
    }
    let details = unsafe { &*details };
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
    let field_names = match event_field_names(&details.filter) {
        Some(names) => names,
        None => {
            for index in 0..nodes_to_read_size {
                // SAFETY: 结果数组按 `nodes_to_read_size` 分配。
                let result = unsafe { &mut *(*response).results.add(index) };
                result.statusCode = open62541_sys::UA_STATUSCODE_BADHISTORYOPERATIONUNSUPPORTED;
            }
            return;
        }
    };
    let where_clause = match event_where_clause(&details.filter) {
        Ok(filter) => filter,
        Err(error) => {
            let status = match error {
                EventWhereClauseError::Unsupported => {
                    open62541_sys::UA_STATUSCODE_BADHISTORYOPERATIONUNSUPPORTED
                }
                EventWhereClauseError::FilterNotAllowed => {
                    open62541_sys::UA_STATUSCODE_BADFILTERNOTALLOWED
                }
            };
            for index in 0..nodes_to_read_size {
                // SAFETY: 结果数组按 `nodes_to_read_size` 分配。
                let result = unsafe { &mut *(*response).results.add(index) };
                result.statusCode = status;
            }
            return;
        }
    };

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

        if context.require_auth
            && !Authorization::history_read_allowed(
                session_context,
                ua::NodeId::raw_ref(&node.nodeId),
            )
        {
            result.statusCode = open62541_sys::UA_STATUSCODE_BADUSERACCESSDENIED;
            continue;
        }

        let Some(source) = node_id_string(&node.nodeId) else {
            result.statusCode = open62541_sys::UA_STATUSCODE_BADNODEIDUNKNOWN;
            continue;
        };
        let offset = continuation_offset(&node.continuationPoint);
        let page =
            store.read_event_page(&source, start_ns, end_ns, max, offset, Some(&where_clause));
        if page.events.is_empty() {
            result.statusCode = open62541_sys::UA_STATUSCODE_GOOD;
            continue;
        }

        // SAFETY: `data` 是 open62541 预分配的 UA_HistoryEvent；数组由 UA_Array_new
        // 分配，响应清理时通过 UA_Array_delete 释放。
        unsafe {
            let events = UA_Array_new(
                page.events.len(),
                &UA_TYPES[UA_TYPES_HISTORYEVENTFIELDLIST as usize],
            )
            .cast::<UA_HistoryEventFieldList>();
            if events.is_null() {
                result.statusCode = open62541_sys::UA_STATUSCODE_BADOUTOFMEMORY;
                continue;
            }

            let mut built = 0;
            for record in &page.events {
                let Some(fields) =
                    build_event_fields(&field_names, record, ua::NodeId::raw_ref(&node.nodeId))
                else {
                    break;
                };
                let event = &mut *events.add(built);
                event.eventFieldsSize = field_names.len();
                event.eventFields = fields;
                built += 1;
            }

            if built != page.events.len() {
                UA_Array_delete(
                    events.cast::<c_void>(),
                    page.events.len(),
                    &UA_TYPES[UA_TYPES_HISTORYEVENTFIELDLIST as usize],
                );
                result.statusCode = open62541_sys::UA_STATUSCODE_BADOUTOFMEMORY;
                continue;
            }

            (*data).eventsSize = page.events.len();
            (*data).events = events;
        }
        if let Some(next_offset) = page.next_offset {
            set_continuation(result, next_offset);
        }
        result.statusCode = open62541_sys::UA_STATUSCODE_GOOD;
    }
}

/// 请求过滤器里的 SimpleAttributeOperand 字段名；只支持标准 BaseEventType 字段。
fn event_field_names(filter: &UA_EventFilter) -> Option<Vec<String>> {
    let count = filter.selectClausesSize;
    if count == 0 || filter.selectClauses.is_null() {
        return Some(Vec::new());
    }
    let clauses = unsafe { std::slice::from_raw_parts(filter.selectClauses, count) };
    let mut names = Vec::with_capacity(count);
    for clause in clauses {
        // SAFETY: `clause` 来自调用期间有效的过滤器 selectClauses。
        let name = unsafe { event_field_name(clause) }?;
        if name.is_empty() {
            return None;
        }
        names.push(name.to_owned());
    }
    Some(names)
}

unsafe fn event_field_name(clause: &UA_SimpleAttributeOperand) -> Option<&str> {
    if clause.browsePathSize != 1 || clause.browsePath.is_null() {
        return None;
    }
    // SAFETY: browsePath 按 browsePathSize 指向有效元素。
    let qualified_name = unsafe { &*clause.browsePath };
    ua::String::raw_ref(&qualified_name.name).as_str()
}

/// whereClause 资源预算：防止小型请求用重复 ElementOperand 制造指数级求值/展开。
const MAX_FILTER_ELEMENTS: usize = 64;
const MAX_FILTER_DEPTH: usize = 32;
const MAX_FILTER_EXPANDED_NODES: usize = 1024;

/// whereClause 解析错误：区分“不支持的特性”和“超出资源预算”两种状态码。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum EventWhereClauseError {
    /// 过滤器使用了不支持的操作符、字段或字段类型（沿用原有语义）。
    Unsupported,
    /// 过滤器超出元素数、深度或展开节点数预算。
    FilterNotAllowed,
}

/// 解析 `whereClause` 的受支持子集；不支持时返回 `Unsupported`，
/// 超出资源预算时返回 `FilterNotAllowed`，由调用方映射为对应状态码。
///
/// 标准 ContentFilter 以元素 0 为根，ElementOperand 只能引用后续元素（索引更大）。
/// 为兼容早期调用方，若全部元素都是独立比较且没有逻辑操作，仍按 AND 合并。
fn event_where_clause(filter: &UA_EventFilter) -> Result<EventWhereClause, EventWhereClauseError> {
    let where_clause = &filter.whereClause;
    if where_clause.elementsSize == 0 {
        return Ok(EventWhereClause {
            nodes: Vec::new(),
            legacy_and: false,
        });
    }
    if where_clause.elements.is_null() {
        return Err(EventWhereClauseError::Unsupported);
    }
    if where_clause.elementsSize > MAX_FILTER_ELEMENTS {
        return Err(EventWhereClauseError::FilterNotAllowed);
    }

    // SAFETY: open62541 保证 elements 按 elementsSize 指向有效数组。
    let elements =
        unsafe { std::slice::from_raw_parts(where_clause.elements, where_clause.elementsSize) };
    let mut nodes = Vec::with_capacity(elements.len());
    for (index, element) in elements.iter().enumerate() {
        let node = event_filter_node(element, index, elements.len())
            .ok_or(EventWhereClauseError::Unsupported)?;
        nodes.push(node);
    }
    let legacy_and = nodes
        .iter()
        .all(|node| matches!(node, FilterNode::Compare(_)));
    if !filter_within_budget(&nodes, legacy_and) {
        return Err(EventWhereClauseError::FilterNotAllowed);
    }
    Ok(EventWhereClause { nodes, legacy_and })
}

/// 按 ElementOperand 引用估算“若展开成树”的节点数与最大深度，超限返回 false。
/// ElementOperand 只引用后续元素，按索引正序传播一次即可。
fn filter_within_budget(nodes: &[FilterNode], legacy_and: bool) -> bool {
    if legacy_and || nodes.is_empty() {
        return true;
    }
    let mut expanded = vec![0usize; nodes.len()];
    let mut depth = vec![0usize; nodes.len()];
    expanded[0] = 1;
    depth[0] = 1;
    for (index, node) in nodes.iter().enumerate() {
        let weight = expanded[index];
        if weight == 0 {
            continue;
        }
        let current_depth = depth[index];
        if current_depth > MAX_FILTER_DEPTH {
            return false;
        }
        for target in node.element_targets().into_iter().flatten() {
            let Some(next_weight) = expanded.get_mut(target) else {
                return false;
            };
            *next_weight = (*next_weight).saturating_add(weight);
            let next_depth = &mut depth[target];
            *next_depth = (*next_depth).max(current_depth + 1);
        }
    }
    let expanded_nodes = expanded
        .into_iter()
        .fold(0usize, |total, weight| total.saturating_add(weight));
    expanded_nodes <= MAX_FILTER_EXPANDED_NODES
}

fn event_filter_node(
    element: &UA_ContentFilterElement,
    index: usize,
    total: usize,
) -> Option<FilterNode> {
    match element.filterOperator {
        UA_FilterOperator::UA_FILTEROPERATOR_AND | UA_FilterOperator::UA_FILTEROPERATOR_OR => {
            if element.filterOperandsSize != 2 || element.filterOperands.is_null() {
                return None;
            }
            // SAFETY: 两个操作数都由调用期间有效的过滤器持有。
            let operands = unsafe {
                std::slice::from_raw_parts(element.filterOperands, element.filterOperandsSize)
            };
            let left = event_filter_operand(&operands[0], index, total)?;
            let right = event_filter_operand(&operands[1], index, total)?;
            if element.filterOperator == UA_FilterOperator::UA_FILTEROPERATOR_AND {
                Some(FilterNode::And(left, right))
            } else {
                Some(FilterNode::Or(left, right))
            }
        }
        UA_FilterOperator::UA_FILTEROPERATOR_NOT => {
            if element.filterOperandsSize != 1 || element.filterOperands.is_null() {
                return None;
            }
            // SAFETY: 单个操作数由调用期间有效的过滤器持有。
            let operands = unsafe {
                std::slice::from_raw_parts(element.filterOperands, element.filterOperandsSize)
            };
            Some(FilterNode::Not(event_filter_operand(
                &operands[0],
                index,
                total,
            )?))
        }
        _ => event_filter_clause(element).map(FilterNode::Compare),
    }
}

fn event_filter_operand(
    operand: &UA_ExtensionObject,
    current: usize,
    total: usize,
) -> Option<FilterOperandNode> {
    // SAFETY: 操作数由调用期间有效的过滤器持有。
    if let Some(element) =
        unsafe { extension_decoded::<UA_ElementOperand>(operand, UA_TYPES_ELEMENTOPERAND) }
    {
        let index = usize::try_from(element.index).ok()?;
        if index <= current || index >= total {
            return None;
        }
        return Some(FilterOperandNode::Element(index));
    }
    // SAFETY: 操作数由调用期间有效的过滤器持有。
    if let Some(EventFilterValue::Boolean(value)) = unsafe { event_filter_value(operand) } {
        return Some(FilterOperandNode::Bool(value));
    }
    // SAFETY: 操作数由调用期间有效的过滤器持有。
    let field = unsafe { event_filter_field(operand) }?;
    Some(FilterOperandNode::BoolField(field))
}

fn event_filter_clause(element: &UA_ContentFilterElement) -> Option<EventFilterClause> {
    if element.filterOperandsSize == 0 || element.filterOperands.is_null() {
        return None;
    }
    // SAFETY: open62541 保证 filterOperands 按 filterOperandsSize 指向有效数组。
    let operands =
        unsafe { std::slice::from_raw_parts(element.filterOperands, element.filterOperandsSize) };
    let operator = match element.filterOperator {
        UA_FilterOperator::UA_FILTEROPERATOR_EQUALS => EventFilterOp::Equal,
        UA_FilterOperator::UA_FILTEROPERATOR_GREATERTHAN => EventFilterOp::GreaterThan,
        UA_FilterOperator::UA_FILTEROPERATOR_GREATERTHANOREQUAL => {
            EventFilterOp::GreaterThanOrEqual
        }
        UA_FilterOperator::UA_FILTEROPERATOR_LESSTHAN => EventFilterOp::LessThan,
        UA_FilterOperator::UA_FILTEROPERATOR_LESSTHANOREQUAL => EventFilterOp::LessThanOrEqual,
        UA_FilterOperator::UA_FILTEROPERATOR_LIKE => EventFilterOp::Like,
        UA_FilterOperator::UA_FILTEROPERATOR_BETWEEN => EventFilterOp::Between,
        UA_FilterOperator::UA_FILTEROPERATOR_INLIST => EventFilterOp::InList,
        _ => return None,
    };

    if operator == EventFilterOp::Between {
        if operands.len() != 3 {
            return None;
        }
        // SAFETY: 三个操作数都由调用期间有效的过滤器持有。
        let field = unsafe { event_filter_field(&operands[0]) }?;
        if matches!(field.as_str(), "SourceName" | "Message") {
            return None;
        }
        // SAFETY: 操作数由调用期间有效的过滤器持有。
        let min = match unsafe { event_filter_value(&operands[1]) }? {
            EventFilterValue::Number(value) => value,
            _ => return None,
        };
        // SAFETY: 操作数由调用期间有效的过滤器持有。
        let max = match unsafe { event_filter_value(&operands[2]) }? {
            EventFilterValue::Number(value) => value,
            _ => return None,
        };
        return Some(EventFilterClause {
            field,
            operator,
            value: EventFilterValue::Range(min, max),
        });
    }

    if operator == EventFilterOp::InList {
        if operands.len() < 2 {
            return None;
        }
        // SAFETY: 操作数由调用期间有效的过滤器持有。
        let field = unsafe { event_filter_field(&operands[0]) }?;
        let mut candidates = Vec::with_capacity(operands.len() - 1);
        for operand in &operands[1..] {
            // SAFETY: 操作数由调用期间有效的过滤器持有。
            let value = unsafe { event_filter_value(operand) }?;
            match (field.as_str(), &value) {
                ("Severity", EventFilterValue::Number(_)) => {}
                ("Severity", _) => return None,
                ("SourceName" | "Message", EventFilterValue::Text(_)) => {}
                ("SourceName" | "Message", _) => return None,
                _ => {}
            }
            candidates.push(value);
        }
        return Some(EventFilterClause {
            field,
            operator,
            value: EventFilterValue::List(candidates),
        });
    }

    if operands.len() != 2 {
        return None;
    }
    // SAFETY: 两个操作数都由调用期间有效的过滤器持有。
    let field = unsafe { event_filter_field(&operands[0]) }?;
    let raw_value = unsafe { event_filter_value(&operands[1]) }?;

    let value = match (operator, raw_value) {
        (EventFilterOp::Like, EventFilterValue::Text(pattern)) => {
            EventFilterValue::Like(LikePattern::parse(&pattern)?)
        }
        (EventFilterOp::Like, _) => return None,
        (_, EventFilterValue::Text(_)) if operator != EventFilterOp::Equal => return None,
        (_, EventFilterValue::Boolean(_))
        | (_, EventFilterValue::DoubleArray(_))
        | (_, EventFilterValue::Int32Array(_))
            if operator != EventFilterOp::Equal =>
        {
            return None;
        }
        (_, value) => value,
    };
    match (field.as_str(), &value) {
        ("Severity", EventFilterValue::Number(_)) => {}
        ("Severity", _) => return None,
        ("SourceName" | "Message", EventFilterValue::Text(_) | EventFilterValue::Like(_)) => {}
        ("SourceName" | "Message", _) => return None,
        _ => {}
    }
    Some(EventFilterClause {
        field,
        operator,
        value,
    })
}

unsafe fn event_filter_field(operand: &UA_ExtensionObject) -> Option<String> {
    // SAFETY: 调用方保证 operand 在调用期间有效。
    let clause = unsafe {
        extension_decoded::<UA_SimpleAttributeOperand>(operand, UA_TYPES_SIMPLEATTRIBUTEOPERAND)
    }?;
    // SAFETY: clause 来自有效的过滤器操作数。
    let name = unsafe { event_field_name(clause) }?;
    if name.is_empty() {
        return None;
    }
    Some(name.to_owned())
}

unsafe fn event_filter_value(operand: &UA_ExtensionObject) -> Option<EventFilterValue> {
    // SAFETY: 调用方保证 operand 在调用期间有效。
    let literal =
        unsafe { extension_decoded::<UA_LiteralOperand>(operand, UA_TYPES_LITERALOPERAND) }?;
    let value = &literal.value;
    if value.data.is_null() || value.type_.is_null() {
        return None;
    }
    // open62541 用非空哨兵指针表示长度为 0 的数组；不能按标量 Variant 解引用该指针。
    let is_empty_array =
        value.data.cast_const().cast::<c_void>() == unsafe { UA_EMPTY_ARRAY_SENTINEL };
    if value.arrayLength != 0 || is_empty_array {
        // SAFETY: 非空数组 Variant 的 data 指向 arrayLength 个对应类型的元素；空数组不读取 data。
        return unsafe {
            if ptr::eq(value.type_, &UA_TYPES[UA_TYPES_DOUBLE as usize]) {
                let values = if is_empty_array {
                    Vec::new()
                } else {
                    std::slice::from_raw_parts(value.data.cast::<f64>(), value.arrayLength).to_vec()
                };
                Some(EventFilterValue::DoubleArray(values))
            } else if ptr::eq(value.type_, &UA_TYPES[UA_TYPES_INT32 as usize]) {
                let values = if is_empty_array {
                    Vec::new()
                } else {
                    std::slice::from_raw_parts(value.data.cast::<i32>(), value.arrayLength).to_vec()
                };
                Some(EventFilterValue::Int32Array(values))
            } else {
                None
            }
        };
    }

    // SAFETY: 标量 Variant 的 data 指向对应类型的单值。
    unsafe {
        if ptr::eq(value.type_, &UA_TYPES[UA_TYPES_BOOLEAN as usize]) {
            return Some(EventFilterValue::Boolean(*value.data.cast::<bool>()));
        }
        if ptr::eq(value.type_, &UA_TYPES[UA_TYPES_UINT16 as usize]) {
            return Some(EventFilterValue::Number(EventNumber::Integer(i128::from(
                *value.data.cast::<u16>(),
            ))));
        }
        if ptr::eq(value.type_, &UA_TYPES[UA_TYPES_UINT32 as usize]) {
            return Some(EventFilterValue::Number(EventNumber::Integer(i128::from(
                *value.data.cast::<u32>(),
            ))));
        }
        if ptr::eq(value.type_, &UA_TYPES[UA_TYPES_INT32 as usize]) {
            return Some(EventFilterValue::Number(EventNumber::Integer(i128::from(
                *value.data.cast::<i32>(),
            ))));
        }
        if ptr::eq(value.type_, &UA_TYPES[UA_TYPES_INT64 as usize]) {
            return Some(EventFilterValue::Number(EventNumber::Integer(i128::from(
                *value.data.cast::<i64>(),
            ))));
        }
        if ptr::eq(value.type_, &UA_TYPES[UA_TYPES_FLOAT as usize]) {
            return Some(EventFilterValue::Number(EventNumber::Float(f64::from(
                *value.data.cast::<f32>(),
            ))));
        }
        if ptr::eq(value.type_, &UA_TYPES[UA_TYPES_DOUBLE as usize]) {
            return Some(EventFilterValue::Number(EventNumber::Float(
                *value.data.cast::<f64>(),
            )));
        }
        if ptr::eq(value.type_, &UA_TYPES[UA_TYPES_STRING as usize]) {
            let text = ua::String::raw_ref(&*value.data.cast::<UA_String>());
            return text
                .as_str()
                .map(|text| EventFilterValue::Text(text.to_owned()));
        }
        if ptr::eq(value.type_, &UA_TYPES[UA_TYPES_LOCALIZEDTEXT as usize]) {
            let text = ua::LocalizedText::raw_ref(&*value.data.cast::<UA_LocalizedText>());
            return text
                .text()
                .as_str()
                .map(|text| EventFilterValue::Text(text.to_owned()));
        }
    }
    None
}

unsafe fn extension_decoded<T>(operand: &UA_ExtensionObject, type_index: u32) -> Option<&T> {
    if operand.encoding != UA_ExtensionObjectEncoding::UA_EXTENSIONOBJECT_DECODED
        && operand.encoding != UA_ExtensionObjectEncoding::UA_EXTENSIONOBJECT_DECODED_NODELETE
    {
        return None;
    }
    // SAFETY: 编码为 DECODED 时 decoded 字段有效。
    let decoded = unsafe { operand.content.decoded.as_ref() };
    // SAFETY: UA_TYPES 是 open62541 的静态类型表，索引由调用方限定为已知类型。
    let expected_type = unsafe { &UA_TYPES[type_index as usize] };
    if decoded.type_ != expected_type || decoded.data.is_null() {
        return None;
    }
    // SAFETY: 类型已核对，data 指向对应类型的有效对象。
    Some(unsafe { &*decoded.data.cast::<T>() })
}

unsafe fn build_event_fields(
    names: &[String],
    record: &HistoryEventRecord,
    source_node: &ua::NodeId,
) -> Option<*mut open62541_sys::UA_Variant> {
    if names.is_empty() {
        return Some(ptr::null_mut());
    }
    let fields = unsafe {
        UA_Array_new(names.len(), &UA_TYPES[UA_TYPES_VARIANT as usize])
            .cast::<open62541_sys::UA_Variant>()
    };
    if fields.is_null() {
        return None;
    }

    for (index, name) in names.iter().enumerate() {
        let Some(variant) = event_field_variant(name, record, source_node) else {
            // SAFETY: fields 由 UA_Array_new 分配，已写入的元素会随数组清理释放。
            unsafe {
                UA_Array_delete(
                    fields.cast::<c_void>(),
                    names.len(),
                    &UA_TYPES[UA_TYPES_VARIANT as usize],
                );
            }
            return None;
        };
        // SAFETY: fields 指向 names.len() 个未初始化 Variant。
        unsafe {
            ptr::write(fields.add(index), variant.into_raw());
        }
    }
    Some(fields)
}

fn event_field_variant(
    name: &str,
    record: &HistoryEventRecord,
    source_node: &ua::NodeId,
) -> Option<ua::Variant> {
    match name {
        "EventId" => {
            let bytes = record.effective_receive_time_ns().to_be_bytes();
            Some(ua::Variant::scalar(ua::ByteString::new(&bytes)))
        }
        "EventType" => {
            let node_id = record
                .event_type
                .parse::<ua::NodeId>()
                .unwrap_or_else(|_| ua::NodeId::ns0(open62541_sys::UA_NS0ID_BASEEVENTTYPE));
            Some(ua::Variant::scalar(node_id))
        }
        "SourceNode" => Some(ua::Variant::scalar(source_node.clone())),
        "SourceName" => ua::String::new(record.effective_source_name())
            .ok()
            .map(ua::Variant::scalar),
        "Time" => ua::DateTime::try_from_unix_timestamp_nanos(record.time_ns)
            .ok()
            .map(ua::Variant::scalar),
        "ReceiveTime" => {
            ua::DateTime::try_from_unix_timestamp_nanos(record.effective_receive_time_ns())
                .ok()
                .map(ua::Variant::scalar)
        }
        "Severity" => Some(ua::Variant::scalar(ua::UInt16::new(record.severity))),
        "Message" => ua::LocalizedText::new("zh-CN", &record.message)
            .ok()
            .map(ua::Variant::scalar),
        field => {
            let Some(value) = record.extra_fields.get(field) else {
                // 未记录的自定义字段返回空 Variant，客户端解析为空串而不是让整页失败。
                return Some(ua::Variant::init());
            };
            event_field_value_variant(value)
        }
    }
}

fn event_field_value_variant(value: &EventFieldValue) -> Option<ua::Variant> {
    match value {
        EventFieldValue::Boolean(flag) => Some(ua::Variant::scalar(ua::Boolean::new(*flag))),
        EventFieldValue::Int32(number) => Some(ua::Variant::scalar(ua::Int32::new(*number))),
        EventFieldValue::Int64(number) => Some(ua::Variant::scalar(ua::Int64::new(*number))),
        EventFieldValue::Double(number) => Some(ua::Variant::scalar(ua::Double::new(*number))),
        EventFieldValue::String(text) => ua::String::new(text).ok().map(ua::Variant::scalar),
        EventFieldValue::DoubleArray(numbers) => {
            let values = numbers
                .iter()
                .map(|number| ua::Double::new(*number))
                .collect::<Vec<_>>();
            Some(ua::Variant::array(ua::Array::from_slice(&values)))
        }
        EventFieldValue::Int32Array(numbers) => {
            let values = numbers
                .iter()
                .map(|number| ua::Int32::new(*number))
                .collect::<Vec<_>>();
            Some(ua::Variant::array(ua::Array::from_slice(&values)))
        }
    }
}

unsafe extern "C" fn read_processed(
    _server: *mut UA_Server,
    context: *mut c_void,
    _session_id: *const open62541_sys::UA_NodeId,
    session_context: *mut c_void,
    _request_header: *const UA_RequestHeader,
    details: *const UA_ReadProcessedDetails,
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
    let context = unsafe { &*context.cast::<HistoryContext>() };
    let store = current_store(&context.store);
    if unsafe { reject_read_when_disabled(response, nodes_to_read_size, store.as_ref()) } {
        return;
    }
    let details = unsafe { &*details };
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
    let interval_ns = processing_interval_ns(details);

    if start_ns > end_ns {
        for index in 0..nodes_to_read_size {
            // SAFETY: 结果数组由 open62541 按 `nodes_to_read_size` 分配。
            let result = unsafe { &mut *(*response).results.add(index) };
            result.statusCode = open62541_sys::UA_STATUSCODE_BADINVALIDARGUMENT;
        }
        return;
    }
    let Some(interval_ns) = interval_ns else {
        for index in 0..nodes_to_read_size {
            // SAFETY: 结果数组由 open62541 按 `nodes_to_read_size` 分配。
            let result = unsafe { &mut *(*response).results.add(index) };
            result.statusCode = open62541_sys::UA_STATUSCODE_BADINVALIDARGUMENT;
        }
        return;
    };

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

        if context.require_auth
            && !Authorization::history_read_allowed(
                session_context,
                ua::NodeId::raw_ref(&node.nodeId),
            )
        {
            result.statusCode = open62541_sys::UA_STATUSCODE_BADUSERACCESSDENIED;
            continue;
        }

        let Some(point_id) = node_id_string(&node.nodeId) else {
            result.statusCode = open62541_sys::UA_STATUSCODE_BADNODEIDUNKNOWN;
            continue;
        };
        let Some(aggregate_id) = aggregate_type_id(details, index) else {
            result.statusCode = open62541_sys::UA_STATUSCODE_BADAGGREGATENOTSUPPORTED;
            continue;
        };
        let kind = if aggregate_id == UA_NS0ID_AGGREGATEFUNCTION_AVERAGE {
            AggregateKind::Average
        } else if aggregate_id == UA_NS0ID_AGGREGATEFUNCTION_MINIMUM {
            AggregateKind::Minimum
        } else if aggregate_id == UA_NS0ID_AGGREGATEFUNCTION_MAXIMUM {
            AggregateKind::Maximum
        } else if aggregate_id == UA_NS0ID_AGGREGATEFUNCTION_TIMEAVERAGE {
            AggregateKind::TimeAverage
        } else if aggregate_id == UA_NS0ID_AGGREGATEFUNCTION_COUNT {
            AggregateKind::Count
        } else {
            result.statusCode = open62541_sys::UA_STATUSCODE_BADAGGREGATENOTSUPPORTED;
            continue;
        };

        let (offset, anchor) = aggregate_continuation(&node.continuationPoint);
        let page = store.aggregate_page_anchored(
            &point_id,
            start_ns,
            end_ns,
            interval_ns,
            kind,
            AggregateConfig::from_details(details),
            offset,
            MAX_VALUES_PER_READ,
            anchor,
        );
        if page.samples.is_empty() {
            result.statusCode = open62541_sys::UA_STATUSCODE_GOOD;
            continue;
        }
        let values = match build_aggregate_values(&page.samples, kind) {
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
            let (anchor_start, anchor_end) = page.anchor.unwrap_or((start_ns, end_ns));
            set_aggregate_continuation(result, next_offset, anchor_start, anchor_end);
        }
        result.statusCode = open62541_sys::UA_STATUSCODE_GOOD;
    }
}

fn processing_interval_ns(details: &UA_ReadProcessedDetails) -> Option<i128> {
    let millis = details.processingInterval;
    if !millis.is_finite() || millis <= 0.0 {
        return None;
    }
    let nanos = millis * 1_000_000.0;
    if nanos >= i128::MAX as f64 {
        Some(i128::MAX)
    } else if nanos < 1.0 {
        Some(1)
    } else {
        Some(nanos.round() as i128)
    }
}

fn aggregate_type_id(details: &UA_ReadProcessedDetails, index: usize) -> Option<u32> {
    if details.aggregateType.is_null() || details.aggregateTypeSize == 0 {
        return None;
    }
    let aggregate_index = if details.aggregateTypeSize == 1 {
        0
    } else {
        index
    };
    if aggregate_index >= details.aggregateTypeSize {
        return None;
    }
    // SAFETY: 数组至少有 `aggregateTypeSize` 个有效节点。
    let node = unsafe { ua::NodeId::raw_ref(&*details.aggregateType.add(aggregate_index)) };
    node.as_numeric().map(|(_, identifier)| identifier)
}

unsafe extern "C" fn read_at_time(
    _server: *mut UA_Server,
    context: *mut c_void,
    _session_id: *const open62541_sys::UA_NodeId,
    session_context: *mut c_void,
    _request_header: *const UA_RequestHeader,
    details: *const UA_ReadAtTimeDetails,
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

    let details = unsafe { &*details };
    if details.reqTimesSize == 0 || details.reqTimes.is_null() {
        for index in 0..nodes_to_read_size {
            // SAFETY: 结果数组由 open62541 按 `nodes_to_read_size` 分配。
            let result = unsafe { &mut *(*response).results.add(index) };
            result.statusCode = open62541_sys::UA_STATUSCODE_BADINVALIDARGUMENT;
        }
        return;
    }

    // SAFETY: 参数由 open62541 在调用期间保证有效；上下文由 `install()` 持有。
    let context = unsafe { &*context.cast::<HistoryContext>() };
    let store = current_store(&context.store);
    if unsafe { reject_read_when_disabled(response, nodes_to_read_size, store.as_ref()) } {
        return;
    }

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

        if context.require_auth
            && !Authorization::history_read_allowed(
                session_context,
                ua::NodeId::raw_ref(&node.nodeId),
            )
        {
            result.statusCode = open62541_sys::UA_STATUSCODE_BADUSERACCESSDENIED;
            continue;
        }

        let Some(point_id) = node_id_string(&node.nodeId) else {
            result.statusCode = open62541_sys::UA_STATUSCODE_BADNODEIDUNKNOWN;
            continue;
        };

        let offset = continuation_offset(&node.continuationPoint).min(details.reqTimesSize);
        let end_index = offset
            .saturating_add(MAX_VALUES_PER_READ)
            .min(details.reqTimesSize);
        let mut built = Vec::with_capacity(end_index.saturating_sub(offset));
        let mut failed = false;
        for time_index in offset..end_index {
            // SAFETY: `reqTimes` 指向 `reqTimesSize` 个有效时间。
            let timestamp_ns = unsafe {
                ua::DateTime::raw_ref(&*details.reqTimes.add(time_index)).as_unix_timestamp_nanos()
            };
            match store.at_time_sample_with_origin(&point_id, timestamp_ns, details.useSimpleBounds)
            {
                Some((sample, interpolated)) => {
                    let bits = if interpolated {
                        HISTORIAN_INTERPOLATED
                    } else {
                        0
                    };
                    match build_data_value_with_bits(&sample, bits) {
                        Some(value) => built.push(value),
                        None => {
                            failed = true;
                            break;
                        }
                    }
                }
                None => built.push(no_data_value(timestamp_ns)),
            }
        }
        if failed {
            result.statusCode = open62541_sys::UA_STATUSCODE_BADINTERNALERROR;
            continue;
        }

        let built_len = built.len();
        let Some(values) = data_value_array(built) else {
            result.statusCode = open62541_sys::UA_STATUSCODE_BADOUTOFMEMORY;
            continue;
        };

        // SAFETY: `data` 是 open62541 预分配的 UA_HistoryData，数组由 UA_Array_new 分配，
        // 响应清理时会通过 UA_Array_delete 释放。
        unsafe {
            (*data).dataValuesSize = built_len;
            (*data).dataValues = values;
        }
        if end_index < details.reqTimesSize {
            set_continuation(result, end_index);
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

/// 解析聚合分页 continuation point：offset + 首次分页的起止时间锚点。
fn aggregate_continuation(raw: &open62541_sys::UA_ByteString) -> (usize, Option<(i128, i128)>) {
    let bytes = ua::ByteString::raw_ref(raw).as_bytes().unwrap_or(&[]);
    if bytes.len() != 40 {
        return (continuation_offset(raw), None);
    }
    let offset =
        usize::try_from(u64::from_be_bytes(bytes[0..8].try_into().unwrap_or([0; 8]))).unwrap_or(0);
    let start_ns = i128::from_be_bytes(bytes[8..24].try_into().unwrap_or([0; 16]));
    let end_ns = i128::from_be_bytes(bytes[24..40].try_into().unwrap_or([0; 16]));
    (offset, Some((start_ns, end_ns)))
}

/// 把下一页的偏移编码到 continuation point，由响应清理逻辑释放内存。
fn set_continuation(result: &mut UA_HistoryReadResult, offset: usize) {
    let offset = u64::try_from(offset).unwrap_or(u64::MAX);
    result.continuationPoint = ua::ByteString::new(&offset.to_be_bytes()).into_raw();
}

fn set_aggregate_continuation(
    result: &mut UA_HistoryReadResult,
    offset: usize,
    start_ns: i128,
    end_ns: i128,
) {
    let mut bytes = [0u8; 40];
    bytes[0..8].copy_from_slice(&u64::try_from(offset).unwrap_or(u64::MAX).to_be_bytes());
    bytes[8..24].copy_from_slice(&start_ns.to_be_bytes());
    bytes[24..40].copy_from_slice(&end_ns.to_be_bytes());
    result.continuationPoint = ua::ByteString::new(&bytes).into_raw();
}

fn node_id_string(node_id: &open62541_sys::UA_NodeId) -> Option<String> {
    // SAFETY: 回调收到的 NodeId 在调用期间有效。
    let node_id = ua::NodeId::raw_ref(node_id);
    let (_, identifier) = node_id.as_string()?;
    identifier.as_str().map(ToOwned::to_owned)
}

/// 构造 `UA_DataValue[]`，由响应清理逻辑通过 `UA_Array_delete` 释放。
fn build_values(samples: &[HistorySample]) -> Option<*mut UA_DataValue> {
    build_values_with_bits(samples, 0)
}

fn build_values_with_bits(samples: &[HistorySample], bits: u32) -> Option<*mut UA_DataValue> {
    // 先完成所有转换，避免分配 C 数组后因单条失败留下半初始化槽位。
    let built = samples
        .iter()
        .map(|sample| build_data_value_with_bits(sample, bits))
        .collect::<Option<Vec<_>>>()?;
    data_value_array(built)
}

fn build_aggregate_values(
    samples: &[HistorySample],
    kind: AggregateKind,
) -> Option<*mut UA_DataValue> {
    if !matches!(kind, AggregateKind::Count) {
        return build_values_with_bits(samples, HISTORIAN_CALCULATED);
    }
    // Count 聚合按规范返回 UInt32，其他聚合仍是 Double；内部样本统一存 Double，
    // 只在构造响应时按聚合类型转换。
    let built = samples
        .iter()
        .map(|sample| {
            let count = match sample.value {
                PointValue::Double(value) => {
                    u32::try_from(value.max(0.0) as u64).unwrap_or(u32::MAX)
                }
                _ => 0,
            };
            build_data_value_variant(
                sample,
                ua::Variant::scalar(ua::UInt32::new(count)),
                HISTORIAN_CALCULATED,
            )
        })
        .collect::<Vec<_>>();
    data_value_array(built)
}

fn build_data_value_with_bits(sample: &HistorySample, bits: u32) -> Option<ua::DataValue> {
    let variant = crate::data_source::point_value_variant(&sample.value)?;
    Some(build_data_value_variant(sample, variant, bits))
}

fn build_data_value_variant(
    sample: &HistorySample,
    variant: ua::Variant,
    bits: u32,
) -> ua::DataValue {
    let status = crate::data_source::PointDataSource::quality_status(sample.quality);
    let status = ua::StatusCode::from_raw(status.raw_code() | INFO_TYPE_DATAVALUE | bits);
    let mut value = ua::DataValue::new(variant).with_status(&status);
    if let Ok(timestamp) = ua::DateTime::try_from_unix_timestamp_nanos(sample.timestamp_ns) {
        value = value.with_source_timestamp(&timestamp);
    }
    value
}

fn no_data_value(timestamp_ns: i128) -> ua::DataValue {
    let mut value = ua::DataValue::new(ua::Variant::scalar(ua::Double::new(0.0)))
        .with_status(&ua::StatusCode::BADNODATA);
    if let Ok(timestamp) = ua::DateTime::try_from_unix_timestamp_nanos(timestamp_ns) {
        value = value.with_source_timestamp(&timestamp);
    }
    value
}

fn data_value_array(built: Vec<ua::DataValue>) -> Option<*mut UA_DataValue> {
    if built.is_empty() {
        return Some(ptr::null_mut());
    }
    let values = unsafe { UA_Array_new(built.len(), &UA_TYPES[UA_TYPES_DATAVALUE as usize]) }
        .cast::<UA_DataValue>();
    if values.is_null() {
        return None;
    }

    for (index, value) in built.into_iter().enumerate() {
        // SAFETY: 数组有 `built.len()` 个槽位，逐个写入拥有所有权的 DataValue。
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
        state_with_quality(value, timestamp, PointQuality::Good)
    }

    fn state_with_quality(value: f64, timestamp: SystemTime, quality: PointQuality) -> PointState {
        PointState {
            id: "Temperature".into(),
            value: PointValue::Double(value),
            quality,
            timestamp,
            received_at_mono: std::time::Instant::now(),
            received_at_wall: timestamp,
            revision: 0,
        }
    }

    #[test]
    fn at_time_interpolation_of_large_finite_doubles_stays_finite() {
        let store = HistoryStore::new(10);
        let start = UNIX_EPOCH + Duration::from_secs(1_700_000_000);
        store.record("Temperature", &state(f64::MAX, start));
        store.record(
            "Temperature",
            &state(-f64::MAX, start + Duration::from_secs(2)),
        );
        let sample = store
            .at_time_sample("Temperature", unix_nanos(start) + 1_000_000_000, false)
            .expect("应返回插值样本");
        let PointValue::Double(value) = sample.value else {
            panic!("插值结果应为 Double");
        };
        assert!(value.is_finite(), "插值结果不应为 NaN/Infinity: {value}");
        assert!(value.abs() < 1.0, "中点插值应接近 0，实际为 {value}");
    }

    #[test]
    fn like_pattern_supports_wildcards_classes_and_escaping() {
        assert!(
            LikePattern::parse("inherited-%")
                .unwrap()
                .matches("inherited-parent")
        );
        assert!(
            !LikePattern::parse("inherited-%")
                .unwrap()
                .matches("other-parent")
        );
        assert!(LikePattern::parse("_ould").unwrap().matches("would"));
        assert!(!LikePattern::parse("_ould").unwrap().matches("world"));
        assert!(LikePattern::parse("[a-c]bc").unwrap().matches("bbc"));
        assert!(!LikePattern::parse("[^a-c]bc").unwrap().matches("bbc"));
        assert!(LikePattern::parse(r"5\%").unwrap().matches("5%"));
        assert!(LikePattern::parse(r"5\_").unwrap().matches("5_"));
        assert!(LikePattern::parse("5[%]").unwrap().matches("5%"));
        assert!(LikePattern::parse("%en%").unwrap().matches("green"));
        assert!(!LikePattern::parse("Main%").unwrap().matches("main%"));
        assert!(LikePattern::parse("[").is_none());
        assert!(LikePattern::parse("[z-a]").is_none());
    }

    fn event_filter_field(name: &str) -> ua::SimpleAttributeOperand {
        ua::SimpleAttributeOperand::init()
            .with_type_definition_id(ua::NodeId::ns0(open62541_sys::UA_NS0ID_BASEEVENTTYPE))
            .with_browse_path(&[ua::QualifiedName::new(0, name)])
            .with_attribute_id(&ua::AttributeId::VALUE)
    }

    fn event_filter_record(message: &str) -> HistoryEventRecord {
        HistoryEventRecord {
            source: "Process".to_owned(),
            source_name: "DTSP Process".to_owned(),
            event_type: "i=2041".to_owned(),
            time_ns: 0,
            receive_time_ns: 0,
            severity: 0,
            message: message.to_owned(),
            extra_fields: BTreeMap::new(),
        }
    }

    #[test]
    fn event_where_clause_rejects_exponential_element_operands() {
        use open62541::{DataType as _, FilterOperand};

        let reference = |index: u32| -> Box<dyn FilterOperand> {
            Box::new(ua::ElementOperand::init().with_index(index))
        };
        // 29 个 OR(ElementOperand(i+1), ElementOperand(i+1)) + 末尾普通比较：
        // 展开成树时末节点会被复制 2^29 次，解析阶段必须在展开前拒绝。
        let mut elements: Vec<_> = (0..29u32)
            .map(|index| {
                ua::ContentFilterElement::init()
                    .with_filter_operator(ua::FilterOperator::OR)
                    .with_filter_operands(&[reference(index + 1), reference(index + 1)])
            })
            .collect();
        elements.push(
            ua::ContentFilterElement::init()
                .with_filter_operator(ua::FilterOperator::EQUALS)
                .with_filter_operands(&[
                    Box::new(event_filter_field("Message")) as Box<dyn FilterOperand>,
                    Box::new(ua::LiteralOperand::new(ua::Variant::scalar(
                        ua::String::new("x").unwrap(),
                    ))),
                ]),
        );
        let filter = ua::EventFilter::init()
            .with_where_clause(ua::ContentFilter::init().with_elements(&elements));
        // SAFETY: `to_raw_copy` 只做浅拷贝，`filter` 在调用期间保持存活。
        let raw = unsafe { open62541::DataType::to_raw_copy(&filter) };
        let started = std::time::Instant::now();
        let result = event_where_clause(&raw);
        assert_eq!(
            result.unwrap_err(),
            EventWhereClauseError::FilterNotAllowed,
            "重复引用制造指数展开的过滤器应被预算拒绝"
        );
        assert!(
            started.elapsed() < Duration::from_secs(1),
            "超预算过滤器应在有界时间内被拒绝"
        );
    }

    #[test]
    fn event_where_clause_evaluates_shared_element_operands() {
        use open62541::{DataType as _, FilterOperand};

        let reference = |index: u32| -> Box<dyn FilterOperand> {
            Box::new(ua::ElementOperand::init().with_index(index))
        };
        let equals = |message: &str| {
            ua::ContentFilterElement::init()
                .with_filter_operator(ua::FilterOperator::EQUALS)
                .with_filter_operands(&[
                    Box::new(event_filter_field("Message")) as Box<dyn FilterOperand>,
                    Box::new(ua::LiteralOperand::new(ua::Variant::scalar(
                        ua::String::new(message).unwrap(),
                    ))),
                ])
        };
        // 0: AND(1, 2)  1: OR(3, 3)  2: NOT(4)  3: Message = "x"  4: Message = "y"
        let elements = [
            ua::ContentFilterElement::init()
                .with_filter_operator(ua::FilterOperator::AND)
                .with_filter_operands(&[reference(1), reference(2)]),
            ua::ContentFilterElement::init()
                .with_filter_operator(ua::FilterOperator::OR)
                .with_filter_operands(&[reference(3), reference(3)]),
            ua::ContentFilterElement::init()
                .with_filter_operator(ua::FilterOperator::NOT)
                .with_filter_operands(&[reference(4)]),
            equals("x"),
            equals("y"),
        ];
        let filter = ua::EventFilter::init()
            .with_where_clause(ua::ContentFilter::init().with_elements(&elements));
        // SAFETY: `to_raw_copy` 只做浅拷贝，`filter` 在调用期间保持存活。
        let raw = unsafe { open62541::DataType::to_raw_copy(&filter) };
        let clause = event_where_clause(&raw).unwrap();
        assert!(clause.matches(&event_filter_record("x")));
        assert!(!clause.matches(&event_filter_record("y")));
        assert!(!clause.matches(&event_filter_record("z")));
    }

    #[test]
    fn event_where_clause_handles_empty_array_literal() {
        use open62541::{DataType as _, FilterOperand};

        let make_filter = |literal: Box<dyn FilterOperand>| {
            let element = ua::ContentFilterElement::init()
                .with_filter_operator(ua::FilterOperator::EQUALS)
                .with_filter_operands(&[Box::new(event_filter_field("Samples")), literal]);
            ua::EventFilter::init()
                .with_where_clause(ua::ContentFilter::init().with_elements(&[element]))
        };
        let double_literal: Box<dyn FilterOperand> =
            Box::new(ua::LiteralOperand::new(ua::Variant::array(ua::Array::<
                ua::Double,
            >::from_slice(
                &[]
            ))));
        let double_filter = make_filter(double_literal);
        // SAFETY: `to_raw_copy` 只做浅拷贝，`double_filter` 在调用期间保持存活。
        let raw = unsafe { open62541::DataType::to_raw_copy(&double_filter) };
        let clause = event_where_clause(&raw).unwrap();
        let mut record = event_filter_record("m");
        record.extra_fields.insert(
            "Samples".to_owned(),
            EventFieldValue::DoubleArray(Vec::new()),
        );
        assert!(clause.matches(&record));
        record.extra_fields.insert(
            "Samples".to_owned(),
            EventFieldValue::DoubleArray(vec![1.0]),
        );
        assert!(!clause.matches(&record));

        let int_literal: Box<dyn FilterOperand> =
            Box::new(ua::LiteralOperand::new(ua::Variant::array(ua::Array::<
                ua::Int32,
            >::from_slice(
                &[]
            ))));
        let int_filter = make_filter(int_literal);
        // SAFETY: `to_raw_copy` 只做浅拷贝，`int_filter` 在调用期间保持存活。
        let raw = unsafe { open62541::DataType::to_raw_copy(&int_filter) };
        let clause = event_where_clause(&raw).unwrap();
        record.extra_fields.insert(
            "Samples".to_owned(),
            EventFieldValue::Int32Array(Vec::new()),
        );
        assert!(clause.matches(&record));
    }

    #[test]
    fn event_filter_int64_comparison_keeps_precision() {
        use open62541::{DataType as _, FilterOperand};

        const LOWER: i64 = 9_007_199_254_740_992;
        const HIGHER: i64 = 9_007_199_254_740_993;

        let int_literal = |value: i64| -> Box<dyn FilterOperand> {
            Box::new(ua::LiteralOperand::new(ua::Variant::scalar(
                ua::Int64::new(value),
            )))
        };
        let make_filter = |operator: ua::FilterOperator, operands: &[Box<dyn FilterOperand>]| {
            let element = ua::ContentFilterElement::init()
                .with_filter_operator(operator)
                .with_filter_operands(operands);
            ua::EventFilter::init()
                .with_where_clause(ua::ContentFilter::init().with_elements(&[element]))
        };
        let record = |value: i64| {
            let mut record = event_filter_record("m");
            record
                .extra_fields
                .insert("Counter".to_owned(), EventFieldValue::Int64(value));
            record
        };
        let matches = |filter: &ua::EventFilter, value: i64| {
            // SAFETY: 浅拷贝只在 `filter` 存活期间使用。
            let raw = unsafe { open62541::DataType::to_raw_copy(filter) };
            event_where_clause(&raw).unwrap().matches(&record(value))
        };

        let equal = make_filter(
            ua::FilterOperator::EQUALS,
            &[Box::new(event_filter_field("Counter")), int_literal(HIGHER)],
        );
        assert!(!matches(&equal, LOWER), "Equal 不应命中相邻 Int64 值");
        assert!(matches(&equal, HIGHER), "Equal 应命中精确 Int64 值");

        let less_equal = make_filter(
            ua::FilterOperator::LESSTHANOREQUAL,
            &[Box::new(event_filter_field("Counter")), int_literal(LOWER)],
        );
        assert!(matches(&less_equal, LOWER));
        assert!(
            !matches(&less_equal, HIGHER),
            "LessThanOrEqual 不应把 HIGHER 舍入成 LOWER"
        );

        let between = make_filter(
            ua::FilterOperator::BETWEEN,
            &[
                Box::new(event_filter_field("Counter")),
                int_literal(HIGHER),
                int_literal(HIGHER),
            ],
        );
        assert!(!matches(&between, LOWER), "Between 不应命中区间外相邻值");
        assert!(matches(&between, HIGHER));

        let in_list = make_filter(
            ua::FilterOperator::INLIST,
            &[Box::new(event_filter_field("Counter")), int_literal(HIGHER)],
        );
        assert!(!matches(&in_list, LOWER), "InList 不应命中相邻 Int64 值");
        assert!(matches(&in_list, HIGHER));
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
    fn at_time_sample_simple_bounds_returns_nearest_sample() {
        let store = HistoryStore::new(10);
        let now = SystemTime::now();
        for (millis, value) in [(0, 1.0), (100, 2.0), (200, 3.0)] {
            store.record(
                "Temperature",
                &state(value, now + Duration::from_millis(millis)),
            );
        }

        let query = |millis: u64| {
            store.at_time_sample(
                "Temperature",
                unix_nanos(now + Duration::from_millis(millis)),
                true,
            )
        };
        assert_eq!(
            query(50).map(|sample| sample.value),
            Some(PointValue::Double(1.0))
        );
        assert_eq!(
            query(150).map(|sample| sample.value),
            Some(PointValue::Double(2.0))
        );
        assert_eq!(
            query(250).map(|sample| sample.value),
            Some(PointValue::Double(3.0))
        );
        assert!(
            store
                .at_time_sample("Temperature", i128::MIN, true)
                .is_none()
        );
    }

    #[test]
    fn aggregate_config_uses_quality_percentages_and_skips_bad_values() {
        let store = HistoryStore::new(10);
        let now = SystemTime::now();
        store.record("Temperature", &state(1.0, now));
        store.record(
            "Temperature",
            &state_with_quality(10.0, now + Duration::from_millis(10), PointQuality::Bad),
        );
        store.record("Temperature", &state(3.0, now + Duration::from_millis(20)));

        let start = unix_nanos(now);
        let end = unix_nanos(now + Duration::from_millis(100));
        let aggregate = |config| {
            store.aggregate_page_with_config(
                "Temperature",
                start,
                end,
                100_000_000,
                AggregateKind::Average,
                config,
                0,
                10,
            )
        };

        let uncertain = aggregate(AggregateConfig::default());
        assert_eq!(uncertain.samples[0].value, PointValue::Double(2.0));
        assert_eq!(uncertain.samples[0].quality, PointQuality::Uncertain);

        // 三段时长分别为 10ms/10ms/80ms，Bad 占 10%；按旧样本数 1/3 会误判。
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
    }

    #[test]
    fn aggregate_config_sloped_extrapolation_extends_time_average() {
        let store = HistoryStore::new(10);
        let now = SystemTime::now();
        store.record("Temperature", &state(1.0, now));
        store.record("Temperature", &state(2.0, now + Duration::from_millis(50)));

        let start = unix_nanos(now);
        let end = unix_nanos(now + Duration::from_millis(100));
        let aggregate = |use_sloped_extrapolation| {
            store.aggregate_page_with_config(
                "Temperature",
                start,
                end,
                100_000_000,
                AggregateKind::TimeAverage,
                AggregateConfig {
                    use_sloped_extrapolation,
                    ..AggregateConfig::default()
                },
                0,
                10,
            )
        };

        let stepped = aggregate(false);
        assert_eq!(stepped.samples.len(), 1);
        assert_eq!(stepped.samples[0].value, PointValue::Double(1.5));

        let sloped = aggregate(true);
        assert_eq!(sloped.samples.len(), 1);
        assert_eq!(sloped.samples[0].value, PointValue::Double(1.75));
    }

    #[test]
    fn aggregate_config_reads_details_and_server_defaults() {
        let details = UA_ReadProcessedDetails {
            aggregateConfiguration: open62541_sys::UA_AggregateConfiguration {
                useServerCapabilitiesDefaults: false,
                treatUncertainAsBad: true,
                percentDataBad: 30,
                percentDataGood: 50,
                useSlopedExtrapolation: true,
            },
            ..UA_ReadProcessedDetails::default()
        };
        let config = AggregateConfig::from_details(&details);
        assert!(config.treat_uncertain_as_bad);
        assert_eq!(config.percent_data_bad, 30);
        assert_eq!(config.percent_data_good, 50);
        assert!(config.use_sloped_extrapolation);

        let defaults = UA_ReadProcessedDetails {
            aggregateConfiguration: open62541_sys::UA_AggregateConfiguration {
                useServerCapabilitiesDefaults: true,
                treatUncertainAsBad: true,
                percentDataBad: 1,
                percentDataGood: 1,
                useSlopedExtrapolation: true,
            },
            ..UA_ReadProcessedDetails::default()
        };
        let config = AggregateConfig::from_details(&defaults);
        assert!(!config.treat_uncertain_as_bad);
        assert_eq!(config.percent_data_bad, 100);
        assert_eq!(config.percent_data_good, 100);
        assert!(!config.use_sloped_extrapolation);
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
    fn merge_from_keeps_events_with_same_time_and_message() {
        let old = HistoryStore::new(10);
        let first = HistoryEventRecord {
            source: "Process".into(),
            source_name: "DTSP Process".into(),
            event_type: "BaseEventType".into(),
            time_ns: 1_000,
            receive_time_ns: 2_000,
            severity: 600,
            message: "High".into(),
            extra_fields: BTreeMap::from([(
                "Rule".into(),
                EventFieldValue::String("First".into()),
            )]),
        };
        let second = HistoryEventRecord {
            receive_time_ns: 3_000,
            extra_fields: BTreeMap::from([(
                "Rule".into(),
                EventFieldValue::String("Second".into()),
            )]),
            ..first.clone()
        };
        old.events.lock().unwrap().extend([first.clone(), second]);

        let target = HistoryStore::new(10);
        target.events.lock().unwrap().push_back(first);
        target.merge_from(&old);

        let events = target.events.lock().unwrap();
        assert_eq!(events.len(), 2, "同一时间与消息的不同事件不能按冲突去重");
        assert!(events.iter().any(|event| event.receive_time_ns == 2_000));
        assert!(events.iter().any(|event| event.receive_time_ns == 3_000));
    }

    #[test]
    fn merge_from_preserves_in_memory_samples() {
        let old = HistoryStore::new(10);
        let now = SystemTime::now();
        old.record("Temperature", &state(1.0, now));
        old.record(
            "Pressure",
            &PointState {
                id: "Pressure".into(),
                value: PointValue::Double(2.0),
                quality: PointQuality::Good,
                timestamp: now,
                received_at_mono: std::time::Instant::now(),
                received_at_wall: now,
                revision: 0,
            },
        );

        let new = HistoryStore::new(10);
        new.merge_from(&old);

        assert_eq!(new.read("Temperature", 0, i128::MAX, 0).len(), 1);
        assert_eq!(new.read("Pressure", 0, i128::MAX, 0).len(), 1);
        assert_eq!(
            new.read("Temperature", 0, i128::MAX, 0)[0].value,
            PointValue::Double(1.0)
        );
    }

    #[test]
    fn aggregate_average_minimum_maximum() {
        let store = HistoryStore::new(10);
        let now = SystemTime::now();
        for (millis, value) in [(0, 1.0), (10, 2.0), (100, 3.0), (110, 4.0)] {
            store.record(
                "Temperature",
                &state(value, now + Duration::from_millis(millis)),
            );
        }

        let start = unix_nanos(now);
        let end = unix_nanos(now + Duration::from_millis(200));
        let samples = store.aggregate(
            "Temperature",
            start,
            end,
            100_000_000,
            AggregateKind::Average,
        );
        assert_eq!(samples.len(), 2);
        assert_eq!(samples[0].value, PointValue::Double(1.5));
        assert_eq!(samples[1].value, PointValue::Double(3.5));

        let unbounded = store.aggregate(
            "Temperature",
            i128::MIN,
            i128::MAX,
            100_000_000,
            AggregateKind::Average,
        );
        assert_eq!(unbounded.len(), 2, "无边界请求应使用首尾样本");

        let minimum = store.aggregate(
            "Temperature",
            start,
            end,
            100_000_000,
            AggregateKind::Minimum,
        );
        assert_eq!(minimum[0].value, PointValue::Double(1.0));
        assert_eq!(minimum[1].value, PointValue::Double(3.0));

        let maximum = store.aggregate(
            "Temperature",
            start,
            end,
            100_000_000,
            AggregateKind::Maximum,
        );
        assert_eq!(maximum[0].value, PointValue::Double(2.0));
        assert_eq!(maximum[1].value, PointValue::Double(4.0));

        let time_average = store.aggregate(
            "Temperature",
            start,
            end,
            100_000_000,
            AggregateKind::TimeAverage,
        );
        assert_eq!(time_average.len(), 2);
        assert_eq!(time_average[0].value, PointValue::Double(1.9));
        assert_eq!(time_average[1].value, PointValue::Double(3.9));

        let count = store.aggregate("Temperature", start, end, 100_000_000, AggregateKind::Count);
        assert_eq!(count[0].value, PointValue::Double(2.0));
        assert_eq!(count[1].value, PointValue::Double(2.0));

        let first = store.aggregate_page(
            "Temperature",
            start,
            end,
            100_000_000,
            AggregateKind::Average,
            0,
            1,
        );
        assert_eq!(first.samples.len(), 1);
        assert_eq!(first.next_offset, Some(1));
        let second = store.aggregate_page(
            "Temperature",
            start,
            end,
            100_000_000,
            AggregateKind::Average,
            first.next_offset.unwrap(),
            1,
        );
        assert_eq!(second.samples.len(), 1);
        assert_eq!(second.next_offset, None);
    }

    #[test]
    fn aggregate_quality_uses_time_duration() {
        let config = AggregateConfig {
            percent_data_bad: 30,
            percent_data_good: 50,
            ..AggregateConfig::default()
        };
        assert_eq!(
            config.quality(3_000_000_000, 1_000_000_000, 4_000_000_000),
            PointQuality::Good,
            "Bad 时长 25% 未达到 30%，应按时间判为 Good"
        );
        assert_eq!(
            config.quality(2_000_000_000, 2_000_000_000, 4_000_000_000),
            PointQuality::Bad
        );
    }

    #[test]
    fn aggregate_page_keeps_anchor_bucket_grid() {
        let store = HistoryStore::new(10);
        let anchor_start = unix_nanos(SystemTime::now());
        let anchor_end = anchor_start + 300_000_000;
        store.record(
            "Temperature",
            &state(
                5.0,
                SystemTime::UNIX_EPOCH + Duration::from_nanos(anchor_start as u64 + 150_000_000),
            ),
        );

        let anchored = store.aggregate_page_anchored(
            "Temperature",
            i128::MIN,
            i128::MAX,
            100_000_000,
            AggregateKind::Average,
            AggregateConfig::default(),
            1,
            1,
            Some((anchor_start, anchor_end)),
        );
        assert_eq!(anchored.samples.len(), 1);
        assert_eq!(anchored.samples[0].timestamp_ns, anchor_start + 100_000_000);
        assert_eq!(anchored.samples[0].value, PointValue::Double(5.0));
        assert_eq!(anchored.anchor, Some((anchor_start, anchor_end)));

        let drifted = store.aggregate_page_anchored(
            "Temperature",
            i128::MIN,
            i128::MAX,
            100_000_000,
            AggregateKind::Average,
            AggregateConfig::default(),
            1,
            1,
            None,
        );
        assert!(
            drifted.samples.is_empty(),
            "未带锚点时第二页会按当前首样本重新对齐，示例应落在空桶"
        );
    }

    #[test]
    fn delete_on_enabled_point_without_samples_succeeds() {
        let config = comm_points::HistoryConfig::default();
        let store = HistoryStore::from_config(
            &config,
            vec![history_point("Temperature", None, None)],
            Path::new("."),
        )
        .expect("创建历史");
        assert_eq!(
            store.delete_range("Temperature", 0, i128::MAX),
            open62541_sys::UA_STATUSCODE_GOOD
        );
        assert_eq!(
            store.delete_modified_range("Temperature", 0, i128::MAX),
            open62541_sys::UA_STATUSCODE_GOOD
        );
        assert_eq!(
            store.delete_range("Missing", 0, i128::MAX),
            open62541_sys::UA_STATUSCODE_BADNODEIDUNKNOWN
        );
        assert_eq!(
            store.delete_modified_range("Missing", 0, i128::MAX),
            open62541_sys::UA_STATUSCODE_BADNODEIDUNKNOWN
        );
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

        let aggregated = store.aggregate(
            "Temperature",
            i128::MIN,
            i128::MAX,
            1_000_000_000,
            AggregateKind::Count,
        );
        assert_eq!(aggregated.len(), 1, "聚合结果不应包含过期样本");
        assert_eq!(aggregated[0].value, PointValue::Double(1.0));
    }

    #[test]
    fn aggregate_skips_large_empty_bucket_ranges() {
        let store = HistoryStore::new(10);
        let now = SystemTime::now();
        let now_ns = unix_nanos(now);
        store.record("Temperature", &state(2.5, now));
        let start_ns = now_ns - 10_000_000_000_000_000;
        let end_ns = now_ns + 10_000_000_000_000_000;
        let interval_ns = 1_000_000;

        let count = store.aggregate_page(
            "Temperature",
            start_ns,
            end_ns,
            interval_ns,
            AggregateKind::Count,
            0,
            10,
        );
        assert_eq!(count.samples.len(), 1);
        assert_eq!(count.samples[0].timestamp_ns, now_ns);
        assert_eq!(count.samples[0].value, PointValue::Double(1.0));
        assert_eq!(count.next_offset, None);

        let time_average = store.aggregate_page(
            "Temperature",
            start_ns,
            end_ns,
            interval_ns,
            AggregateKind::TimeAverage,
            0,
            10,
        );
        assert_eq!(time_average.samples.len(), 10);
        assert_eq!(time_average.samples[0].timestamp_ns, now_ns);
        assert_eq!(time_average.samples[0].value, PointValue::Double(2.5));
        assert_eq!(
            time_average.next_offset,
            Some((10_000_000_000_000_000i128 / interval_ns) as usize + 10)
        );
    }

    #[test]
    fn future_history_update_does_not_block_live_records() {
        let config = comm_points::HistoryConfig {
            sample_interval_ms: Some(1_000),
            ..comm_points::HistoryConfig::default()
        };
        let store = HistoryStore::from_config(
            &config,
            vec![history_point("Temperature", None, None)],
            Path::new("."),
        )
        .expect("创建历史");
        let now = SystemTime::now();
        let future = unix_nanos(now + Duration::from_secs(3_600));
        assert_eq!(
            store.apply_update(
                "Temperature",
                future,
                PointValue::Double(9.0),
                PointQuality::Good,
                HistoryUpdateType::Insert,
                "operator",
            ),
            open62541_sys::UA_STATUSCODE_GOOD
        );
        store.record("Temperature", &state(1.0, now + Duration::from_millis(10)));
        let samples = store.read("Temperature", 0, i128::MAX, 0);
        assert_eq!(samples.len(), 2);
        assert!(samples[0].timestamp_ns < samples[1].timestamp_ns);
    }

    #[test]
    fn history_update_rejects_mismatched_value_type() {
        let config = comm_points::HistoryConfig::default();
        let store = HistoryStore::from_config(
            &config,
            vec![history_point("Temperature", None, None)],
            Path::new("."),
        )
        .expect("创建历史");
        let timestamp = unix_nanos(SystemTime::now());
        assert_eq!(
            store.apply_update(
                "Temperature",
                timestamp,
                PointValue::String("wrong".into()),
                PointQuality::Good,
                HistoryUpdateType::Insert,
                "operator",
            ),
            open62541_sys::UA_STATUSCODE_BADTYPEMISMATCH
        );
        assert_eq!(store.len("Temperature"), 0);
        assert_eq!(
            store.apply_update(
                "Temperature",
                timestamp,
                PointValue::Double(1.5),
                PointQuality::Good,
                HistoryUpdateType::Insert,
                "operator",
            ),
            open62541_sys::UA_STATUSCODE_GOOD
        );
        assert_eq!(store.len("Temperature"), 1);
    }

    #[test]
    fn history_update_rejects_embedded_nul_string() {
        let mut raw = open62541_sys::UA_String {
            length: 0,
            data: std::ptr::null_mut(),
        };
        let status = unsafe { open62541_sys::UA_ByteString_allocBuffer(&mut raw, 3) };
        assert_eq!(status, open62541_sys::UA_STATUSCODE_GOOD);
        unsafe {
            std::ptr::copy_nonoverlapping(b"a\0b".as_ptr(), raw.data, 3);
        }
        let string = unsafe { <ua::String as open62541::DataType>::from_raw(raw) };
        let variant = ua::Variant::scalar(string);
        assert!(
            point_value_from_variant(&variant).is_none(),
            "HistoryUpdate 写入含 NUL 的字符串应被拒绝"
        );
    }

    #[test]
    fn retention_excludes_expired_events() {
        let store = HistoryStore::with_retention(10, Some(Duration::from_secs(1)));
        let now = unix_nanos(SystemTime::now());
        store.record_event(
            "Process",
            "DTSP Process",
            600,
            "old-write",
            now - 2_000_000_000,
        );
        store.record_event("Process", "DTSP Process", 600, "fresh", now);
        {
            let mut events = store.events.lock().unwrap();
            events.push_back(HistoryEventRecord {
                source: "Process".into(),
                source_name: "DTSP Process".into(),
                event_type: String::new(),
                time_ns: now - 2_000_000_000,
                receive_time_ns: now,
                severity: 600,
                message: "old-read".into(),
                extra_fields: BTreeMap::new(),
            });
        }

        let page = store.read_event_page("Process", 0, i128::MAX, 0, 0, None);
        assert_eq!(page.events.len(), 1, "过期事件写入与读取都应排除");
        assert_eq!(page.events[0].message, "fresh");
    }

    fn history_point(
        id: &str,
        sample_interval_ms: Option<u64>,
        deadband: Option<f64>,
    ) -> HistoryPointConfig {
        HistoryPointConfig {
            id: id.into(),
            data_type: comm_points::PointDataType::Double,
            sample_interval_ms,
            deadband,
        }
    }

    fn stored(timestamp_ns: i128) -> StoredSample {
        StoredSample {
            point_id: "Temperature".into(),
            timestamp_ns,
            value: PointValue::Double(timestamp_ns as f64),
            quality: PointQuality::Good,
            modification: None,
        }
    }

    #[test]
    fn queue_drops_oldest_when_full() {
        let queue = HistoryQueue::new(2);
        assert!(queue.push(HistoryCommand::Sample(stored(1))).is_none());
        assert!(queue.push(HistoryCommand::Sample(stored(2))).is_none());
        assert_eq!(queue.push(HistoryCommand::Sample(stored(3))), Some(1));
        assert_eq!(queue.len(), 2);
        assert_eq!(queue.dropped(), 1);

        assert!(matches!(
            queue.pop(),
            Some(HistoryCommand::Sample(StoredSample {
                timestamp_ns: 2,
                ..
            }))
        ));
        assert!(matches!(
            queue.pop(),
            Some(HistoryCommand::Sample(StoredSample {
                timestamp_ns: 3,
                ..
            }))
        ));
    }

    #[test]
    fn point_filter_skips_disabled_points() {
        let config = comm_points::HistoryConfig::default();
        let store = HistoryStore::from_config(
            &config,
            vec![history_point("Temperature", None, None)],
            Path::new("."),
        )
        .expect("创建历史");
        let now = SystemTime::now();
        store.record("Temperature", &state(1.0, now));
        store.record("Pressure", &state(2.0, now));

        assert_eq!(store.len("Temperature"), 1);
        assert_eq!(store.len("Pressure"), 0);
    }

    #[test]
    fn sample_interval_limits_records() {
        let config = comm_points::HistoryConfig {
            sample_interval_ms: Some(100),
            ..comm_points::HistoryConfig::default()
        };
        let store = HistoryStore::from_config(
            &config,
            vec![history_point("Temperature", None, None)],
            Path::new("."),
        )
        .expect("创建历史");
        let now = SystemTime::now();
        for millis in [0, 50, 100, 150] {
            store.record(
                "Temperature",
                &state(millis as f64, now + Duration::from_millis(millis)),
            );
        }

        let samples = store.read("Temperature", 0, i128::MAX, 0);
        assert_eq!(samples.len(), 2);
        assert_eq!(samples[0].value, PointValue::Double(0.0));
        assert_eq!(samples[1].value, PointValue::Double(100.0));
    }

    #[test]
    fn point_sample_interval_overrides_global() {
        let config = comm_points::HistoryConfig {
            sample_interval_ms: Some(1000),
            ..comm_points::HistoryConfig::default()
        };
        let store = HistoryStore::from_config(
            &config,
            vec![
                history_point("Temperature", Some(100), None),
                history_point("Pressure", None, None),
            ],
            Path::new("."),
        )
        .expect("创建历史");
        let now = SystemTime::now();
        for (point_id, millis) in [
            ("Temperature", 0),
            ("Temperature", 50),
            ("Temperature", 100),
            ("Pressure", 0),
            ("Pressure", 500),
            ("Pressure", 1000),
        ] {
            let mut state = state(1.0, now + Duration::from_millis(millis));
            state.id = point_id.into();
            store.record(point_id, &state);
        }

        assert_eq!(store.len("Temperature"), 2, "点位间隔 100ms");
        assert_eq!(store.len("Pressure"), 2, "继承全局间隔 1000ms");
    }

    #[test]
    fn deadband_suppresses_small_numeric_changes() {
        let store = HistoryStore::from_config(
            &comm_points::HistoryConfig::default(),
            vec![history_point("Temperature", None, Some(1.0))],
            Path::new("."),
        )
        .expect("创建历史");
        let now = SystemTime::now();
        for (index, (value, quality)) in [
            (10.0, PointQuality::Good),
            (10.5, PointQuality::Good),
            (11.0, PointQuality::Good),
            (11.2, PointQuality::Good),
            (11.2, PointQuality::Bad),
        ]
        .into_iter()
        .enumerate()
        {
            let mut state = state(value, now + Duration::from_millis(index as u64 * 10));
            state.quality = quality;
            store.record("Temperature", &state);
        }

        let samples = store.read("Temperature", 0, i128::MAX, 0);
        assert_eq!(samples.len(), 3);
        assert_eq!(samples[0].value, PointValue::Double(10.0));
        assert_eq!(samples[1].value, PointValue::Double(11.0));
        assert_eq!(samples[2].value, PointValue::Double(11.2));
        assert_eq!(samples[2].quality, PointQuality::Bad);
    }

    #[test]
    fn deadband_ignores_non_numeric_values() {
        let store = HistoryStore::from_config(
            &comm_points::HistoryConfig::default(),
            vec![history_point("Temperature", None, Some(100.0))],
            Path::new("."),
        )
        .expect("创建历史");
        let now = SystemTime::now();
        for (index, value) in ["a", "b"].into_iter().enumerate() {
            let mut state = state(0.0, now + Duration::from_millis(index as u64 * 10));
            state.value = PointValue::String(value.into());
            store.record("Temperature", &state);
        }

        assert_eq!(store.len("Temperature"), 2);
    }

    #[test]
    fn disabled_store_records_nothing() {
        let config = comm_points::HistoryConfig {
            enabled: false,
            ..comm_points::HistoryConfig::default()
        };
        let store =
            HistoryStore::from_config(&config, Vec::<HistoryPointConfig>::new(), Path::new("."))
                .expect("创建内存历史");
        store.record("Temperature", &state(1.0, SystemTime::now()));

        assert!(!store.enabled());
        assert_eq!(store.len("Temperature"), 0);
    }

    #[test]
    fn sqlite_schema_adds_modification_columns() {
        let dir = std::env::temp_dir().join(format!(
            "opcua-history-migrate-{}-{}",
            std::process::id(),
            unix_nanos(SystemTime::now())
        ));
        fs::create_dir_all(&dir).expect("创建临时目录");
        let path = dir.join("history.sqlite3");
        let value_json = serde_json::to_string(&PointValue::Double(42.0)).unwrap();
        {
            let connection = Connection::open(&path).expect("创建旧表");
            connection
                .execute_batch(
                    "CREATE TABLE history_samples (
                        id INTEGER PRIMARY KEY AUTOINCREMENT,
                        point_id TEXT NOT NULL,
                        timestamp_ns INTEGER NOT NULL,
                        value_json TEXT NOT NULL,
                        quality INTEGER NOT NULL
                    );",
                )
                .expect("旧表结构");
            connection
                .execute(
                    "INSERT INTO history_samples (point_id, timestamp_ns, value_json, quality)
                     VALUES (?1, ?2, ?3, ?4)",
                    params!["Temperature", to_sqlite_ns(1_000), value_json, 0u8],
                )
                .expect("旧样本");
        }

        let config = comm_points::HistoryConfig {
            sqlite_path: Some("history.sqlite3".into()),
            ..comm_points::HistoryConfig::default()
        };
        let store = HistoryStore::from_config(
            &config,
            vec![history_point("Temperature", None, None)],
            &dir,
        )
        .expect("迁移旧表");
        let samples = store.read("Temperature", 0, i128::MAX, 0);
        assert_eq!(samples.len(), 1);
        assert_eq!(samples[0].value, PointValue::Double(42.0));
        drop(store);

        let connection = Connection::open(&path).expect("复查表结构");
        let columns = connection
            .prepare("PRAGMA table_info(history_samples)")
            .unwrap()
            .query_map([], |row| row.get::<_, String>(1))
            .unwrap()
            .collect::<rusqlite::Result<Vec<_>>>()
            .unwrap();
        for name in ["update_type", "modification_time_ns", "user_name"] {
            assert!(columns.iter().any(|column| column == name), "缺少列 {name}");
        }
        drop(connection);
        fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn sqlite_round_trips_latest_samples() {
        let dir = std::env::temp_dir().join(format!(
            "opcua-history-{}-{}",
            std::process::id(),
            unix_nanos(SystemTime::now())
        ));
        fs::create_dir_all(&dir).expect("创建临时目录");
        let config = comm_points::HistoryConfig {
            capacity: 2,
            sqlite_path: Some("history.sqlite3".into()),
            ..comm_points::HistoryConfig::default()
        };
        let now = SystemTime::now();

        {
            let store = HistoryStore::from_config(
                &config,
                vec![history_point("Temperature", None, None)],
                &dir,
            )
            .expect("创建 SQLite 历史");
            for value in 0..3 {
                store.record(
                    "Temperature",
                    &state(value as f64, now + Duration::from_millis(value)),
                );
            }
        }

        let store = HistoryStore::from_config(
            &config,
            vec![history_point("Temperature", None, None)],
            &dir,
        )
        .expect("重新打开 SQLite 历史");
        let samples = store.read("Temperature", 0, i128::MAX, 0);
        assert_eq!(samples.len(), 2);
        assert_eq!(samples[0].value, PointValue::Double(1.0));
        assert_eq!(samples[1].value, PointValue::Double(2.0));

        drop(store);
        fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn sqlite_capacity_prune_keeps_latest_timestamps_after_backfill() {
        let dir = std::env::temp_dir().join(format!(
            "opcua-history-backfill-{}-{}",
            std::process::id(),
            unix_nanos(SystemTime::now())
        ));
        fs::create_dir_all(&dir).expect("创建临时目录");
        let config = comm_points::HistoryConfig {
            capacity: 3,
            sqlite_path: Some("history.sqlite3".into()),
            ..comm_points::HistoryConfig::default()
        };
        let now = SystemTime::now();
        let expected;
        {
            let store = HistoryStore::from_config(
                &config,
                vec![history_point("Temperature", None, None)],
                &dir,
            )
            .expect("创建 SQLite 历史");
            for (offset_ms, value) in [(0, 1.0), (1_000, 2.0), (2_000, 3.0)] {
                store.record(
                    "Temperature",
                    &state(value, now + Duration::from_millis(offset_ms)),
                );
            }
            for (offset_ms, value) in [(-1_000, 0.0), (1_500, 4.0)] {
                assert_eq!(
                    store.apply_update(
                        "Temperature",
                        unix_nanos(now) + i128::from(offset_ms) * 1_000_000,
                        PointValue::Double(value),
                        PointQuality::Good,
                        HistoryUpdateType::Insert,
                        "operator",
                    ),
                    open62541_sys::UA_STATUSCODE_GOOD
                );
            }
            expected = store
                .read("Temperature", 0, i128::MAX, 0)
                .into_iter()
                .map(|sample| sample.value)
                .collect::<Vec<_>>();
            assert_eq!(
                expected,
                vec![
                    PointValue::Double(2.0),
                    PointValue::Double(4.0),
                    PointValue::Double(3.0),
                ]
            );
        }

        let store = HistoryStore::from_config(
            &config,
            vec![history_point("Temperature", None, None)],
            &dir,
        )
        .expect("重新打开 SQLite 历史");
        let restored = store
            .read("Temperature", 0, i128::MAX, 0)
            .into_iter()
            .map(|sample| sample.value)
            .collect::<Vec<_>>();
        assert_eq!(restored, expected, "重启后应按时间戳保留同一窗口");

        drop(store);
        fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn path_switch_drains_old_writer_and_persists_merged_history() {
        let dir = std::env::temp_dir().join(format!(
            "opcua-history-switch-{}-{}",
            std::process::id(),
            unix_nanos(SystemTime::now())
        ));
        fs::create_dir_all(&dir).expect("创建临时目录");
        let points = || vec![history_point("Temperature", None, None)];
        let config_a = comm_points::HistoryConfig {
            capacity: 100,
            sqlite_path: Some("a.sqlite3".into()),
            ..comm_points::HistoryConfig::default()
        };
        let config_b = comm_points::HistoryConfig {
            capacity: 100,
            sqlite_path: Some("b.sqlite3".into()),
            ..comm_points::HistoryConfig::default()
        };
        let now = SystemTime::now();

        let store_a = HistoryStore::from_config(&config_a, points(), &dir).expect("创建旧库");
        for value in 0..5 {
            store_a.record(
                "Temperature",
                &state(value as f64, now + Duration::from_millis(value)),
            );
        }
        store_a.record_event("Process", "DTSP Process", 600, "high", unix_nanos(now));
        // 对一条样本做 Replace，验证修改类型/用户也随路径切换持久化。
        let replaced_ts = unix_nanos(now + Duration::from_millis(2));
        assert_eq!(
            store_a.apply_update(
                "Temperature",
                replaced_ts,
                PointValue::Double(42.0),
                PointQuality::Good,
                HistoryUpdateType::Replace,
                "operator",
            ),
            open62541_sys::UA_STATUSCODE_GOOD
        );

        // 路径切换：旧库可能尚未落盘，merge_from 负责把内存窗口保留到新库。
        let store_b = HistoryStore::from_config(&config_b, points(), &dir).expect("创建新库");
        store_b.merge_from(&store_a);
        assert_eq!(store_b.read("Temperature", 0, i128::MAX, 0).len(), 5);
        assert_eq!(store_b.events.lock().unwrap().len(), 1);

        // 旧 writer 在 Drop 时排空队列：紧接 record 之后切换也不丢写入（无竞态）。
        drop(store_a);
        let conn_a = Connection::open(dir.join("a.sqlite3")).expect("打开旧库");
        let samples_a: i64 = conn_a
            .query_row("SELECT COUNT(*) FROM history_samples", [], |row| row.get(0))
            .expect("旧库样本计数");
        let events_a: i64 = conn_a
            .query_row("SELECT COUNT(*) FROM history_events", [], |row| row.get(0))
            .expect("旧库事件计数");
        assert_eq!(samples_a, 5, "旧 writer 应排空全部样本");
        assert_eq!(events_a, 1, "旧 writer 应排空全部事件");
        drop(conn_a);

        // 合并进新库内存的历史应同步落盘到新库，重启后不丢失。
        drop(store_b);
        let store_b2 = HistoryStore::from_config(&config_b, points(), &dir).expect("重开新库");
        assert_eq!(
            store_b2.read("Temperature", 0, i128::MAX, 0).len(),
            5,
            "路径切换后合并的样本应持久化到新库"
        );
        assert_eq!(
            store_b2.events.lock().unwrap().len(),
            1,
            "路径切换后合并的事件应持久化到新库"
        );
        let replaced = store_b2
            .read("Temperature", 0, i128::MAX, 0)
            .into_iter()
            .find(|sample| sample.timestamp_ns == replaced_ts)
            .expect("Replace 样本应保留");
        assert_eq!(replaced.value, PointValue::Double(42.0));
        let modifications = store_b2.modifications.lock().unwrap();
        let modification = modifications
            .get(&("Temperature".to_string(), replaced_ts))
            .expect("修改元信息应随路径切换持久化");
        assert!(matches!(
            modification.update_type,
            HistoryUpdateType::Replace
        ));
        assert_eq!(modification.user_name, "operator");
        drop(modifications);
        drop(store_b2);
        fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn event_capacity_is_per_source() {
        let store = HistoryStore::new(3);
        let now = SystemTime::now();
        for index in 0..5 {
            store.record_event(
                "Process",
                "DTSP Process",
                600,
                &format!("p{index}"),
                unix_nanos(now + Duration::from_millis(index)),
            );
        }
        for index in 0..2 {
            store.record_event(
                "Reactor",
                "DTSP Reactor",
                900,
                &format!("r{index}"),
                unix_nanos(now + Duration::from_millis(index)),
            );
        }

        let process = store.read_event_page("Process", 0, i128::MAX, 0, 0, None);
        assert_eq!(process.events.len(), 3, "单源应保留 capacity 条");
        assert_eq!(process.events[0].message, "p2", "应淘汰该源最旧的记录");
        // 另一事件源不受单源风暴影响。
        let reactor = store.read_event_page("Reactor", 0, i128::MAX, 0, 0, None);
        assert_eq!(reactor.events.len(), 2);
        assert_eq!(store.events.lock().unwrap().len(), 5);
    }

    #[test]
    fn delete_legacy_event_by_event_id_removes_sqlite_row() {
        let dir = std::env::temp_dir().join(format!(
            "opcua-history-legacy-delete-{}-{}",
            std::process::id(),
            unix_nanos(SystemTime::now())
        ));
        fs::create_dir_all(&dir).expect("创建临时目录");
        let event_time_ns = unix_nanos(SystemTime::now());
        {
            // 旧库没有 receive_time_ns 列，迁移后该列为 0，EventId 回退用 Time 编码。
            let connection = Connection::open(dir.join("history.sqlite3")).expect("创建旧库连接");
            connection
                .execute_batch(&format!(
                    "CREATE TABLE history_events (
                        id INTEGER PRIMARY KEY AUTOINCREMENT,
                        source TEXT NOT NULL,
                        timestamp_ns INTEGER NOT NULL,
                        severity INTEGER NOT NULL,
                        message TEXT NOT NULL
                    );
                    INSERT INTO history_events (source, timestamp_ns, severity, message)
                    VALUES ('Process', {event_time_ns}, 600, 'legacy');"
                ))
                .expect("写入旧库事件");
        }
        let config = comm_points::HistoryConfig {
            capacity: 10,
            sqlite_path: Some("history.sqlite3".into()),
            ..comm_points::HistoryConfig::default()
        };
        let points = || vec![history_point("Temperature", None, None)];
        {
            let store = HistoryStore::from_config(&config, points(), &dir).expect("迁移旧库");
            let page = store.read_event_page("Process", 0, i128::MAX, 0, 0, None);
            assert_eq!(page.events.len(), 1);
            assert_eq!(
                page.events[0].effective_receive_time_ns(),
                event_time_ns,
                "旧行 EventId 应回退用 Time 编码"
            );
            let removed = store.delete_events("Process", &[event_time_ns]);
            assert!(removed.contains(&event_time_ns), "内存中应删除该事件");
        }

        let store = HistoryStore::from_config(&config, points(), &dir).expect("重开 SQLite 历史");
        let page = store.read_event_page("Process", 0, i128::MAX, 0, 0, None);
        assert!(page.events.is_empty(), "重启后旧事件不应复活");
        drop(store);
        fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn sqlite_migrates_legacy_events_without_event_type_column() {
        let dir = std::env::temp_dir().join(format!(
            "opcua-history-legacy-event-type-{}-{}",
            std::process::id(),
            unix_nanos(SystemTime::now())
        ));
        fs::create_dir_all(&dir).expect("创建临时目录");
        {
            let connection = Connection::open(dir.join("history.sqlite3")).expect("创建旧库连接");
            connection
                .execute_batch(
                    "CREATE TABLE history_events (
                        id INTEGER PRIMARY KEY AUTOINCREMENT,
                        source TEXT NOT NULL,
                        source_name TEXT NOT NULL DEFAULT '',
                        timestamp_ns INTEGER NOT NULL,
                        receive_time_ns INTEGER NOT NULL DEFAULT 0,
                        severity INTEGER NOT NULL,
                        message TEXT NOT NULL,
                        extra_fields_json TEXT NOT NULL DEFAULT '{}'
                    );
                    INSERT INTO history_events
                        (source, source_name, timestamp_ns, receive_time_ns, severity, message)
                    VALUES ('Process', 'DTSP Process', 100, 100, 600, 'legacy');",
                )
                .expect("写入旧库事件");
        }
        let config = comm_points::HistoryConfig {
            capacity: 10,
            sqlite_path: Some("history.sqlite3".into()),
            ..comm_points::HistoryConfig::default()
        };
        let points = || vec![history_point("Temperature", None, None)];
        let store = HistoryStore::from_config(&config, points(), &dir).expect("迁移旧库");
        let page = store.read_event_page("Process", 0, i128::MAX, 0, 0, None);
        assert_eq!(page.events.len(), 1);
        assert_eq!(page.events[0].event_type, "");
        let field = event_field_variant("EventType", &page.events[0], &ua::NodeId::ns0(2041))
            .and_then(|variant| variant.to_scalar::<ua::NodeId>())
            .expect("旧事件 EventType 应回退 BaseEventType");
        assert_eq!(
            field,
            ua::NodeId::ns0(open62541_sys::UA_NS0ID_BASEEVENTTYPE)
        );
        drop(store);
        fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn event_history_preserves_custom_event_type_through_sqlite() {
        let dir = std::env::temp_dir().join(format!(
            "opcua-history-event-type-{}-{}",
            std::process::id(),
            unix_nanos(SystemTime::now())
        ));
        fs::create_dir_all(&dir).expect("创建临时目录");
        let config = comm_points::HistoryConfig {
            capacity: 10,
            sqlite_path: Some("history.sqlite3".into()),
            ..comm_points::HistoryConfig::default()
        };
        let points = || vec![history_point("Temperature", None, None)];
        let custom_type = ua::NodeId::string(2, "ProcessAlarm");
        let now = unix_nanos(SystemTime::now());

        {
            let store =
                HistoryStore::from_config(&config, points(), &dir).expect("创建 SQLite 历史");
            store.record_event_with_fields(
                "Process",
                "DTSP Process",
                600,
                "high",
                now,
                &custom_type,
                BTreeMap::new(),
            );
        }

        let store = HistoryStore::from_config(&config, points(), &dir).expect("重开 SQLite 历史");
        let page = store.read_event_page("Process", 0, i128::MAX, 0, 0, None);
        assert_eq!(page.events.len(), 1);
        assert_eq!(page.events[0].event_type, custom_type.to_string());
        let field = event_field_variant("EventType", &page.events[0], &custom_type)
            .and_then(|variant| variant.to_scalar::<ua::NodeId>())
            .expect("EventType 字段应为 NodeId");
        assert_eq!(field.to_string(), custom_type.to_string());

        // 旧库没有 event_type 值时应回退 BaseEventType。
        let legacy = HistoryEventRecord {
            event_type: String::new(),
            ..event_filter_record("legacy")
        };
        let field = event_field_variant("EventType", &legacy, &custom_type)
            .and_then(|variant| variant.to_scalar::<ua::NodeId>())
            .expect("旧库 EventType 应回退 BaseEventType");
        assert_eq!(
            field,
            ua::NodeId::ns0(open62541_sys::UA_NS0ID_BASEEVENTTYPE)
        );
        drop(store);
        fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn int64_deadband_keeps_precision_beyond_f64_range() {
        let config = comm_points::HistoryConfig::default();
        let store = HistoryStore::from_config(
            &config,
            vec![HistoryPointConfig {
                id: "Counter".into(),
                data_type: comm_points::PointDataType::Int64,
                sample_interval_ms: None,
                deadband: Some(0.5),
            }],
            Path::new("."),
        )
        .expect("创建历史");
        let start = UNIX_EPOCH + Duration::from_secs(1_700_000_000);
        let base = (1i64 << 53) + 1;
        for (offset, value) in [(0u64, base), (1, base + 1)] {
            store.record(
                "Counter",
                &PointState {
                    id: "Counter".into(),
                    value: PointValue::Int64(value),
                    quality: PointQuality::Good,
                    timestamp: start + Duration::from_secs(offset),
                    received_at_mono: std::time::Instant::now(),
                    received_at_wall: start + Duration::from_secs(offset),
                    revision: offset,
                },
            );
        }
        let samples = store.read("Counter", 0, i128::MAX, 0);
        assert_eq!(
            samples.len(),
            2,
            "超过 2^53 的相邻 Int64 变化不应被死区吞掉"
        );
        assert_eq!(samples[1].value, PointValue::Int64(base + 1));

        // 真正的死区内变化仍应被过滤。
        assert!(within_deadband(
            &PointValue::Int64(base),
            &PointValue::Int64(base),
            0.5
        ));
        assert!(!within_deadband(
            &PointValue::Int64(base + 1),
            &PointValue::Int64(base),
            0.5
        ));
    }

    #[test]
    fn events_are_ordered_by_time_when_recorded_out_of_order() {
        let store = HistoryStore::new(2);
        let now = unix_nanos(SystemTime::now());
        store.record_event("Process", "DTSP Process", 600, "t3", now + 3_000_000_000);
        store.record_event("Process", "DTSP Process", 600, "t1", now + 1_000_000_000);
        store.record_event("Process", "DTSP Process", 600, "t2", now + 2_000_000_000);

        let page = store.read_event_page("Process", 0, i128::MAX, 0, 0, None);
        let messages: Vec<_> = page.events.iter().map(|e| e.message.as_str()).collect();
        assert_eq!(
            messages,
            vec!["t2", "t3"],
            "应按 Time 升序返回且按时间淘汰最旧"
        );
    }

    #[test]
    fn sqlite_events_keep_time_order_and_window_after_backfill() {
        let dir = std::env::temp_dir().join(format!(
            "opcua-history-event-order-{}-{}",
            std::process::id(),
            unix_nanos(SystemTime::now())
        ));
        fs::create_dir_all(&dir).expect("创建临时目录");
        let config = comm_points::HistoryConfig {
            capacity: 2,
            sqlite_path: Some("history.sqlite3".into()),
            ..comm_points::HistoryConfig::default()
        };
        let points = || vec![history_point("Temperature", None, None)];
        let now = SystemTime::now();
        {
            let store =
                HistoryStore::from_config(&config, points(), &dir).expect("创建 SQLite 历史");
            store.record_event("Process", "DTSP Process", 600, "t0", unix_nanos(now));
            store.record_event(
                "Process",
                "DTSP Process",
                600,
                "t2",
                unix_nanos(now + Duration::from_secs(2)),
            );
            store.record_event(
                "Process",
                "DTSP Process",
                600,
                "t1",
                unix_nanos(now + Duration::from_secs(1)),
            );
            let page = store.read_event_page("Process", 0, i128::MAX, 0, 0, None);
            let messages: Vec<_> = page.events.iter().map(|e| e.message.as_str()).collect();
            assert_eq!(messages, vec!["t1", "t2"]);
        }

        let store = HistoryStore::from_config(&config, points(), &dir).expect("重开 SQLite 历史");
        let page = store.read_event_page("Process", 0, i128::MAX, 0, 0, None);
        let messages: Vec<_> = page.events.iter().map(|e| e.message.as_str()).collect();
        assert_eq!(
            messages,
            vec!["t1", "t2"],
            "重启后事件窗口与顺序应与内存一致"
        );
        drop(store);
        fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn sqlite_keeps_event_quota_per_source() {
        let dir = std::env::temp_dir().join(format!(
            "opcua-history-event-quota-{}-{}",
            std::process::id(),
            unix_nanos(SystemTime::now())
        ));
        fs::create_dir_all(&dir).expect("创建临时目录");
        let config = comm_points::HistoryConfig {
            capacity: 3,
            sqlite_path: Some("history.sqlite3".into()),
            ..comm_points::HistoryConfig::default()
        };
        let points = || vec![history_point("Temperature", None, None)];
        let now = SystemTime::now();

        {
            let store =
                HistoryStore::from_config(&config, points(), &dir).expect("创建 SQLite 历史");
            for index in 0..5 {
                store.record_event(
                    "Process",
                    "DTSP Process",
                    600,
                    &format!("p{index}"),
                    unix_nanos(now + Duration::from_millis(index)),
                );
            }
            store.record_event("Reactor", "DTSP Reactor", 900, "r0", unix_nanos(now));
        }

        let store = HistoryStore::from_config(&config, points(), &dir).expect("重开 SQLite 历史");
        let process = store.read_event_page("Process", 0, i128::MAX, 0, 0, None);
        assert_eq!(process.events.len(), 3, "重启后单源配额应保持");
        assert_eq!(process.events[0].message, "p2");
        let reactor = store.read_event_page("Reactor", 0, i128::MAX, 0, 0, None);
        assert_eq!(reactor.events.len(), 1, "其他源事件不应被挤掉");
        drop(store);
        fs::remove_dir_all(dir).ok();
    }
}
