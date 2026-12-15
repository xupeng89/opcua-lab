//! 服务端事件：对象 EventNotifier 开关、阈值监控与 `create_event` 触发。
//!
//! 事件源对象必须显式设置 `EventNotifier = SubscribeToEvents`；open62541-rs 的
//! `ObjectAttributes` 没有对应 builder，这里在 `init()` 之后受控写入 POD 字段。

use comm_config::EventConfig;
use comm_core::{PointQuality, PointStore, PointValue};
use open62541::{DataType as _, Server, ua};
use open62541_sys::{UA_EVENTNOTIFIERTYPE_SUBSCRIBETOEVENTS, UA_NS0ID_BASEEVENTTYPE};
use std::{
    collections::HashMap,
    sync::atomic::{AtomicBool, Ordering},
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
    pub sources: HashMap<String, ua::NodeId>,
}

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
pub(crate) fn monitor_events(
    targets: &[EventTarget],
    rules: &[EventConfig],
    source_names: &HashMap<String, String>,
    store: &PointStore,
    history: Option<&super::history::HistorySlot>,
    running: &AtomicBool,
) {
    let mut active = vec![false; rules.len()];

    while running.load(Ordering::Relaxed) {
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
                    let Some(source) = target.sources.get(&rule.source) else {
                        continue;
                    };
                    let Ok(localized) = ua::LocalizedText::new("zh-CN", &message) else {
                        comm_core::log_err!(
                            "[Event:{}] 生成事件消息失败（可能含非法字符）",
                            rule.id
                        );
                        continue;
                    };
                    match target.server.create_event(
                        source,
                        &ua::NodeId::ns0(UA_NS0ID_BASEEVENTTYPE),
                        rule.severity,
                        &localized,
                    ) {
                        Ok(event_id) => {
                            if !recorded && let Some(slot) = history {
                                super::history::current_store(slot).record_event(
                                    &rule.source,
                                    source_name,
                                    rule.severity,
                                    &message,
                                    time_ns,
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

        thread::sleep(Duration::from_millis(250));
    }
}
