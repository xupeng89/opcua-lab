//! 事件订阅：在事件源对象上创建 EventNotifier 监控项，解析标准事件字段。
//!
//! 事件监控项复用 async-opcua 的通用订阅能力：`CreateSubscription` + 普通
//! `CreateMonitoredItems`（`AttributeId::EventNotifier` + `EventFilter`），通知经
//! `EventCallback` 进入 `on_event`，无需上游额外的事件专用 Session API。

use anyhow::{Context, Result, ensure};
use futures_util::future::join_all;
use opcua::client::{EventCallback, MonitoredItem};
use opcua::types::{
    AttributeId, ContentFilter, ContentFilterElement, EventFilter, EventNotifierType,
    ExtensionObject, FilterOperator, LiteralOperand, MonitoredItemCreateRequest, MonitoringMode,
    MonitoringParameters, NodeId, ObjectTypeId, QualifiedName, ReadValueId, SimpleAttributeOperand,
    TimestampsToReturn, Variant,
};
use std::{
    num::NonZeroU32,
    sync::Arc,
    time::{Duration, SystemTime},
};
use tokio::sync::mpsc;

use crate::client::attributes::read_attribute;
use crate::client::{ClientHandle, NodeRef};
use crate::mapping::{datetime_to_system_time, variant_to_string};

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
    /// 订阅时通过 `EventOptions::extra_fields` 声明的自定义字段（按声明顺序，展示文本）。
    pub extra_fields: Vec<(String, String)>,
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
        let base = format!(
            "[{time}] {} {} (severity {})",
            self.source_name, self.message, self.severity
        );
        if self.extra_fields.is_empty() {
            base
        } else {
            let extras = self
                .extra_fields
                .iter()
                .map(|(name, value)| format!("{name}={value}"))
                .collect::<Vec<_>>()
                .join(", ");
            format!("{base} | {extras}")
        }
    }
}

/// 事件订阅参数。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EventOptions {
    pub publishing_interval: Duration,
    pub queue_size: u32,
    pub lifetime_count: u32,
    pub max_keep_alive_count: NonZeroU32,
    /// 事件 severity 下限；低于该值的通知在客户端丢弃，0 表示不过滤。
    pub min_severity: u16,
    /// 额外选择的自定义事件字段名（按 ns0 BrowseName 匹配）；缺省只选择标准字段。
    pub extra_fields: Vec<String>,
}

impl Default for EventOptions {
    fn default() -> Self {
        Self {
            publishing_interval: Duration::from_millis(500),
            queue_size: 100,
            lifetime_count: 10_000,
            max_keep_alive_count: NonZeroU32::new(10).expect("10 非零"),
            min_severity: 0,
            extra_fields: Vec::new(),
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

fn event_operand(name: &str) -> SimpleAttributeOperand {
    SimpleAttributeOperand {
        type_definition_id: ObjectTypeId::BaseEventType.into(),
        browse_path: Some(vec![QualifiedName::new(0, name)]),
        attribute_id: AttributeId::Value as u32,
        index_range: Default::default(),
    }
}

#[cfg(test)]
pub(crate) fn event_select_clauses() -> Vec<SimpleAttributeOperand> {
    select_clauses_for(&[])
}

/// 标准 7 字段 + 当前订阅声明的自定义字段。
fn select_clauses_for(extra_fields: &[String]) -> Vec<SimpleAttributeOperand> {
    EVENT_FIELDS
        .iter()
        .map(|name| event_operand(name))
        .chain(extra_fields.iter().map(|name| event_operand(name)))
        .collect()
}

#[cfg(test)]
pub(crate) fn event_filter() -> EventFilter {
    EventFilter {
        select_clauses: Some(event_select_clauses()),
        ..Default::default()
    }
}

/// 按 severity 下限与额外字段构造事件滤镜：`min_severity > 0` 时带 WhereClause。
pub(crate) fn event_filter_with_fields(min_severity: u16, extra_fields: &[String]) -> EventFilter {
    let clauses = select_clauses_for(extra_fields);
    if min_severity == 0 {
        return EventFilter {
            select_clauses: Some(clauses),
            ..Default::default()
        };
    }
    let where_clause = ContentFilter {
        elements: Some(vec![ContentFilterElement {
            filter_operator: FilterOperator::GreaterThanOrEqual,
            filter_operands: Some(vec![
                ExtensionObject::from_message(event_operand("Severity")),
                ExtensionObject::from_message(LiteralOperand {
                    value: Variant::UInt16(min_severity),
                }),
            ]),
        }]),
    };
    EventFilter {
        select_clauses: Some(clauses),
        where_clause,
    }
}

/// 事件过滤器：SelectClauses 为 7 个标准字段，并保留 `Severity >= min_severity` 的事件。
///
/// 可直接用于自建的事件监控项；[`EventSession`] 在 `min_severity > 0` 时自动使用它，
/// 把过滤下推到服务端（服务端拒绝带 WhereClause 的监控项时回退为不带滤镜并在客户端兜底过滤）。
pub fn event_filter_with_min_severity(min_severity: u16) -> EventFilter {
    event_filter_with_fields(min_severity, &[])
}

fn localized_text(value: &Variant) -> Option<String> {
    match value {
        Variant::LocalizedText(text) => Some(text.text.to_string()),
        _ => None,
    }
}

#[cfg(test)]
pub(crate) fn parse_event(fields: &[Variant]) -> EventNotification {
    parse_event_with_fields(fields, &[])
}

pub(crate) fn parse_event_with_fields(
    fields: &[Variant],
    extra_names: &[String],
) -> EventNotification {
    let field = |index: usize| fields.get(index);
    let event_id = field(0).map(variant_to_string).unwrap_or_default();
    let event_id_bytes = match field(0) {
        Some(Variant::ByteString(bytes)) => bytes.as_ref().to_vec(),
        _ => Vec::new(),
    };
    let event_type = field(1).map(variant_to_string).unwrap_or_default();
    let source_name = field(2)
        .and_then(localized_text)
        .or_else(|| field(2).map(variant_to_string))
        .unwrap_or_default();
    let severity = match field(3) {
        Some(Variant::UInt16(value)) => *value,
        _ => 0,
    };
    let time = match field(4) {
        Some(Variant::DateTime(value)) => datetime_to_system_time(value),
        _ => None,
    };
    let message = field(5)
        .and_then(localized_text)
        .or_else(|| field(5).map(variant_to_string))
        .unwrap_or_default();
    let receive_time = match field(6) {
        Some(Variant::DateTime(value)) => datetime_to_system_time(value),
        _ => None,
    };

    let extra_fields = extra_names
        .iter()
        .enumerate()
        .map(|(index, name)| {
            let value = field(EVENT_FIELDS.len() + index)
                .filter(|value| !matches!(value, Variant::Empty))
                .map(variant_to_string)
                .unwrap_or_default();
            (name.clone(), value)
        })
        .collect();

    EventNotification {
        event_id,
        event_id_bytes,
        event_type,
        source_name,
        severity,
        time,
        receive_time,
        message,
        extra_fields,
        raw_fields: fields.iter().map(variant_to_string).collect(),
    }
}

/// 读取单个节点的 `EventNotifier` 属性；节点不支持该属性时返回错误。
async fn read_event_notifier(client: &ClientHandle, node_id: &NodeId) -> Result<EventNotifierType> {
    let value = read_attribute(client, node_id, AttributeId::EventNotifier).await?;
    match value.value {
        Some(Variant::Byte(bits)) => Ok(EventNotifierType::from_bits_truncate(bits)),
        Some(_) => anyhow::bail!("EventNotifier 属性不是 Byte"),
        None => anyhow::bail!("EventNotifier 属性没有返回值"),
    }
}

/// 从候选对象中筛出可订阅事件的事件源。
///
/// 只读取候选节点的 `EventNotifier`，不依赖节点名或服务端私有约定；外部 Server
/// 未暴露该属性或读取失败时跳过，不让单个坏节点中断整次发现。
pub async fn discover_event_sources<N>(client: &ClientHandle, candidates: &[N]) -> Vec<NodeRef>
where
    N: Into<NodeRef> + Clone,
{
    let checks = candidates.iter().map(|candidate| {
        let node_ref = candidate.clone().into();
        let node_id = node_ref.as_ua_node_id().clone();
        async move {
            match read_event_notifier(client, &node_id).await {
                Ok(notifier) if notifier.contains(EventNotifierType::SubscribeToEvents) => {
                    Some(node_ref)
                }
                _ => None,
            }
        }
    });
    join_all(checks).await.into_iter().flatten().collect()
}

/// 一次连接会话内的事件订阅。调用方应显式调用 [`EventSession::shutdown`] 删除订阅。
pub struct EventSession {
    session: Arc<opcua::client::Session>,
    subscription_id: u32,
}

impl EventSession {
    /// 在事件源对象上订阅标准 BaseEventType 字段，返回会话与事件接收端。
    ///
    /// 调用方负责把源对象配置为 `EventNotifier = SubscribeToEvents`；服务端未打开时
    /// 这里会直接返回错误，不静默降级成“永远收不到事件”。
    ///
    /// `options.min_severity > 0` 时把 `Severity >= min_severity` 放进监控项 WhereClause，
    /// 由服务端过滤；服务端拒绝带 WhereClause 的监控项（第三方服务端不支持事件滤镜）时，
    /// 自动退回不带滤镜的订阅，改由客户端回调后置过滤兜底。
    pub async fn start(
        client: &ClientHandle,
        source: &NodeRef,
        tx: mpsc::UnboundedSender<EventNotification>,
        options: EventOptions,
    ) -> Result<Self> {
        ensure!(options.queue_size > 0, "事件队列长度必须大于 0");
        let session = Arc::clone(client.session());
        let event_options = options.clone();
        let callback =
            EventCallback::new(move |fields: Option<Vec<Variant>>, _item: &MonitoredItem| {
                let Some(fields) = fields else {
                    return;
                };
                let event = parse_event_with_fields(&fields, &event_options.extra_fields);
                // 客户端兜底：服务端忽略 WhereClause 或走了无滤镜回退时仍能按配置过滤。
                if event_options.allows(event.severity) {
                    let _ = tx.send(event);
                }
            });
        let subscription_id = session
            .create_subscription(
                options.publishing_interval,
                options.lifetime_count,
                options.max_keep_alive_count.get(),
                0,
                0,
                true,
                callback,
            )
            .await
            .context("创建事件订阅失败")?;

        let filtered = event_filter_with_fields(options.min_severity, &options.extra_fields);
        let item_result =
            Self::create_item(&session, subscription_id, source, filtered, &options).await;
        if let Err(error) = item_result {
            if options.min_severity > 0 {
                comm_core::log_err!(
                    "[Event] 带 WhereClause 的事件监控项被拒绝，回退为客户端 severity 过滤: {error:#}"
                );
                let plain = event_filter_with_fields(0, &options.extra_fields);
                match Self::create_item(&session, subscription_id, source, plain, &options).await {
                    Ok(_) => {}
                    Err(retry_error) => {
                        let _ = session.delete_subscription(subscription_id).await;
                        return Err(retry_error).with_context(|| {
                            format!(
                                "带 WhereClause 的事件监控项被拒绝（{error:#}），无滤镜重试也失败"
                            )
                        });
                    }
                }
            } else {
                let _ = session.delete_subscription(subscription_id).await;
                return Err(error);
            }
        }

        Ok(Self {
            session,
            subscription_id,
        })
    }

    /// 在已有订阅上创建事件监控项。
    async fn create_item(
        session: &Arc<opcua::client::Session>,
        subscription_id: u32,
        source: &NodeRef,
        filter: EventFilter,
        options: &EventOptions,
    ) -> Result<u32> {
        let request = MonitoredItemCreateRequest {
            item_to_monitor: ReadValueId {
                node_id: source.as_ua_node_id().clone(),
                attribute_id: AttributeId::EventNotifier as u32,
                ..Default::default()
            },
            monitoring_mode: MonitoringMode::Reporting,
            requested_parameters: MonitoringParameters {
                client_handle: 1,
                sampling_interval: 0.0,
                filter: ExtensionObject::from_message(filter),
                queue_size: options.queue_size,
                discard_oldest: true,
            },
        };
        let created = session
            .create_monitored_items(subscription_id, TimestampsToReturn::Both, vec![request])
            .await
            .context("创建事件监控项失败")?;
        let item = created
            .into_iter()
            .next()
            .context("CreateMonitoredItems 未返回结果")?;
        let status = item.result.status_code;
        if status.is_bad() {
            anyhow::bail!("服务端拒绝事件监控项: {status}");
        }
        Ok(item.result.monitored_item_id)
    }

    /// 删除事件订阅并释放服务端资源。
    pub async fn shutdown(self) -> Result<()> {
        let _ = self.session.delete_subscription(self.subscription_id).await;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use opcua::types::LocalizedText;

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
    fn filter_selection_pushes_severity_threshold_to_server() {
        let plain = event_filter_with_fields(0, &[]);
        assert_eq!(plain.select_clauses.as_ref().map(Vec::len), Some(7));
        assert!(
            plain
                .where_clause
                .elements
                .as_ref()
                .is_none_or(Vec::is_empty),
            "min_severity=0 时不应附带 WhereClause"
        );

        let filtered = event_filter_with_fields(700, &[]);
        assert_eq!(filtered.select_clauses.as_ref().map(Vec::len), Some(7));
        let elements = filtered
            .where_clause
            .elements
            .as_ref()
            .expect("min_severity>0 应带 WhereClause");
        assert_eq!(elements.len(), 1);
        assert_eq!(
            elements[0].filter_operator,
            FilterOperator::GreaterThanOrEqual
        );
        assert_eq!(
            elements[0].filter_operands.as_ref().map(Vec::len),
            Some(2),
            "比较应为 字段 >= 字面量"
        );
    }

    #[test]
    fn filter_selects_standard_fields_in_order() {
        let _filter = event_filter();
        assert_eq!(EVENT_FIELDS[0], "EventId");
        assert_eq!(EVENT_FIELDS[5], "Message");
        assert_eq!(EVENT_FIELDS[6], "ReceiveTime");
        assert_eq!(EVENT_FIELDS.len(), 7);
    }

    #[test]
    fn filter_adds_extra_select_clauses() {
        let filtered =
            event_filter_with_fields(500, &["CurrentValue".to_owned(), "Threshold".to_owned()]);
        assert_eq!(filtered.select_clauses.as_ref().map(Vec::len), Some(9));
    }

    #[test]
    fn parse_event_handles_missing_and_text_fields() {
        let event = parse_event(&[]);
        assert_eq!(event.severity, 0);
        assert_eq!(event.message, "");
        assert!(event.extra_fields.is_empty());
        assert!(event.summary().contains("--:--:--"));
    }

    #[test]
    fn parse_event_reads_standard_and_extra_fields() {
        let event_id = opcua::types::ByteString::from(vec![1u8, 2, 3]);
        let fields = vec![
            Variant::ByteString(event_id),
            Variant::NodeId(Box::new(ObjectTypeId::BaseEventType.into())),
            Variant::LocalizedText(Box::new(LocalizedText::from("Process"))),
            Variant::UInt16(600),
            Variant::DateTime(Box::new(opcua::types::DateTime::now())),
            Variant::LocalizedText(Box::new(LocalizedText::from("High temperature"))),
            Variant::DateTime(Box::new(opcua::types::DateTime::now())),
            Variant::Double(42.5),
            Variant::String("abc".into()),
        ];
        let event =
            parse_event_with_fields(&fields, &["CurrentValue".to_owned(), "Point".to_owned()]);
        assert_eq!(event.event_id_bytes, vec![1, 2, 3]);
        assert_eq!(event.source_name, "Process");
        assert_eq!(event.severity, 600);
        assert_eq!(event.message, "High temperature");
        assert!(event.time.is_some());
        assert!(event.receive_time.is_some());
        assert_eq!(
            event.extra_fields,
            vec![
                ("CurrentValue".to_owned(), "42.5".to_owned()),
                ("Point".to_owned(), "abc".to_owned())
            ]
        );
        let summary = event.summary();
        assert!(
            summary.contains("| CurrentValue=42.5, Point=abc"),
            "{summary}"
        );
    }
}
