//! 服务端事件：事件源 `EventNotifier`、阈值规则的上升沿监控与 async-opcua 事件通知。
//!
//! 事件不是点位，也不写入地址空间；它只引用一个已存在的事件源对象和一个数值点位。
//! 服务端按当前 PointStore 值做上升沿检测，避免阈值持续越限时每个采样周期都刷事件。

use std::{
    collections::{BTreeMap, HashMap},
    sync::atomic::{AtomicU64, Ordering},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use comm_core::{PointQuality, PointValue};
use comm_points::{
    EventConfig, EventFieldValue, EventTypeConfig, event_type_by_reference, event_type_field,
    resolve_event_field,
};
use opcua::nodes::{BaseEventType, Event, EventField};
use opcua::server::SubscriptionCache;
use opcua::types::{
    AttributeId, ByteString, DateTime, LocalizedText, NodeId, NumericRange, ObjectTypeId,
    QualifiedName, UAString, Variant,
};
use tokio_util::sync::CancellationToken;

use crate::mapping::system_time_to_datetime;
use crate::server::event_history::HistoryEventRecord;
use crate::server::node_manager::ServerShared;

static EVENT_SEQUENCE: AtomicU64 = AtomicU64::new(1);

/// 把点位值转成阈值比较用的 f64；只接受配置校验允许的标量数值类型。
fn numeric_value(value: &PointValue) -> Option<f64> {
    match value {
        PointValue::Int32(value) => Some(f64::from(*value)),
        PointValue::Int64(value) => Some(*value as f64),
        PointValue::Double(value) => Some(*value),
        _ => None,
    }
}

/// 生成 16 字节 EventId（当前纳秒时间 + 进程内自增序号）。
fn next_event_id() -> Vec<u8> {
    let sequence = EVENT_SEQUENCE.fetch_add(1, Ordering::Relaxed);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_nanos() as u64);
    let mut bytes = Vec::with_capacity(16);
    bytes.extend_from_slice(&nanos.to_be_bytes());
    bytes.extend_from_slice(&sequence.to_be_bytes());
    bytes
}

fn field_value_to_variant(value: EventFieldValue) -> Variant {
    match value {
        EventFieldValue::Boolean(flag) => Variant::Boolean(flag),
        EventFieldValue::Int32(number) => Variant::Int32(number),
        EventFieldValue::Int64(number) => Variant::Int64(number),
        EventFieldValue::Double(number) => Variant::Double(number),
        EventFieldValue::String(text) => Variant::String(text.replace('\0', " ").into()),
        EventFieldValue::DoubleArray(numbers) => Variant::from(numbers),
        EventFieldValue::Int32Array(numbers) => Variant::from(numbers),
    }
}

/// 配置规则与自定义事件类型生成的事件值；按字段名响应自定义字段查询。
struct ConfigEvent {
    base: BaseEventType,
    fields: BTreeMap<String, Variant>,
}

impl EventField for ConfigEvent {
    fn get_value(
        &self,
        attribute_id: AttributeId,
        index_range: &NumericRange,
        remaining_path: &[QualifiedName],
    ) -> Variant {
        if let [field] = remaining_path
            && attribute_id == AttributeId::Value
            && matches!(index_range, NumericRange::None)
            && let Some(value) = self.fields.get(field.name.as_ref())
        {
            return value.clone();
        }
        self.base
            .get_value(attribute_id, index_range, remaining_path)
    }
}

impl Event for ConfigEvent {
    fn get_field(
        &self,
        type_definition_id: &NodeId,
        attribute_id: AttributeId,
        index_range: &NumericRange,
        browse_path: &[QualifiedName],
    ) -> Variant {
        let base_type: NodeId = ObjectTypeId::BaseEventType.into();
        if type_definition_id == &base_type || type_definition_id == &self.base.event_type {
            if let [field] = browse_path
                && attribute_id == AttributeId::Value
                && matches!(index_range, NumericRange::None)
                && let Some(value) = self.fields.get(field.name.as_ref())
            {
                return value.clone();
            }
            return self.base.get_value(attribute_id, index_range, browse_path);
        }
        Variant::Empty
    }

    fn time(&self) -> &DateTime {
        &self.base.time
    }

    fn event_type_id(&self) -> &NodeId {
        &self.base.event_type
    }
}

fn build_custom_fields(
    rule: &EventConfig,
    type_id: &str,
    event_type_defs: &[EventTypeConfig],
    value: f64,
) -> anyhow::Result<BTreeMap<String, Variant>> {
    let mut fields = BTreeMap::new();
    for name in rule.fields.keys() {
        let Some(field) = event_type_field(event_type_defs, type_id, name) else {
            continue;
        };
        let resolved = resolve_event_field(rule, field, &rule.fields[name], value)?;
        fields.insert(name.clone(), field_value_to_variant(resolved));
    }
    Ok(fields)
}

/// 事件监控任务：按固定节拍检查 PointStore，越限上升沿向订阅缓存推送一次事件。
#[allow(clippy::too_many_arguments)]
pub(crate) async fn run_event_monitor(
    rules: Vec<EventConfig>,
    event_type_defs: Vec<EventTypeConfig>,
    source_names: HashMap<String, String>,
    shared: ServerShared,
    subscriptions: std::sync::Arc<SubscriptionCache>,
    cancel: CancellationToken,
) -> Result<(), String> {
    let mut active = vec![false; rules.len()];
    let mut interval = tokio::time::interval(Duration::from_millis(250));
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    // 跳过 interval 的首次立即 tick，避免服务端刚启动就做一次无意义扫描。
    interval.tick().await;

    loop {
        tokio::select! {
            biased;
            _ = cancel.cancelled() => break Ok(()),
            _ = interval.tick() => {
                scan_rules(
                    &rules,
                    &mut active,
                    &event_type_defs,
                    &source_names,
                    &shared,
                    &subscriptions,
                );
            }
        }
    }
}

fn scan_rules(
    rules: &[EventConfig],
    active: &mut [bool],
    event_type_defs: &[EventTypeConfig],
    source_names: &HashMap<String, String>,
    shared: &ServerShared,
    subscriptions: &SubscriptionCache,
) {
    for (index, rule) in rules.iter().enumerate() {
        if !rule.enabled {
            active[index] = false;
            continue;
        }
        // 单次读取同时用于边沿检测、消息取值和事件 Time（点位源时间戳）。
        let Some(state) = shared
            .point_store
            .get(&rule.point)
            .ok()
            .filter(|state| state.quality == PointQuality::Good)
        else {
            // Bad/缺失时复位边沿，恢复 Good 后仍越限可以重新报一次。
            active[index] = false;
            continue;
        };
        let Some(value) = numeric_value(&state.value) else {
            active[index] = false;
            continue;
        };
        let triggered = rule.condition.matches(value, rule.threshold);
        if triggered && !active[index] {
            emit_rule_event(
                rule,
                value,
                state.timestamp,
                event_type_defs,
                source_names,
                shared,
                subscriptions,
            );
        }
        active[index] = triggered;
    }
}

fn emit_rule_event(
    rule: &EventConfig,
    value: f64,
    source_time: SystemTime,
    event_type_defs: &[EventTypeConfig],
    source_names: &HashMap<String, String>,
    shared: &ServerShared,
    subscriptions: &SubscriptionCache,
) {
    let event_id = next_event_id();
    let source_node = shared
        .event_sources
        .read()
        .unwrap_or_else(|e| e.into_inner())
        .get(&rule.source)
        .cloned();
    let Some(source_node) = source_node else {
        comm_core::log_err!(
            "[Event:{}] 事件源 {} 未在地址空间注册，跳过",
            rule.id,
            rule.source
        );
        return;
    };
    let event_type = match rule.event_type.as_deref() {
        None => NodeId::from(ObjectTypeId::BaseEventType),
        Some(reference) => {
            let Some(def) = event_type_by_reference(event_type_defs, reference) else {
                comm_core::log_err!("[Event:{}] 自定义事件类型不存在: {}", rule.id, reference);
                return;
            };
            let Some(node_id) = shared
                .event_types
                .read()
                .unwrap_or_else(|e| e.into_inner())
                .get(&def.id)
                .cloned()
            else {
                comm_core::log_err!(
                    "[Event:{}] 自定义事件类型 {} 未在 Server 命名空间暴露，跳过",
                    rule.id,
                    def.id
                );
                return;
            };
            node_id
        }
    };
    let custom_fields = match rule.event_type.as_deref() {
        None => BTreeMap::new(),
        Some(reference) => {
            let Some(def) = event_type_by_reference(event_type_defs, reference) else {
                return;
            };
            match build_custom_fields(rule, &def.id, event_type_defs, value) {
                Ok(fields) => fields,
                Err(error) => {
                    comm_core::log_err!("[Event:{}] 生成自定义字段失败: {error:#}", rule.id);
                    return;
                }
            }
        }
    };

    let source_name = source_names
        .get(&rule.source)
        .cloned()
        .unwrap_or_else(|| rule.source.clone());
    let message = rule.message(value).replace('\0', " ");
    let now = DateTime::now();
    let event_time = system_time_to_datetime(source_time);
    let base = BaseEventType {
        event_id: ByteString::from(event_id.clone()),
        event_type,
        source_node,
        source_name: UAString::from(source_name.as_str()),
        time: event_time,
        receive_time: now,
        local_time: None,
        message: LocalizedText {
            locale: UAString::from("zh-CN"),
            text: UAString::from(message.as_str()),
        },
        severity: rule.severity,
        ..Default::default()
    };
    if let Some(event_history) = shared.event_history.as_ref() {
        event_history.record(
            &rule.source,
            HistoryEventRecord {
                event_id: event_id.clone(),
                event_type: base.event_type.clone(),
                source_node: base.source_node.clone(),
                source_name: base.source_name.to_string(),
                time: source_time,
                receive_time: SystemTime::now(),
                locale: base.message.locale.to_string(),
                message: base.message.text.to_string(),
                severity: rule.severity,
                fields: custom_fields.clone(),
            },
        );
    }
    let event = ConfigEvent {
        base,
        fields: custom_fields,
    };
    let source_node = event.base.source_node.clone();
    subscriptions.notify_events(std::iter::once((&event as &dyn Event, &source_node)));
    shared
        .counters
        .event_triggers
        .fetch_add(1, Ordering::Relaxed);
    comm_core::log_out!(
        "[Event:{}] source={} point={} value={:.3} severity={} id={event_id:02x?}",
        rule.id,
        rule.source,
        rule.point,
        value,
        rule.severity
    );
}
