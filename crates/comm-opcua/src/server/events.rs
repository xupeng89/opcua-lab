//! 服务端事件：对象 EventNotifier 开关、阈值监控与 `create_event` 触发。
//!
//! 事件源对象必须显式设置 `EventNotifier = SubscribeToEvents`；open62541-rs 的
//! `ObjectAttributes` 没有对应 builder，这里在 `init()` 之后受控写入 POD 字段。

use crate::data_source::WriteStats;
use comm_config::{EventConfig, EventFieldValue, EventTypeConfig};
use comm_core::{PointQuality, PointStore, PointValue};
use open62541::{DataType as _, Server, ua};
use open62541_sys::{UA_EVENTNOTIFIERTYPE_SUBSCRIBETOEVENTS, UA_NS0ID_BASEEVENTTYPE};
use std::{
    collections::{BTreeMap, HashMap},
    sync::{
        Arc, RwLock,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::Duration,
};

/// 给对象属性打开 EventNotifier；必须在 `add_object_node` 之前调用。
pub(crate) fn with_event_notifier(mut attributes: ua::ObjectAttributes) -> ua::ObjectAttributes {
    // SAFETY: `ObjectAttributes::init()` 已完成初始化；eventNotifier 与 specifiedAttributes
    // 都是 POD 字段。显式写 specifiedAttributes 的第 7 位（EventNotifier），否则
    // open62541 会忽略该字段。
    unsafe {
        let raw = attributes.as_mut_ptr();
        (*raw).eventNotifier = UA_EVENTNOTIFIERTYPE_SUBSCRIBETOEVENTS as u8;
        (*raw).specifiedAttributes |= 1 << 7;
    }
    attributes
}

/// 单个 Server 的事件源映射：配置里的对象 ID → 本连接命名空间下的 NodeId。
pub(crate) struct EventTarget {
    pub server: Server,
    pub sources: Arc<RwLock<HashMap<String, ua::NodeId>>>,
    pub event_types: Arc<RwLock<HashMap<String, ua::NodeId>>>,
}

/// 事件监控线程共享的规则快照；增量热更新写入新规则并递增 `version`。
pub(crate) struct EventMonitorConfig {
    pub rules: Vec<EventConfig>,
    pub event_type_defs: Vec<EventTypeConfig>,
    pub source_names: HashMap<String, String>,
    pub version: u64,
}

pub(crate) type EventConfigSlot = Arc<RwLock<EventMonitorConfig>>;

/// 把点位值转成阈值比较用的 f64；只接受配置校验允许的标量数值类型。
fn numeric_value(value: &PointValue) -> Option<f64> {
    match value {
        PointValue::Int32(value) => Some(f64::from(*value)),
        PointValue::Int64(value) => Some(*value as f64),
        PointValue::Double(value) => Some(*value),
        _ => None,
    }
}

/// 事件监控线程：按固定节拍检查 PointStore，越限上升沿触发一次事件。
///
/// 上升沿而不是每次采样都触发：阈值持续越限只报一次，回落后再次越限才重新报。
/// 按规则 fields 构造 `KeyValueMap`，并返回同值的类型化字段供事件历史持久化；
/// 无字段配置时 `KeyValueMap` 为 `None`（走普通 create_event）。
fn build_event_fields(
    rule: &EventConfig,
    type_id: &str,
    event_type_defs: &[EventTypeConfig],
    value: f64,
) -> anyhow::Result<(Option<ua::KeyValueMap>, BTreeMap<String, EventFieldValue>)> {
    let mut pairs = Vec::new();
    let mut extra_fields = BTreeMap::new();
    for (name, raw) in &rule.fields {
        let Some(field) = comm_config::event_type_field(event_type_defs, type_id, name) else {
            continue;
        };
        let resolved = comm_config::resolve_event_field(rule, field, raw, value)?;
        extra_fields.insert(name.clone(), resolved.clone());
        let variant = match resolved {
            EventFieldValue::Boolean(flag) => ua::Variant::scalar(ua::Boolean::new(flag)),
            EventFieldValue::Int32(number) => ua::Variant::scalar(ua::Int32::new(number)),
            EventFieldValue::Int64(number) => ua::Variant::scalar(ua::Int64::new(number)),
            EventFieldValue::Double(number) => ua::Variant::scalar(ua::Double::new(number)),
            EventFieldValue::String(text) => ua::Variant::scalar(ua::String::new(&text)?),
            EventFieldValue::DoubleArray(numbers) => {
                let values = numbers
                    .iter()
                    .map(|number| ua::Double::new(*number))
                    .collect::<Vec<_>>();
                ua::Variant::array(ua::Array::from_slice(&values))
            }
            EventFieldValue::Int32Array(numbers) => {
                let values = numbers
                    .iter()
                    .map(|number| ua::Int32::new(*number))
                    .collect::<Vec<_>>();
                ua::Variant::array(ua::Array::from_slice(&values))
            }
        };
        pairs.push((ua::QualifiedName::new(0, &format!("/{name}")), variant));
    }
    if pairs.is_empty() {
        return Ok((None, extra_fields));
    }
    let refs = pairs
        .iter()
        .map(|(key, value)| (key, value))
        .collect::<Vec<_>>();
    Ok((Some(ua::KeyValueMap::from_slice(&refs)), extra_fields))
}

/// 规则热更新后按规则内容继承未变规则的边沿状态，避免编辑其他规则时
/// 当前仍越限的规则被当成新的上升沿重复触发。
fn carry_active_rules(
    previous_rules: &[EventConfig],
    previous_active: &[bool],
    next_rules: &[EventConfig],
) -> Vec<bool> {
    let previous: HashMap<&str, (&EventConfig, bool)> = previous_rules
        .iter()
        .zip(previous_active.iter().copied())
        .map(|(rule, active)| (rule.id.as_str(), (rule, active)))
        .collect();
    next_rules
        .iter()
        .map(|rule| {
            previous
                .get(rule.id.as_str())
                .is_some_and(|(old, active)| *old == rule && *active)
        })
        .collect()
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn monitor_events(
    targets: &[EventTarget],
    config: &RwLock<EventMonitorConfig>,
    store: &PointStore,
    history: Option<&super::history::HistorySlot>,
    stats: &WriteStats,
    running: &AtomicBool,
) {
    let mut active = Vec::new();
    let mut active_rules = Vec::new();
    let mut active_version = u64::MAX;

    while running.load(Ordering::Relaxed) {
        let config = config.read().unwrap_or_else(|err| err.into_inner());
        if config.version != active_version {
            active = carry_active_rules(&active_rules, &active, &config.rules);
            active_rules = config.rules.clone();
            active_version = config.version;
        }
        let rules = &config.rules;
        let event_type_defs = &config.event_type_defs;
        let source_names = &config.source_names;
        for (index, rule) in rules.iter().enumerate() {
            if !rule.enabled {
                continue;
            }

            // 单次读取同时用于边沿检测、消息取值和事件 Time（点位源时间戳）。
            let Some(state) = store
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
                let time_ns = super::history::unix_nanos(state.timestamp);
                let source_name = source_names
                    .get(&rule.source)
                    .map(String::as_str)
                    .unwrap_or(&rule.source);
                let message = rule.message(value).replace('\0', " ");

                let mut recorded = false;
                for target in targets {
                    let Some(source) = target
                        .sources
                        .read()
                        .unwrap_or_else(|err| err.into_inner())
                        .get(&rule.source)
                        .cloned()
                    else {
                        continue;
                    };
                    let Ok(localized) = ua::LocalizedText::new("zh-CN", &message) else {
                        comm_core::log_err!(
                            "[Event:{}] 生成事件消息失败（可能含非法字符）",
                            rule.id
                        );
                        continue;
                    };
                    let (event_type_id, fields, extra_fields) = match rule.event_type.as_deref() {
                        None => (
                            ua::NodeId::ns0(UA_NS0ID_BASEEVENTTYPE),
                            None,
                            BTreeMap::new(),
                        ),
                        Some(type_id) => {
                            if !event_type_defs.iter().any(|item| item.id == type_id) {
                                comm_core::log_err!(
                                    "[Event:{}] 自定义事件类型不存在: {}",
                                    rule.id,
                                    type_id
                                );
                                continue;
                            }
                            let Some(type_node) = target
                                .event_types
                                .read()
                                .unwrap_or_else(|err| err.into_inner())
                                .get(type_id)
                                .cloned()
                            else {
                                comm_core::log_err!(
                                    "[Event:{}] 自定义事件类型 {} 未在该 Server 命名空间暴露，跳过",
                                    rule.id,
                                    type_id
                                );
                                continue;
                            };
                            match build_event_fields(rule, type_id, event_type_defs, value) {
                                Ok((fields, extra_fields)) => (type_node, fields, extra_fields),
                                Err(error) => {
                                    comm_core::log_err!(
                                        "[Event:{}] 生成自定义字段失败: {error:#}",
                                        rule.id
                                    );
                                    continue;
                                }
                            }
                        }
                    };
                    let triggered = match &fields {
                        Some(fields) => target.server.create_event_with_fields(
                            &source,
                            &event_type_id,
                            rule.severity,
                            &localized,
                            fields,
                        ),
                        None => target.server.create_event(
                            &source,
                            &event_type_id,
                            rule.severity,
                            &localized,
                        ),
                    };
                    match triggered {
                        Ok(event_id) => {
                            stats.event_triggers.fetch_add(1, Ordering::Relaxed);
                            if !recorded && let Some(slot) = history {
                                super::history::current_store(slot).record_event_with_fields(
                                    &rule.source,
                                    source_name,
                                    rule.severity,
                                    &message,
                                    time_ns,
                                    &event_type_id,
                                    extra_fields.clone(),
                                );
                                recorded = true;
                            }
                            comm_core::log_out!(
                                "[Event:{}] source={} point={} value={:.3} severity={} id={:?}",
                                rule.id,
                                rule.source,
                                rule.point,
                                value,
                                rule.severity,
                                event_id
                            );
                        }
                        Err(error) => comm_core::log_err!(
                            "[Event:{}] 触发失败 source={} point={}: {error:#}",
                            rule.id,
                            rule.source,
                            rule.point
                        ),
                    }
                }
            }

            active[index] = triggered;
        }
        drop(config);

        thread::sleep(Duration::from_millis(250));
    }
}


#[cfg(test)]
mod tests {
    use super::*;
    use comm_config::EventCondition;

    fn rule(id: &str, threshold: f64) -> EventConfig {
        EventConfig {
            id: id.into(),
            display_name: id.into(),
            source: "Process".into(),
            point: "Temperature".into(),
            condition: EventCondition::Above,
            threshold,
            severity: 600,
            message: None,
            event_type: None,
            fields: BTreeMap::new(),
            enabled: true,
        }
    }

    #[test]
    fn carry_active_rules_preserves_unchanged_rules_only() {
        let high = rule("High", 50.0);
        let low = rule("Low", 10.0);
        let previous_rules = vec![high.clone(), low.clone()];
        let previous_active = vec![true, true];

        let mut changed_low = low.clone();
        changed_low.threshold = 11.0;
        let added = rule("Added", 1.0);
        let next_rules = vec![changed_low, high.clone(), added];

        let active = carry_active_rules(&previous_rules, &previous_active, &next_rules);
        assert_eq!(active, vec![false, true, false]);
    }
}
