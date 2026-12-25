//! 服务端事件历史：按事件源分区保存内部阈值事件，支持 `HistoryRead` 事件与
//! `HistoryUpdate` `deleteEvent`。
//!
//! 当前只实现进程内存储，容量与保留期复用 `[history]` 配置；事件历史仅在
//! `[history].enabled = true` 时启用。

#[cfg(test)]
use std::path::Path;

use std::{
    cmp::Ordering,
    collections::{BTreeMap, HashMap, VecDeque},
    sync::{Arc, Mutex, RwLock},
    time::{Duration, SystemTime},
};

use comm_points::PointsConfig;
use opcua::types::{
    ByteString, ContentFilterElement, ElementOperand, EventFilter, FilterOperator, HistoryEvent,
    HistoryEventFieldList, Identifier, LiteralOperand, LocalizedText, NodeId,
    SimpleAttributeOperand, StatusCode, UAString, Variant,
};

use crate::mapping::system_time_to_datetime;
use crate::server::history_sqlite::HistorySqlite;
#[cfg(test)]
use crate::server::history_sqlite::open_from_config;

/// 单次事件历史读取最多返回的事件条数。
pub const MAX_EVENTS_PER_READ: usize = 1000;

const MAX_FILTER_ELEMENTS: usize = 64;
const MAX_FILTER_DEPTH: usize = 32;

/// 一条已记录的事件历史。
#[derive(Debug, Clone)]
pub struct HistoryEventRecord {
    pub event_id: Vec<u8>,
    pub event_type: NodeId,
    pub source_node: NodeId,
    pub source_name: String,
    pub time: SystemTime,
    pub receive_time: SystemTime,
    pub locale: String,
    pub message: String,
    pub severity: u16,
    pub fields: BTreeMap<String, Variant>,
}

impl HistoryEventRecord {
    /// 按 `SelectClauses` 字段名生成响应字段；未知字段返回空 `Variant`。
    #[must_use]
    pub fn selected_fields(&self, fields: &[String]) -> Vec<Variant> {
        fields
            .iter()
            .map(|field| self.field_variant(field))
            .collect()
    }

    fn field_variant(&self, field: &str) -> Variant {
        match field {
            "EventId" => Variant::ByteString(ByteString::from(self.event_id.clone())),
            "EventType" => Variant::NodeId(Box::new(self.event_type.clone())),
            "SourceNode" => Variant::NodeId(Box::new(self.source_node.clone())),
            "SourceName" => Variant::String(UAString::from(self.source_name.as_str())),
            "Time" => Variant::DateTime(Box::new(system_time_to_datetime(self.time))),
            "ReceiveTime" => {
                Variant::DateTime(Box::new(system_time_to_datetime(self.receive_time)))
            }
            "LocalTime" => Variant::Empty,
            "Severity" => Variant::UInt16(self.severity),
            "Message" => Variant::LocalizedText(Box::new(LocalizedText {
                locale: UAString::from(self.locale.as_str()),
                text: UAString::from(self.message.as_str()),
            })),
            other => self.fields.get(other).cloned().unwrap_or(Variant::Empty),
        }
    }
}

/// 一页事件历史读取结果。
#[derive(Debug, Clone, Default)]
pub struct EventHistoryPage {
    pub events: Vec<HistoryEventRecord>,
    pub next_offset: Option<usize>,
}

/// 事件历史内存存储。
pub struct EventHistoryStore {
    capacity: usize,
    retention: Option<Duration>,
    events: Mutex<HashMap<String, VecDeque<HistoryEventRecord>>>,
    event_type_parents: RwLock<HashMap<NodeId, NodeId>>,
    sqlite: Option<Arc<HistorySqlite>>,
}

impl EventHistoryStore {
    /// 按 `[history]` 配置构造；未启用历史时返回 `None`。
    #[cfg(test)]
    pub fn from_config(points: &PointsConfig) -> anyhow::Result<Option<Self>> {
        Self::from_config_in(points, Path::new("."))
    }

    /// 与 [`Self::from_config`] 相同，但相对 `sqlite_path` 按 `base_dir` 解析。
    #[cfg(test)]
    pub fn from_config_in(points: &PointsConfig, base_dir: &Path) -> anyhow::Result<Option<Self>> {
        if !points.history.enabled {
            return Ok(None);
        }
        let sqlite = open_from_config(points, base_dir)?;
        Self::from_config_with_sqlite(points, sqlite)
    }

    /// 使用已打开的共享 SQLite 后端构造，与点位历史共用写线程，避免并发写锁冲突。
    pub(crate) fn from_config_with_sqlite(
        points: &PointsConfig,
        sqlite: Option<Arc<HistorySqlite>>,
    ) -> anyhow::Result<Option<Self>> {
        if !points.history.enabled {
            return Ok(None);
        }
        let capacity = points.history.capacity.max(1);
        let retention = points.history.retention_secs.map(Duration::from_secs);
        let loaded = match &sqlite {
            Some(sqlite) => sqlite.load_events(capacity)?,
            None => HashMap::new(),
        };
        Ok(Some(Self {
            capacity,
            retention,
            events: Mutex::new(loaded),
            event_type_parents: RwLock::new(HashMap::new()),
            sqlite,
        }))
    }

    /// 将旧事件历史存储中仍保留的事件合并到新存储，供历史配置热更新保留事件窗口。
    ///
    /// 以 `event_id` 去重，因此同时间同消息但 ID 不同的事件都会保留；新增事件同时写入
    /// 新存储的 SQLite 队列，路径切换后重启仍可恢复。
    pub(crate) fn merge_from(&self, old: &Self) {
        if std::ptr::eq(self, old) {
            return;
        }
        let cutoff = self.cutoff(SystemTime::now());
        let mut added = Vec::new();
        {
            let old_events = old.events.lock().unwrap_or_else(|e| e.into_inner());
            let mut events = self.events.lock().unwrap_or_else(|e| e.into_inner());
            for (source_id, source_events) in old_events.iter() {
                let target = events.entry(source_id.clone()).or_default();
                for event in source_events {
                    if cutoff.is_some_and(|cutoff| event.receive_time < cutoff) {
                        continue;
                    }
                    if target
                        .iter()
                        .any(|existing| existing.event_id == event.event_id)
                    {
                        continue;
                    }
                    target.push_back(event.clone());
                    added.push((source_id.clone(), event.clone()));
                }
                target
                    .make_contiguous()
                    .sort_by_key(|event| (event.time, event.receive_time));
                if let Some(cutoff) = cutoff {
                    target.retain(|event| event.receive_time >= cutoff);
                }
                while target.len() > self.capacity {
                    target.pop_front();
                }
            }
        }
        if let Some(sqlite) = &self.sqlite {
            for (source_id, event) in added {
                sqlite.insert_event(&source_id, &event);
            }
        }
    }

    /// 设置事件类型继承关系（子类型 NodeId → 父类型 NodeId），供 `OfType` 过滤使用。
    pub fn set_event_type_parents(&self, parents: HashMap<NodeId, NodeId>) {
        *self
            .event_type_parents
            .write()
            .unwrap_or_else(|e| e.into_inner()) = parents;
    }

    /// 等待后台 SQLite 写线程提交排队中的事件变更；纯内存模式为空操作。
    pub fn flush_sqlite(&self) {
        if let Some(sqlite) = &self.sqlite {
            sqlite.flush();
        }
    }

    fn cutoff(&self, now: SystemTime) -> Option<SystemTime> {
        self.retention
            .and_then(|retention| now.checked_sub(retention))
    }

    /// 清除各事件源中按接收时间已超过保留期的内存事件，并通知 SQLite 清扫过期行。
    ///
    /// 未配置 `retention_secs` 时为空操作；返回本次清理的内存事件数。
    pub fn sweep_expired(&self) -> usize {
        self.sweep_expired_at(SystemTime::now())
    }

    fn sweep_expired_at(&self, now: SystemTime) -> usize {
        let Some(cutoff) = self.cutoff(now) else {
            return 0;
        };
        let removed = {
            let mut sources = self.events.lock().unwrap_or_else(|e| e.into_inner());
            let mut removed = 0;
            sources.retain(|_, events| {
                let before = events.len();
                events.retain(|event| event.receive_time >= cutoff);
                removed += before - events.len();
                !events.is_empty()
            });
            removed
        };
        if let Some(sqlite) = &self.sqlite {
            sqlite.sweep_expired_at(now);
        }
        removed
    }

    /// 记录一条事件；单事件源超过容量时淘汰该源最旧事件。
    ///
    /// 保留期按事件接收时间（`receive_time`）判定。
    pub fn record(&self, source_id: &str, record: HistoryEventRecord) {
        if let Some(sqlite) = &self.sqlite {
            sqlite.insert_event(source_id, &record);
        }
        let cutoff = self.cutoff(SystemTime::now());
        let mut sources = self.events.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(cutoff) = cutoff {
            sources.retain(|_, events| {
                events.retain(|event| event.receive_time >= cutoff);
                !events.is_empty()
            });
        }
        let queue = sources.entry(source_id.to_owned()).or_default();
        if let Some(cutoff) = cutoff {
            queue.retain(|event| event.receive_time >= cutoff);
        }
        queue.push_back(record);
        while queue.len() > self.capacity {
            queue.pop_front();
        }
    }

    /// 删除指定事件源上的事件，返回与 `event_ids` 一一对应的操作状态。
    pub fn delete_events(&self, source_id: &str, event_ids: &[ByteString]) -> Vec<StatusCode> {
        let mut sources = self.events.lock().unwrap_or_else(|e| e.into_inner());
        event_ids
            .iter()
            .map(|event_id| {
                let bytes = event_id.as_ref();
                let removed_memory = sources.get_mut(source_id).is_some_and(|queue| {
                    if let Some(index) = queue
                        .iter()
                        .position(|event| event.event_id.as_slice() == bytes)
                    {
                        queue.remove(index);
                        true
                    } else {
                        false
                    }
                });
                let removed_sqlite = self
                    .sqlite
                    .as_ref()
                    .is_some_and(|sqlite| sqlite.delete_event(source_id, bytes));
                if removed_memory || removed_sqlite {
                    StatusCode::Good
                } else {
                    StatusCode::BadEventIdUnknown
                }
            })
            .collect()
    }

    /// 按时间范围与已编译过滤器分页读取事件。
    #[must_use]
    pub fn read_page(
        &self,
        source_id: &str,
        start: Option<SystemTime>,
        end: Option<SystemTime>,
        filter: &CompiledEventFilter,
        max: usize,
        offset: usize,
    ) -> EventHistoryPage {
        let limit = if max == 0 {
            MAX_EVENTS_PER_READ
        } else {
            max.min(MAX_EVENTS_PER_READ)
        };
        let cutoff = self.cutoff(SystemTime::now());
        let mut sources = self.events.lock().unwrap_or_else(|e| e.into_inner());
        let Some(queue) = sources.get_mut(source_id) else {
            return EventHistoryPage::default();
        };
        if let Some(cutoff) = cutoff {
            queue.retain(|event| event.receive_time >= cutoff);
        }
        let type_parents = self
            .event_type_parents
            .read()
            .unwrap_or_else(|e| e.into_inner());
        let events: Vec<HistoryEventRecord> = queue
            .iter()
            .filter(|event| start.is_none_or(|start| event.time >= start))
            .filter(|event| end.is_none_or(|end| event.time <= end))
            .filter(|event| filter.matches_with_parents(event, &type_parents))
            .skip(offset)
            .take(limit)
            .cloned()
            .collect();
        let consumed = offset.saturating_add(events.len());
        let has_more = queue
            .iter()
            .filter(|event| start.is_none_or(|start| event.time >= start))
            .filter(|event| end.is_none_or(|end| event.time <= end))
            .filter(|event| filter.matches_with_parents(event, &type_parents))
            .nth(consumed)
            .is_some();
        EventHistoryPage {
            events,
            next_offset: has_more.then_some(consumed),
        }
    }

    /// 将一页事件转为 `HistoryEvent`。
    #[must_use]
    pub fn history_event(page: &EventHistoryPage, filter: &CompiledEventFilter) -> HistoryEvent {
        HistoryEvent {
            events: Some(
                page.events
                    .iter()
                    .map(|event| HistoryEventFieldList {
                        event_fields: Some(event.selected_fields(&filter.select_fields)),
                    })
                    .collect(),
            ),
        }
    }
}

/// 已编译的事件过滤器：字段列表与 WhereClause。
#[derive(Debug, Clone)]
pub struct CompiledEventFilter {
    select_fields: Vec<String>,
    where_clause: Option<WhereFilter>,
}

impl CompiledEventFilter {
    #[cfg(test)]
    fn matches(&self, record: &HistoryEventRecord) -> bool {
        self.matches_with_parents(record, &HashMap::new())
    }

    fn matches_with_parents(
        &self,
        record: &HistoryEventRecord,
        event_type_parents: &HashMap<NodeId, NodeId>,
    ) -> bool {
        self.where_clause
            .as_ref()
            .is_none_or(|filter| filter.matches_with_parents(record, event_type_parents))
    }
}

/// 编译 `EventFilter`；不支持的字段/操作符返回 `BadHistoryOperationUnsupported`，
/// 超出元素数或深度预算返回 `BadFilterNotAllowed`。
pub fn compile_event_filter(filter: &EventFilter) -> Result<CompiledEventFilter, StatusCode> {
    let mut select_fields = Vec::new();
    if let Some(clauses) = &filter.select_clauses {
        select_fields.reserve(clauses.len());
        for clause in clauses {
            let name =
                simple_attribute_name(clause).ok_or(StatusCode::BadHistoryOperationUnsupported)?;
            select_fields.push(name.to_owned());
        }
    }
    let where_clause = compile_where_clause(&filter.where_clause.elements)?;
    Ok(CompiledEventFilter {
        select_fields,
        where_clause,
    })
}

fn simple_attribute_name(clause: &SimpleAttributeOperand) -> Option<&str> {
    let path = clause.browse_path.as_ref()?;
    if path.len() != 1 {
        return None;
    }
    let name = path[0].name.as_ref();
    (!name.is_empty()).then_some(name)
}

#[derive(Debug, Clone)]
enum OperandSource {
    Field(String),
    Element(usize),
    Literal(Variant),
}

#[derive(Debug, Clone)]
enum FilterExpr {
    Compare {
        actual: OperandSource,
        op: FilterOperator,
        literals: Vec<Variant>,
    },
    Like {
        actual: OperandSource,
        pattern: LikePattern,
    },
    IsNull {
        actual: OperandSource,
    },
    Cast {
        source: OperandSource,
        target: NodeId,
    },
    OfType {
        target: NodeId,
    },
    Not(usize),
    And(usize, usize),
    Or(usize, usize),
}

#[derive(Debug, Clone)]
struct WhereFilter {
    exprs: Vec<FilterExpr>,
    legacy_and: bool,
}

fn compile_where_clause(
    elements: &Option<Vec<ContentFilterElement>>,
) -> Result<Option<WhereFilter>, StatusCode> {
    let Some(elements) = elements else {
        return Ok(None);
    };
    if elements.is_empty() {
        return Ok(None);
    }
    if elements.len() > MAX_FILTER_ELEMENTS {
        return Err(StatusCode::BadFilterNotAllowed);
    }
    let mut exprs = Vec::with_capacity(elements.len());
    for (index, element) in elements.iter().enumerate() {
        exprs.push(compile_filter_expr(element, index, elements.len())?);
    }
    let legacy_and = exprs.iter().all(|expr| {
        matches!(
            expr,
            FilterExpr::Compare { .. }
                | FilterExpr::Like { .. }
                | FilterExpr::IsNull { .. }
                | FilterExpr::OfType { .. }
        )
    });
    if let Some(first) = exprs.first() {
        if matches!(first, FilterExpr::Cast { .. }) {
            return Err(StatusCode::BadFilterNotAllowed);
        }
        if let FilterExpr::Not(target) | FilterExpr::And(target, _) | FilterExpr::Or(target, _) =
            first
            && *target >= exprs.len()
        {
            return Err(StatusCode::BadFilterNotAllowed);
        }
    }
    Ok(Some(WhereFilter { exprs, legacy_and }))
}

fn element_target(
    operand: &opcua::types::ExtensionObject,
    index: usize,
    total: usize,
) -> Result<usize, StatusCode> {
    let Some(element) = operand.inner_as::<ElementOperand>() else {
        return Err(StatusCode::BadHistoryOperationUnsupported);
    };
    let target = element.index as usize;
    if target <= index || target >= total {
        return Err(StatusCode::BadFilterNotAllowed);
    }
    Ok(target)
}

fn literal_operand(operand: &opcua::types::ExtensionObject) -> Result<Variant, StatusCode> {
    operand
        .inner_as::<LiteralOperand>()
        .map(|literal| literal.value.clone())
        .ok_or(StatusCode::BadHistoryOperationUnsupported)
}

fn compile_operand_source(
    operand: &opcua::types::ExtensionObject,
    index: usize,
    total: usize,
) -> Result<OperandSource, StatusCode> {
    if let Some(field) = operand
        .inner_as::<SimpleAttributeOperand>()
        .and_then(simple_attribute_name)
    {
        return Ok(OperandSource::Field(field.to_owned()));
    }
    if let Some(literal) = operand.inner_as::<LiteralOperand>() {
        return Ok(OperandSource::Literal(literal.value.clone()));
    }
    Ok(OperandSource::Element(element_target(
        operand, index, total,
    )?))
}

fn compile_cast_target(operand: &opcua::types::ExtensionObject) -> Result<NodeId, StatusCode> {
    let Variant::NodeId(node) = literal_operand(operand)? else {
        return Err(StatusCode::BadHistoryOperationUnsupported);
    };
    let supported = node.namespace == 0 && matches!(node.identifier, Identifier::Numeric(1..=12));
    if !supported {
        return Err(StatusCode::BadHistoryOperationUnsupported);
    }
    Ok(*node)
}

fn compile_filter_expr(
    element: &ContentFilterElement,
    index: usize,
    total: usize,
) -> Result<FilterExpr, StatusCode> {
    let operands = element
        .filter_operands
        .as_deref()
        .ok_or(StatusCode::BadHistoryOperationUnsupported)?;
    match element.filter_operator {
        FilterOperator::Not => {
            if operands.len() != 1 {
                return Err(StatusCode::BadHistoryOperationUnsupported);
            }
            Ok(FilterExpr::Not(element_target(&operands[0], index, total)?))
        }
        FilterOperator::And | FilterOperator::Or => {
            if operands.len() != 2 {
                return Err(StatusCode::BadHistoryOperationUnsupported);
            }
            let left = element_target(&operands[0], index, total)?;
            let right = element_target(&operands[1], index, total)?;
            if element.filter_operator == FilterOperator::And {
                Ok(FilterExpr::And(left, right))
            } else {
                Ok(FilterExpr::Or(left, right))
            }
        }
        FilterOperator::IsNull => {
            if operands.len() != 1 {
                return Err(StatusCode::BadHistoryOperationUnsupported);
            }
            let actual = compile_operand_source(&operands[0], index, total)?;
            Ok(FilterExpr::IsNull { actual })
        }
        FilterOperator::Cast => {
            if operands.len() != 2 {
                return Err(StatusCode::BadHistoryOperationUnsupported);
            }
            let source = compile_operand_source(&operands[0], index, total)?;
            let target = compile_cast_target(&operands[1])?;
            Ok(FilterExpr::Cast { source, target })
        }
        FilterOperator::OfType => {
            if operands.len() != 1 {
                return Err(StatusCode::BadHistoryOperationUnsupported);
            }
            let Variant::NodeId(target) = literal_operand(&operands[0])? else {
                return Err(StatusCode::BadHistoryOperationUnsupported);
            };
            Ok(FilterExpr::OfType { target: *target })
        }
        op @ (FilterOperator::Equals
        | FilterOperator::GreaterThan
        | FilterOperator::LessThan
        | FilterOperator::GreaterThanOrEqual
        | FilterOperator::LessThanOrEqual
        | FilterOperator::BitwiseAnd
        | FilterOperator::BitwiseOr) => {
            if operands.len() != 2 {
                return Err(StatusCode::BadHistoryOperationUnsupported);
            }
            let actual = compile_operand_source(&operands[0], index, total)?;
            let literal = literal_operand(&operands[1])?;
            if matches!(op, FilterOperator::BitwiseAnd | FilterOperator::BitwiseOr)
                && variant_integer(&literal).is_none()
            {
                return Err(StatusCode::BadHistoryOperationUnsupported);
            }
            Ok(FilterExpr::Compare {
                actual,
                op,
                literals: vec![literal],
            })
        }
        FilterOperator::Like => {
            if operands.len() != 2 {
                return Err(StatusCode::BadHistoryOperationUnsupported);
            }
            let actual = compile_operand_source(&operands[0], index, total)?;
            let literal = literal_operand(&operands[1])?;
            let text = variant_text(&literal).ok_or(StatusCode::BadHistoryOperationUnsupported)?;
            let pattern =
                LikePattern::parse(&text).ok_or(StatusCode::BadHistoryOperationUnsupported)?;
            Ok(FilterExpr::Like { actual, pattern })
        }
        op @ (FilterOperator::Between | FilterOperator::InList) => {
            if operands.len() < 2 {
                return Err(StatusCode::BadHistoryOperationUnsupported);
            }
            let actual = compile_operand_source(&operands[0], index, total)?;
            let mut literals = Vec::with_capacity(operands.len() - 1);
            for operand in &operands[1..] {
                literals.push(literal_operand(operand)?);
            }
            if op == FilterOperator::Between && literals.len() != 2 {
                return Err(StatusCode::BadHistoryOperationUnsupported);
            }
            Ok(FilterExpr::Compare {
                actual,
                op,
                literals,
            })
        }
        _ => Err(StatusCode::BadHistoryOperationUnsupported),
    }
}

impl WhereFilter {
    fn matches_with_parents(
        &self,
        record: &HistoryEventRecord,
        event_type_parents: &HashMap<NodeId, NodeId>,
    ) -> bool {
        let mut bool_memo = vec![None; self.exprs.len()];
        let mut value_memo = vec![None; self.exprs.len()];
        if self.legacy_and {
            return self.exprs.iter().enumerate().all(|(index, _)| {
                self.eval_index(
                    index,
                    record,
                    event_type_parents,
                    &mut bool_memo,
                    &mut value_memo,
                    0,
                )
            });
        }
        self.eval_index(
            0,
            record,
            event_type_parents,
            &mut bool_memo,
            &mut value_memo,
            0,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn eval_index(
        &self,
        index: usize,
        record: &HistoryEventRecord,
        event_type_parents: &HashMap<NodeId, NodeId>,
        bool_memo: &mut [Option<bool>],
        value_memo: &mut [Option<Option<Variant>>],
        depth: usize,
    ) -> bool {
        if depth > MAX_FILTER_DEPTH {
            return false;
        }
        if let Some(value) = bool_memo[index] {
            return value;
        }
        let value = self.eval_expr(
            &self.exprs[index],
            record,
            event_type_parents,
            bool_memo,
            value_memo,
            depth + 1,
        );
        bool_memo[index] = Some(value);
        value
    }

    #[allow(clippy::too_many_arguments)]
    fn eval_expr(
        &self,
        expr: &FilterExpr,
        record: &HistoryEventRecord,
        event_type_parents: &HashMap<NodeId, NodeId>,
        bool_memo: &mut [Option<bool>],
        value_memo: &mut [Option<Option<Variant>>],
        depth: usize,
    ) -> bool {
        match expr {
            FilterExpr::Compare {
                actual,
                op,
                literals,
            } => self
                .resolve_source(actual, record, value_memo, depth)
                .is_some_and(|value| compare_variant(&value, *op, literals)),
            FilterExpr::Like { actual, pattern } => self
                .resolve_source(actual, record, value_memo, depth)
                .and_then(|value| variant_text(&value))
                .is_some_and(|text| pattern.matches(&text)),
            FilterExpr::IsNull { actual } => self
                .resolve_source(actual, record, value_memo, depth)
                .is_none_or(|value| matches!(value, Variant::Empty)),
            FilterExpr::Cast { .. } => false,
            FilterExpr::OfType { target } => {
                event_type_is_subtype(&record.event_type, target, event_type_parents)
            }
            FilterExpr::Not(target) => !self.eval_index(
                *target,
                record,
                event_type_parents,
                bool_memo,
                value_memo,
                depth,
            ),
            FilterExpr::And(left, right) => {
                self.eval_index(
                    *left,
                    record,
                    event_type_parents,
                    bool_memo,
                    value_memo,
                    depth,
                ) && self.eval_index(
                    *right,
                    record,
                    event_type_parents,
                    bool_memo,
                    value_memo,
                    depth,
                )
            }
            FilterExpr::Or(left, right) => {
                self.eval_index(
                    *left,
                    record,
                    event_type_parents,
                    bool_memo,
                    value_memo,
                    depth,
                ) || self.eval_index(
                    *right,
                    record,
                    event_type_parents,
                    bool_memo,
                    value_memo,
                    depth,
                )
            }
        }
    }

    fn resolve_source(
        &self,
        source: &OperandSource,
        record: &HistoryEventRecord,
        value_memo: &mut [Option<Option<Variant>>],
        depth: usize,
    ) -> Option<Variant> {
        match source {
            OperandSource::Field(field) => Some(record.field_variant(field)),
            OperandSource::Literal(value) => Some(value.clone()),
            OperandSource::Element(index) => self.eval_value(*index, record, value_memo, depth),
        }
    }

    fn eval_value(
        &self,
        index: usize,
        record: &HistoryEventRecord,
        value_memo: &mut [Option<Option<Variant>>],
        depth: usize,
    ) -> Option<Variant> {
        if depth > MAX_FILTER_DEPTH {
            return None;
        }
        if let Some(cached) = &value_memo[index] {
            return cached.clone();
        }
        let result = match &self.exprs[index] {
            FilterExpr::Cast { source, target } => self
                .resolve_source(source, record, value_memo, depth + 1)
                .and_then(|value| cast_variant(&value, target)),
            _ => None,
        };
        value_memo[index] = Some(result.clone());
        result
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
                    if !closed {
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

#[derive(Debug, Clone, Copy)]
enum Number {
    Int(i128),
    Float(f64),
}

fn variant_integer(value: &Variant) -> Option<i128> {
    match variant_number(value)? {
        Number::Int(value) => Some(value),
        Number::Float(_) => None,
    }
}

fn variant_number(value: &Variant) -> Option<Number> {
    match value {
        Variant::SByte(v) => Some(Number::Int(i128::from(*v))),
        Variant::Byte(v) => Some(Number::Int(i128::from(*v))),
        Variant::Int16(v) => Some(Number::Int(i128::from(*v))),
        Variant::UInt16(v) => Some(Number::Int(i128::from(*v))),
        Variant::Int32(v) => Some(Number::Int(i128::from(*v))),
        Variant::UInt32(v) => Some(Number::Int(i128::from(*v))),
        Variant::Int64(v) => Some(Number::Int(i128::from(*v))),
        Variant::UInt64(v) => Some(Number::Int(i128::from(*v))),
        Variant::Float(v) => Some(Number::Float(f64::from(*v))),
        Variant::Double(v) => Some(Number::Float(*v)),
        _ => None,
    }
}

fn compare_number(left: Number, right: Number) -> Option<Ordering> {
    match (left, right) {
        (Number::Int(a), Number::Int(b)) => Some(a.cmp(&b)),
        (Number::Float(a), Number::Float(b)) => a.partial_cmp(&b),
        (Number::Int(a), Number::Float(b)) => (a as f64).partial_cmp(&b),
        (Number::Float(a), Number::Int(b)) => a.partial_cmp(&(b as f64)),
    }
}

fn variant_text(value: &Variant) -> Option<String> {
    match value {
        Variant::String(text) => Some(text.to_string()),
        Variant::LocalizedText(text) => Some(text.text.to_string()),
        _ => None,
    }
}

fn event_type_is_subtype(
    actual: &NodeId,
    target: &NodeId,
    parents: &HashMap<NodeId, NodeId>,
) -> bool {
    if actual == target {
        return true;
    }
    let mut current = actual.clone();
    let mut visited = std::collections::HashSet::new();
    while visited.insert(current.clone()) {
        let Some(parent) = parents.get(&current) else {
            return false;
        };
        if parent == target {
            return true;
        }
        current = parent.clone();
    }
    false
}

fn variant_equals(actual: &Variant, expected: &Variant) -> bool {
    if let (Some(left), Some(right)) = (variant_number(actual), variant_number(expected)) {
        return compare_number(left, right) == Some(Ordering::Equal);
    }
    if let (Some(left), Some(right)) = (variant_text(actual), variant_text(expected)) {
        return left == right;
    }
    actual == expected
}

fn matches_ordering(ordering: Option<Ordering>, op: FilterOperator) -> bool {
    matches!(
        (ordering, op),
        (Some(Ordering::Equal), FilterOperator::Equals)
            | (Some(Ordering::Greater), FilterOperator::GreaterThan)
            | (Some(Ordering::Less), FilterOperator::LessThan)
            | (
                Some(Ordering::Greater | Ordering::Equal),
                FilterOperator::GreaterThanOrEqual
            )
            | (
                Some(Ordering::Less | Ordering::Equal),
                FilterOperator::LessThanOrEqual
            )
    )
}

fn compare_variant(actual: &Variant, op: FilterOperator, literals: &[Variant]) -> bool {
    match op {
        FilterOperator::Equals => literals
            .iter()
            .any(|literal| variant_equals(actual, literal)),
        FilterOperator::GreaterThan
        | FilterOperator::LessThan
        | FilterOperator::GreaterThanOrEqual
        | FilterOperator::LessThanOrEqual => {
            let (Some(left), Some(right)) = (
                variant_number(actual),
                literals.first().and_then(variant_number),
            ) else {
                return false;
            };
            matches_ordering(compare_number(left, right), op)
        }
        FilterOperator::Between => {
            if literals.len() != 2 {
                return false;
            }
            let (Some(actual), Some(min), Some(max)) = (
                variant_number(actual),
                variant_number(&literals[0]),
                variant_number(&literals[1]),
            ) else {
                return false;
            };
            matches_ordering(
                compare_number(actual, min),
                FilterOperator::GreaterThanOrEqual,
            ) && matches_ordering(compare_number(actual, max), FilterOperator::LessThanOrEqual)
        }
        FilterOperator::InList => literals
            .iter()
            .any(|literal| variant_equals(actual, literal)),
        FilterOperator::BitwiseAnd | FilterOperator::BitwiseOr => {
            let (Some(left), Some(right)) = (
                variant_integer(actual),
                literals.first().and_then(variant_integer),
            ) else {
                return false;
            };
            match op {
                FilterOperator::BitwiseAnd => (left & right) != 0,
                FilterOperator::BitwiseOr => (left | right) != 0,
                _ => false,
            }
        }
        _ => false,
    }
}

fn cast_variant(value: &Variant, target: &NodeId) -> Option<Variant> {
    if target.namespace != 0 {
        return None;
    }
    let Identifier::Numeric(id) = target.identifier else {
        return None;
    };
    match id {
        1 => match value {
            Variant::Boolean(flag) => Some(Variant::Boolean(*flag)),
            Variant::String(_) | Variant::LocalizedText(_) => {
                let text = variant_text(value)?;
                match text.to_ascii_lowercase().as_str() {
                    "true" => Some(Variant::Boolean(true)),
                    "false" => Some(Variant::Boolean(false)),
                    _ => None,
                }
            }
            _ => number_to_f64(value).map(|number| Variant::Boolean(number != 0.0)),
        },
        2 => Some(Variant::SByte(i8::try_from(cast_integer(value)?).ok()?)),
        3 => Some(Variant::Byte(u8::try_from(cast_integer(value)?).ok()?)),
        4 => Some(Variant::Int16(i16::try_from(cast_integer(value)?).ok()?)),
        5 => Some(Variant::UInt16(u16::try_from(cast_integer(value)?).ok()?)),
        6 => Some(Variant::Int32(i32::try_from(cast_integer(value)?).ok()?)),
        7 => Some(Variant::UInt32(u32::try_from(cast_integer(value)?).ok()?)),
        8 => Some(Variant::Int64(i64::try_from(cast_integer(value)?).ok()?)),
        9 => Some(Variant::UInt64(u64::try_from(cast_integer(value)?).ok()?)),
        10 => {
            let number = number_to_f64(value)? as f32;
            number.is_finite().then_some(Variant::Float(number))
        }
        11 => number_to_f64(value).map(Variant::Double),
        12 => variant_to_string(value).map(|text| Variant::String(UAString::from(text))),
        _ => None,
    }
}

fn number_to_f64(value: &Variant) -> Option<f64> {
    match variant_number(value)? {
        Number::Int(value) => Some(value as f64),
        Number::Float(value) => value.is_finite().then_some(value),
    }
}

fn cast_integer(value: &Variant) -> Option<i128> {
    match variant_number(value)? {
        Number::Int(value) => Some(value),
        Number::Float(value) => {
            if !value.is_finite() || value < i128::MIN as f64 || value > i128::MAX as f64 {
                None
            } else {
                Some(value.trunc() as i128)
            }
        }
    }
}

fn variant_to_string(value: &Variant) -> Option<String> {
    if let Some(text) = variant_text(value) {
        return Some(text);
    }
    match value {
        Variant::Boolean(flag) => Some(flag.to_string()),
        _ => match variant_number(value)? {
            Number::Int(value) => Some(value.to_string()),
            Number::Float(value) => Some(value.to_string()),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use opcua::types::{ContentFilter, ExtensionObject, ObjectTypeId, QualifiedName, Variant};
    use std::time::{Duration, UNIX_EPOCH};

    fn points_config(history: &str) -> PointsConfig {
        let text = format!(
            "{history}\n[[objects]]\nid = \"plant\"\nbrowse_name = \"Plant\"\ndisplay_name = \"Plant\"\n"
        );
        toml::from_str(&text).expect("points config")
    }

    fn operand(name: &str) -> ExtensionObject {
        ExtensionObject::from_message(SimpleAttributeOperand {
            type_definition_id: ObjectTypeId::BaseEventType.into(),
            browse_path: Some(vec![QualifiedName::new(0, name)]),
            attribute_id: 13,
            index_range: Default::default(),
        })
    }

    fn filter(field: &str, value: Variant) -> EventFilter {
        EventFilter {
            select_clauses: Some(vec![
                SimpleAttributeOperand {
                    type_definition_id: ObjectTypeId::BaseEventType.into(),
                    browse_path: Some(vec![QualifiedName::new(0, "EventId")]),
                    attribute_id: 13,
                    index_range: Default::default(),
                },
                SimpleAttributeOperand {
                    type_definition_id: ObjectTypeId::BaseEventType.into(),
                    browse_path: Some(vec![QualifiedName::new(0, "Severity")]),
                    attribute_id: 13,
                    index_range: Default::default(),
                },
            ]),
            where_clause: ContentFilter {
                elements: Some(vec![ContentFilterElement {
                    filter_operator: FilterOperator::GreaterThanOrEqual,
                    filter_operands: Some(vec![
                        operand(field),
                        ExtensionObject::from_message(LiteralOperand { value }),
                    ]),
                }]),
            },
        }
    }

    fn record(id: u8, time: SystemTime, severity: u16, message: &str) -> HistoryEventRecord {
        HistoryEventRecord {
            event_id: vec![id; 16],
            event_type: ObjectTypeId::BaseEventType.into(),
            source_node: NodeId::new(2, "plant"),
            source_name: "Plant".to_owned(),
            time,
            receive_time: time,
            locale: "zh-CN".to_owned(),
            message: message.to_owned(),
            severity,
            fields: BTreeMap::new(),
        }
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

    #[test]
    fn like_filter_matches_text_fields_and_rejects_invalid_patterns() {
        let like_filter = |field: &str, pattern: Variant| EventFilter {
            select_clauses: filter("Severity", Variant::UInt16(0)).select_clauses,
            where_clause: ContentFilter {
                elements: Some(vec![ContentFilterElement {
                    filter_operator: FilterOperator::Like,
                    filter_operands: Some(vec![
                        operand(field),
                        ExtensionObject::from_message(LiteralOperand { value: pattern }),
                    ]),
                }]),
            },
        };
        let now = SystemTime::now();
        let mut event = record(1, now, 600, "Temperature 42.500 above threshold");
        event
            .fields
            .insert("Note".to_owned(), Variant::String("alarm high".into()));
        let other = record(2, now, 600, "Temperature normal");

        let compiled =
            compile_event_filter(&like_filter("Message", Variant::String("%42.500%".into())))
                .unwrap();
        assert!(compiled.matches(&event));
        assert!(!compiled.matches(&other));

        let compiled = compile_event_filter(&like_filter(
            "Note",
            Variant::LocalizedText(Box::new(LocalizedText {
                locale: UAString::null(),
                text: UAString::from("alarm%"),
            })),
        ))
        .unwrap();
        assert!(compiled.matches(&event));
        assert!(!compiled.matches(&other));

        // Severity 是数值字段，Like 不匹配而不是报错。
        let compiled =
            compile_event_filter(&like_filter("Severity", Variant::String("6%".into()))).unwrap();
        assert!(!compiled.matches(&event));

        for invalid in [
            Variant::String("[".into()),
            Variant::String("[z-a]".into()),
            Variant::UInt16(600),
        ] {
            assert_eq!(
                compile_event_filter(&like_filter("Message", invalid)).unwrap_err(),
                StatusCode::BadHistoryOperationUnsupported
            );
        }
    }

    #[test]
    fn is_null_and_bitwise_filters_work_and_invalid_cast_is_unsupported() {
        let single = |operator: FilterOperator, operands: Vec<ExtensionObject>| EventFilter {
            select_clauses: filter("Severity", Variant::UInt16(0)).select_clauses,
            where_clause: ContentFilter {
                elements: Some(vec![ContentFilterElement {
                    filter_operator: operator,
                    filter_operands: Some(operands),
                }]),
            },
        };
        let now = SystemTime::now();
        let mut event = record(1, now, 600, "Temperature high");
        event
            .fields
            .insert("Note".to_owned(), Variant::String("present".into()));
        event.fields.insert("Counter".to_owned(), Variant::Int32(0));
        let literal = |value: Variant| ExtensionObject::from_message(LiteralOperand { value });

        let is_null = |field: &str| {
            compile_event_filter(&single(FilterOperator::IsNull, vec![operand(field)])).unwrap()
        };
        assert!(is_null("LocalTime").matches(&event));
        assert!(is_null("MissingField").matches(&event));
        assert!(!is_null("Message").matches(&event));
        assert!(!is_null("Note").matches(&event));

        let bitwise = |operator, field: &str, value: Variant| {
            compile_event_filter(&single(operator, vec![operand(field), literal(value)]))
        };
        let bitwise_and = |field: &str, value: Variant| {
            compile_event_filter(&single(
                FilterOperator::BitwiseAnd,
                vec![operand(field), literal(value)],
            ))
            .unwrap()
        };
        let bitwise_or = |field: &str, value: Variant| {
            compile_event_filter(&single(
                FilterOperator::BitwiseOr,
                vec![operand(field), literal(value)],
            ))
            .unwrap()
        };
        // 600 = 0x258：与 0x200 非零，与 0x1 为零；0 | 0 为零。
        assert!(bitwise_and("Severity", Variant::UInt16(0x200)).matches(&event));
        assert!(!bitwise_and("Severity", Variant::UInt16(0x1)).matches(&event));
        assert!(bitwise_or("Severity", Variant::UInt16(0x1)).matches(&event));
        assert!(!bitwise_or("Counter", Variant::Int32(0)).matches(&event));

        assert_eq!(
            bitwise(FilterOperator::BitwiseAnd, "Severity", Variant::Double(1.0)).unwrap_err(),
            StatusCode::BadHistoryOperationUnsupported
        );
        assert_eq!(
            compile_event_filter(&single(FilterOperator::Cast, vec![operand("Severity")]))
                .unwrap_err(),
            StatusCode::BadHistoryOperationUnsupported
        );
    }

    #[test]
    fn cast_filter_feeds_comparison_and_like_with_converted_values() {
        let cast_target = |identifier: u32| {
            ExtensionObject::from_message(LiteralOperand {
                value: Variant::NodeId(Box::new(NodeId::new(0, identifier))),
            })
        };
        let cast_element =
            |source: ExtensionObject, target: ExtensionObject| ContentFilterElement {
                filter_operator: FilterOperator::Cast,
                filter_operands: Some(vec![source, target]),
            };
        let compare_element =
            |op: FilterOperator, actual: ExtensionObject, right: Variant| ContentFilterElement {
                filter_operator: op,
                filter_operands: Some(vec![
                    actual,
                    ExtensionObject::from_message(LiteralOperand { value: right }),
                ]),
            };
        let element_ref = |index: u32| ExtensionObject::from_message(ElementOperand { index });
        let compile_pair =
            |first: ContentFilterElement, second: ContentFilterElement| EventFilter {
                select_clauses: filter("Severity", Variant::UInt16(0)).select_clauses,
                where_clause: ContentFilter {
                    elements: Some(vec![first, second]),
                },
            };
        let now = SystemTime::now();
        let mut event = record(1, now, 600, "Temperature high");
        event
            .fields
            .insert("Counter".to_owned(), Variant::Int32(42));
        event
            .fields
            .insert("Ratio".to_owned(), Variant::Double(1.5));

        // Severity(600) Cast Double >= 600.0。
        let compiled = compile_event_filter(&compile_pair(
            compare_element(
                FilterOperator::GreaterThanOrEqual,
                element_ref(1),
                Variant::Double(600.0),
            ),
            cast_element(operand("Severity"), cast_target(11)),
        ))
        .unwrap();
        assert!(compiled.matches(&event));
        let compiled = compile_event_filter(&compile_pair(
            compare_element(
                FilterOperator::GreaterThan,
                element_ref(1),
                Variant::Double(600.5),
            ),
            cast_element(operand("Severity"), cast_target(11)),
        ))
        .unwrap();
        assert!(!compiled.matches(&event));

        // Cast Int32(42) -> String 后参与 Like。
        let compiled = compile_event_filter(&compile_pair(
            compare_element(
                FilterOperator::Like,
                element_ref(1),
                Variant::String("%42%".into()),
            ),
            cast_element(operand("Counter"), cast_target(12)),
        ))
        .unwrap();
        assert!(compiled.matches(&event));

        // Double(1.5) Cast UInt32 截断为 1。
        let compiled = compile_event_filter(&compile_pair(
            compare_element(FilterOperator::Equals, element_ref(1), Variant::UInt32(1)),
            cast_element(operand("Ratio"), cast_target(7)),
        ))
        .unwrap();
        assert!(compiled.matches(&event));

        // 根元素不能直接是值类型操作 Cast。
        assert_eq!(
            compile_event_filter(&EventFilter {
                select_clauses: filter("Severity", Variant::UInt16(0)).select_clauses,
                where_clause: ContentFilter {
                    elements: Some(vec![cast_element(operand("Severity"), cast_target(11))]),
                },
            })
            .unwrap_err(),
            StatusCode::BadFilterNotAllowed
        );
        // 不支持的 DataType 目标与向后引用。
        assert_eq!(
            compile_event_filter(&compile_pair(
                compare_element(
                    FilterOperator::Equals,
                    element_ref(1),
                    Variant::Double(600.0),
                ),
                cast_element(operand("Severity"), cast_target(999)),
            ))
            .unwrap_err(),
            StatusCode::BadHistoryOperationUnsupported
        );
        assert_eq!(
            compile_event_filter(&compile_pair(
                compare_element(
                    FilterOperator::Equals,
                    element_ref(0),
                    Variant::Double(600.0),
                ),
                cast_element(operand("Severity"), cast_target(11)),
            ))
            .unwrap_err(),
            StatusCode::BadFilterNotAllowed
        );
    }

    #[test]
    fn of_type_filter_matches_exact_and_configured_subtypes() {
        let of_type = |operands: Vec<ExtensionObject>| EventFilter {
            select_clauses: filter("Severity", Variant::UInt16(0)).select_clauses,
            where_clause: ContentFilter {
                elements: Some(vec![ContentFilterElement {
                    filter_operator: FilterOperator::OfType,
                    filter_operands: Some(operands),
                }]),
            },
        };
        let literal = |value: Variant| ExtensionObject::from_message(LiteralOperand { value });
        let target = |node: NodeId| literal(Variant::NodeId(Box::new(node)));
        let child = NodeId::new(2, "ProcessAlarm");
        let parent = NodeId::new(2, "ProcessEvent");
        let base = NodeId::from(ObjectTypeId::BaseEventType);
        let unrelated = NodeId::new(2, "OtherEvent");
        let mut event = record(1, SystemTime::now(), 600, "Temperature high");
        event.event_type = child.clone();

        assert!(
            compile_event_filter(&of_type(vec![target(child.clone())]))
                .unwrap()
                .matches(&event)
        );
        let mut parents = HashMap::new();
        parents.insert(child.clone(), parent.clone());
        parents.insert(parent.clone(), base.clone());

        let matches_parent = compile_event_filter(&of_type(vec![target(parent.clone())])).unwrap();
        assert!(!matches_parent.matches(&event));
        assert!(matches_parent.matches_with_parents(&event, &parents));
        let matches_base = compile_event_filter(&of_type(vec![target(base)])).unwrap();
        assert!(matches_base.matches_with_parents(&event, &parents));
        let matches_unrelated = compile_event_filter(&of_type(vec![target(unrelated)])).unwrap();
        assert!(!matches_unrelated.matches_with_parents(&event, &parents));

        // OfType 仅接受单个 NodeId 字面量操作数。
        assert_eq!(
            compile_event_filter(&of_type(vec![])).unwrap_err(),
            StatusCode::BadHistoryOperationUnsupported
        );
        assert_eq!(
            compile_event_filter(&of_type(vec![target(child.clone()), target(child)])).unwrap_err(),
            StatusCode::BadHistoryOperationUnsupported
        );
        assert_eq!(
            compile_event_filter(&of_type(vec![literal(Variant::String(
                "ProcessAlarm".into()
            ))]))
            .unwrap_err(),
            StatusCode::BadHistoryOperationUnsupported
        );
    }

    #[test]
    fn capacity_is_per_source_and_retention_prunes_old_events() {
        let points =
            points_config("[history]\nenabled = true\ncapacity = 2\nretention_secs = 60\n");
        let store = EventHistoryStore::from_config(&points)
            .expect("config")
            .expect("enabled");
        let now = SystemTime::now();
        store.record("plant", record(1, now, 100, "a"));
        store.record("plant", record(2, now, 100, "b"));
        store.record("plant", record(3, now, 100, "c"));
        store.record("line", record(4, now, 100, "d"));
        let compiled = compile_event_filter(&EventFilter::default()).unwrap();
        let page = store.read_page("plant", None, None, &compiled, 10, 0);
        assert_eq!(page.events.len(), 2);
        assert_eq!(page.events[0].event_id[0], 2);
        assert_eq!(page.events[1].event_id[0], 3);
        let line = store.read_page("line", None, None, &compiled, 10, 0);
        assert_eq!(line.events.len(), 1);

        let old = now - Duration::from_secs(120);
        store.record("line", record(5, old, 100, "old"));
        let line = store.read_page("line", None, None, &compiled, 10, 0);
        assert_eq!(line.events.len(), 1);
        assert_eq!(line.events[0].event_id[0], 4);
    }

    #[test]
    fn retention_uses_receive_time_for_events() {
        let points =
            points_config("[history]\nenabled = true\ncapacity = 8\nretention_secs = 60\n");
        let store = EventHistoryStore::from_config(&points)
            .expect("config")
            .expect("enabled");
        let now = SystemTime::now();
        // 事件时间很旧但刚收到：按接收时间保留。
        let mut delayed = record(1, now - Duration::from_secs(3600), 100, "delayed");
        delayed.receive_time = now;
        store.record("plant", delayed);
        // 事件时间很新但接收时间已过期：读取时被过滤。
        let mut stale = record(2, now, 100, "stale");
        stale.receive_time = now - Duration::from_secs(3600);
        store.record("plant", stale);
        let compiled = compile_event_filter(&EventFilter::default()).unwrap();
        let page = store.read_page("plant", None, None, &compiled, 10, 0);
        assert_eq!(page.events.len(), 1);
        assert_eq!(page.events[0].message, "delayed");

        assert_eq!(store.sweep_expired_at(now + Duration::from_secs(120)), 1);
        let page = store.read_page("plant", None, None, &compiled, 10, 0);
        assert_eq!(page.events.len(), 0);
    }

    #[test]
    fn filter_select_fields_and_pagination() {
        let points = points_config("[history]\nenabled = true\ncapacity = 8\n");
        let store = EventHistoryStore::from_config(&points)
            .expect("config")
            .expect("enabled");
        let start = UNIX_EPOCH + Duration::from_secs(1_000);
        store.record("plant", record(1, start, 600, "low"));
        store.record(
            "plant",
            record(2, start + Duration::from_secs(1), 800, "high"),
        );
        store.record(
            "plant",
            record(3, start + Duration::from_secs(2), 900, "higher"),
        );
        let compiled = compile_event_filter(&filter("Severity", Variant::UInt16(800))).unwrap();
        let page = store.read_page("plant", Some(start), None, &compiled, 1, 0);
        assert_eq!(page.events.len(), 1);
        assert_eq!(page.events[0].message, "high");
        assert!(page.next_offset.is_some());
        let second = store.read_page(
            "plant",
            Some(start),
            None,
            &compiled,
            10,
            page.next_offset.unwrap(),
        );
        assert_eq!(second.events.len(), 1);
        assert_eq!(second.events[0].message, "higher");
        assert!(second.next_offset.is_none());

        let history_event = EventHistoryStore::history_event(&page, &compiled);
        let events = history_event.events.unwrap();
        let fields = events[0].event_fields.as_ref().unwrap();
        assert_eq!(fields.len(), 2);
        assert_eq!(fields[1], Variant::UInt16(800));
    }

    #[test]
    fn delete_events_reports_unknown_ids() {
        let points = points_config("[history]\nenabled = true\ncapacity = 8\n");
        let store = EventHistoryStore::from_config(&points)
            .expect("config")
            .expect("enabled");
        let now = SystemTime::now();
        store.record("plant", record(1, now, 100, "a"));
        store.record("plant", record(2, now, 100, "b"));
        let statuses = store.delete_events(
            "plant",
            &[
                ByteString::from(vec![1u8; 16]),
                ByteString::from(vec![9u8; 16]),
            ],
        );
        assert_eq!(
            statuses,
            vec![StatusCode::Good, StatusCode::BadEventIdUnknown]
        );
        let compiled = compile_event_filter(&EventFilter::default()).unwrap();
        let page = store.read_page("plant", None, None, &compiled, 10, 0);
        assert_eq!(page.events.len(), 1);
        assert_eq!(page.events[0].event_id[0], 2);
    }
    #[test]
    fn sqlite_background_writer_flushes_events_while_store_stays_open() {
        let nanos = SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "opcua-lab-events-flush-{}-{nanos}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let points = points_config(
            "[history]\nenabled = true\ncapacity = 8\nsqlite_path = \"events.sqlite3\"\n",
        );
        let store = EventHistoryStore::from_config_in(&points, &dir)
            .expect("config")
            .expect("enabled");
        let now = SystemTime::now();
        for offset in 0..3u8 {
            store.record(
                "plant",
                record(
                    offset,
                    now + Duration::from_secs(u64::from(offset)),
                    600,
                    "high",
                ),
            );
        }
        store.flush_sqlite();
        let observer = EventHistoryStore::from_config_in(&points, &dir)
            .expect("config")
            .expect("enabled");
        let compiled = compile_event_filter(&EventFilter::default()).unwrap();
        let page = observer.read_page("plant", None, None, &compiled, 10, 0);
        assert_eq!(page.events.len(), 3);
        drop(observer);
        drop(store);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn sqlite_round_trips_events_custom_fields_and_deletes() {
        let nanos = SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir =
            std::env::temp_dir().join(format!("opcua-lab-events-{}-{nanos}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let points = points_config(
            "[history]\nenabled = true\ncapacity = 8\nsqlite_path = \"events.sqlite3\"\n",
        );
        let store = EventHistoryStore::from_config_in(&points, &dir)
            .expect("config")
            .expect("enabled");
        let now = SystemTime::now();
        let mut custom = record(1, now, 600, "high");
        custom
            .fields
            .insert("Temperature".to_owned(), Variant::Double(42.5));
        custom
            .fields
            .insert("Note".to_owned(), Variant::String("persisted".into()));
        store.record("plant", custom.clone());
        drop(store);

        let reopened = EventHistoryStore::from_config_in(&points, &dir)
            .expect("config")
            .expect("enabled");
        let compiled = compile_event_filter(&EventFilter::default()).unwrap();
        let page = reopened.read_page("plant", None, None, &compiled, 10, 0);
        assert_eq!(page.events.len(), 1);
        let loaded = &page.events[0];
        assert_eq!(loaded.event_id, custom.event_id);
        assert_eq!(loaded.event_type, custom.event_type);
        assert_eq!(loaded.source_node, custom.source_node);
        assert_eq!(loaded.message, "high");
        assert_eq!(loaded.fields["Temperature"], Variant::Double(42.5));
        assert_eq!(loaded.fields["Note"], Variant::String("persisted".into()));

        let statuses =
            reopened.delete_events("plant", &[ByteString::from(custom.event_id.clone())]);
        assert_eq!(statuses, vec![StatusCode::Good]);
        drop(reopened);
        let reopened = EventHistoryStore::from_config_in(&points, &dir)
            .expect("config")
            .expect("enabled");
        let page = reopened.read_page("plant", None, None, &compiled, 10, 0);
        assert!(page.events.is_empty());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn merge_from_preserves_distinct_events_and_deduplicates_by_id() {
        let points = points_config("[history]\nenabled = true\ncapacity = 8\n");
        let old = EventHistoryStore::from_config(&points).unwrap().unwrap();
        let new = EventHistoryStore::from_config(&points).unwrap().unwrap();
        let now = SystemTime::now();
        old.record("plant", record(1, now, 600, "same message"));
        old.record("plant", record(2, now, 600, "same message"));
        new.merge_from(&old);
        new.merge_from(&old);
        let compiled = compile_event_filter(&EventFilter::default()).unwrap();
        let page = new.read_page("plant", None, None, &compiled, 10, 0);
        assert_eq!(
            page.events.len(),
            2,
            "同时间同消息但 ID 不同的事件应保留且不重复"
        );
        assert_eq!(page.events[0].event_id[0], 1);
        assert_eq!(page.events[1].event_id[0], 2);
    }
}
