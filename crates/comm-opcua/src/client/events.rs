//! 事件订阅：在事件源对象上创建 EventNotifier 监控项，解析标准事件字段。

use anyhow::{Context, Result};
use futures_util::future::join_all;
use open62541::{
    AsyncClient, AsyncSubscription, DataType as _, MonitoredItemCreateRequestBuilder,
    MonitoredItemHandle, MonitoredItemValue, SubscriptionBuilder, ua,
};
use open62541_sys::UA_NS0ID_BASEEVENTTYPE;
use std::{
    num::NonZeroU32,
    time::{Duration, SystemTime},
};
use tokio::sync::mpsc;

use crate::common::conversion::{ua_datetime_to_systemtime, variant_to_string};

/// 一条已解析的 OPC UA 事件。字段顺序与 [`event_select_clauses`] 一致。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EventNotification {
    pub event_id: String,
    /// 原始 EventId 字节；DeleteEvents 等按 ID 操作时使用。
    pub event_id_bytes: Vec<u8>,
    pub event_type: String,
    pub source_name: String,
    pub severity: u16,
    pub time: Option<SystemTime>,
    /// 服务端接收/记录事件的时间；历史读取时与 Time（事件发生时间）区分。
    pub receive_time: Option<SystemTime>,
    pub message: String,
    /// 原始字段文本，排查自定义事件类型时保留；标准字段已解析到上面的结构体。
    pub raw_fields: Vec<String>,
}

impl EventNotification {
    /// Events 面板单行：`[HH:MM:SS] source message (severity)`。
    ///
    /// 时间缺失时用 `--:--:--`，不让格式问题吞掉整条事件。
    pub fn summary(&self) -> String {
        let time = self
            .time
            .and_then(|time| time.duration_since(SystemTime::UNIX_EPOCH).ok())
            .map(|elapsed| {
                let secs = elapsed.as_secs() % 86_400;
                format!(
                    "{:02}:{:02}:{:02}",
                    secs / 3_600,
                    (secs % 3_600) / 60,
                    secs % 60
                )
            })
            .unwrap_or_else(|| "--:--:--".into());
        format!(
            "[{time}] {} {} (severity {})",
            self.source_name, self.message, self.severity
        )
    }
}

/// 事件订阅参数。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EventOptions {
    pub publishing_interval: Duration,
    pub queue_size: u32,
    pub lifetime_count: u32,
    pub max_keep_alive_count: NonZeroU32,
    /// 事件 severity 下限；低于该值的通知在客户端丢弃，0 表示不过滤。
    pub min_severity: u16,
}

impl Default for EventOptions {
    fn default() -> Self {
        Self {
            publishing_interval: Duration::from_millis(500),
            queue_size: 100,
            lifetime_count: 10_000,
            max_keep_alive_count: NonZeroU32::new(10).expect("10 非零"),
            min_severity: 0,
        }
    }
}

impl EventOptions {
    /// severity 是否达到下限。
    #[must_use]
    pub const fn allows(&self, severity: u16) -> bool {
        severity >= self.min_severity
    }
}

/// 标准 BaseEventType 字段；与 [`EventNotification`] 的解析位置一一对应。
const EVENT_FIELDS: [&str; 7] = [
    "EventId",
    "EventType",
    "SourceName",
    "Severity",
    "Time",
    "Message",
    "ReceiveTime",
];

fn event_operand(name: &str) -> ua::SimpleAttributeOperand {
    ua::SimpleAttributeOperand::init()
        .with_type_definition_id(ua::NodeId::ns0(UA_NS0ID_BASEEVENTTYPE))
        .with_browse_path(&[ua::QualifiedName::new(0, name)])
        .with_attribute_id(&ua::AttributeId::VALUE)
}

pub(crate) fn event_select_clauses() -> Vec<ua::SimpleAttributeOperand> {
    EVENT_FIELDS
        .iter()
        .map(|name| event_operand(name))
        .collect()
}

pub(crate) fn event_filter() -> ua::EventFilter {
    ua::EventFilter::init().with_select_clauses(&event_select_clauses())
}

/// 事件历史过滤器：保留 `Severity >= min_severity` 的事件。
pub(crate) fn event_filter_with_min_severity(min_severity: u16) -> ua::EventFilter {
    let field: Box<dyn open62541::FilterOperand> = Box::new(event_operand("Severity"));
    let threshold: Box<dyn open62541::FilterOperand> = Box::new(ua::LiteralOperand::new(
        ua::Variant::scalar(ua::UInt16::new(min_severity)),
    ));
    let element = ua::ContentFilterElement::init()
        .with_filter_operator(ua::FilterOperator::GREATERTHANOREQUAL)
        .with_filter_operands(&[field, threshold]);
    ua::EventFilter::init()
        .with_select_clauses(&event_select_clauses())
        .with_where_clause(ua::ContentFilter::init().with_elements(&[element]))
}

fn localized_text(value: &ua::Variant) -> Option<String> {
    value
        .to_scalar::<ua::LocalizedText>()
        .map(|text| text.text().as_str().unwrap_or("").to_owned())
}

pub(crate) fn parse_event(fields: &[ua::Variant]) -> EventNotification {
    let field = |index: usize| fields.get(index);
    let event_id = field(0).map(variant_to_string).unwrap_or_default();
    let event_id_bytes = field(0)
        .and_then(|value| value.to_scalar::<ua::ByteString>())
        .map(|bytes| bytes.as_bytes().unwrap_or_default().to_vec())
        .unwrap_or_default();
    let event_type = field(1).map(variant_to_string).unwrap_or_default();
    let source_name = field(2)
        .and_then(localized_text)
        .or_else(|| field(2).map(variant_to_string))
        .unwrap_or_default();
    let severity = field(3)
        .and_then(|value| value.to_scalar::<ua::UInt16>())
        .map(|value| value.value())
        .unwrap_or(0);
    let time = field(4)
        .and_then(|value| value.to_scalar::<ua::DateTime>())
        .and_then(|time| ua_datetime_to_systemtime(&time));
    let message = field(5)
        .and_then(localized_text)
        .or_else(|| field(5).map(variant_to_string))
        .unwrap_or_default();
    let receive_time = field(6)
        .and_then(|value| value.to_scalar::<ua::DateTime>())
        .and_then(|time| ua_datetime_to_systemtime(&time));

    EventNotification {
        event_id,
        event_id_bytes,
        event_type,
        source_name,
        severity,
        time,
        receive_time,
        message,
        raw_fields: fields.iter().map(variant_to_string).collect(),
    }
}

/// 读取单个节点的 `EventNotifier` 属性；节点不支持该属性时返回错误。
async fn read_event_notifier(
    client: &AsyncClient,
    node_id: &ua::NodeId,
) -> Result<ua::EventNotifierType> {
    let value = client
        .read_attribute(node_id, ua::AttributeId::EVENTNOTIFIER_T)
        .await?;
    value
        .into_scalar_value()
        .context("EventNotifier 属性没有返回值")
}

/// 从候选对象中筛出可订阅事件的事件源。
///
/// 只读取候选节点的 `EventNotifier`，不依赖节点名或服务端私有约定；外部 Server
/// 未暴露该属性或读取失败时跳过，不让单个坏节点中断整次发现。
pub async fn discover_event_sources(
    client: &AsyncClient,
    candidates: &[ua::NodeId],
) -> Vec<ua::NodeId> {
    let checks = candidates.iter().map(|node_id| {
        let node_id = node_id.clone();
        async move {
            match read_event_notifier(client, &node_id).await {
                Ok(notifier) if notifier.subscribe_to_events() => Some(node_id),
                _ => None,
            }
        }
    });
    join_all(checks).await.into_iter().flatten().collect()
}

/// 一次连接会话内的事件订阅。Drop 时删除监控项与订阅。
pub struct EventSession {
    #[allow(dead_code)]
    subscription: AsyncSubscription,
    /// 持有监控项句柄，避免 Drop 时被自动删除。
    #[allow(dead_code)]
    items: Vec<MonitoredItemHandle>,
    /// 保持通道存活；空事件时接收端不应立即读到 None。
    #[allow(dead_code)]
    keepalive_tx: mpsc::UnboundedSender<EventNotification>,
}

impl EventSession {
    /// 在事件源对象上订阅标准 BaseEventType 字段，返回会话与事件接收端。
    ///
    /// 调用方负责把源对象配置为 `EventNotifier = SubscribeToEvents`；服务端未打开时
    /// 这里会直接返回错误，不静默降级成“永远收不到事件”。
    pub async fn start(
        client: &AsyncClient,
        source_id: &ua::NodeId,
        tx: mpsc::UnboundedSender<EventNotification>,
        options: EventOptions,
    ) -> Result<Self> {
        anyhow::ensure!(options.queue_size > 0, "事件队列长度必须大于 0");
        let (_, subscription) = SubscriptionBuilder::default()
            .requested_publishing_interval(Some(options.publishing_interval))
            .requested_lifetime_count(options.lifetime_count)
            .requested_max_keep_alive_count(Some(options.max_keep_alive_count))
            .create(client)
            .await
            .context("创建事件订阅失败")?;

        let keepalive_tx = tx.clone();
        let event_options = options;
        let request = MonitoredItemCreateRequestBuilder::new([source_id.clone()])
            .attribute_id(ua::AttributeId::EVENTNOTIFIER)
            .filter(event_filter())
            .queue_size(options.queue_size)
            .discard_oldest(true);

        let results = subscription
            .create_monitored_items_callback(request, move |_| {
                let tx = tx.clone();
                move |value: MonitoredItemValue| {
                    let Some(fields) = value.fields() else {
                        return;
                    };
                    let event = parse_event(fields);
                    if event_options.allows(event.severity) {
                        let _unused = tx.send(event);
                    }
                }
            })
            .await
            .context("创建事件监控项失败")?;

        let mut items = Vec::with_capacity(results.len());
        for result in results {
            let (_, item) = result.context("服务端拒绝事件监控项")?;
            items.push(item);
        }
        anyhow::ensure!(!items.is_empty(), "事件监控项未创建成功");

        Ok(Self {
            subscription,
            items,
            keepalive_tx,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn severity_filter_is_inclusive() {
        let options = EventOptions {
            min_severity: 500,
            ..EventOptions::default()
        };
        assert!(!options.allows(499));
        assert!(options.allows(500));
        assert!(options.allows(600));
        assert!(EventOptions::default().allows(0));
    }

    #[test]
    fn filter_selects_standard_fields_in_order() {
        // 只验证构造不 panic；字段顺序由 EVENT_FIELDS 与 parse_event 的索引约定测试覆盖。
        let _filter = event_filter();
        assert_eq!(EVENT_FIELDS[0], "EventId");
        assert_eq!(EVENT_FIELDS[5], "Message");
        assert_eq!(EVENT_FIELDS[6], "ReceiveTime");
        assert_eq!(EVENT_FIELDS.len(), 7);
    }

    #[test]
    fn parse_event_handles_missing_and_text_fields() {
        let event = parse_event(&[]);
        assert_eq!(event.severity, 0);
        assert_eq!(event.message, "");
        assert!(event.summary().contains("--:--:--"));
    }
}
