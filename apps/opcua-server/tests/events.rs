//! Events 端到端：真实服务端按阈值越限触发 BaseEventType，客户端按标准字段订阅。

mod common;

use anyhow::{Context, Result};
use comm_opcua::{
    client::{
        EventOptions, EventSession, connect_sync, delete_event_history, discover_event_sources,
        event_history_filter, event_history_filter_with_fields, read_event_history,
        read_event_history_with_fields, read_event_history_with_filter,
        read_event_history_with_filter_and_fields, read_server_metrics, resolve_namespace,
        write_typed_value,
    },
    security::SecuritySettings,
};
use common::{NOTIFICATION_TIMEOUT, TestServer, disconnect, free_port, wait_connectable};
use open62541::ua;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::{sync::mpsc, time::timeout};

const NAMESPACE_URI: &str = "urn:dtsp:opcua:lab";

const POINTS: &str = r#"[[objects]]
id = "Process"
browse_name = "Process"
display_name = "DTSP Process"

[[points]]
id = "Temperature"
parent = "Process"
browse_name = "Temperature"
display_name = "Temperature"
data_type = "double"
initial_value = 25.0
access = "read_write"

[[events]]
id = "TemperatureHigh"
display_name = "Temperature High"
source = "Process"
point = "Temperature"
condition = "above"
threshold = 30.0
severity = 600
message = "Temperature over limit"

[[events]]
id = "TemperatureCritical"
display_name = "Temperature Critical"
source = "Process"
point = "Temperature"
condition = "above"
threshold = 50.0
severity = 900
message = "Temperature critical"

[history]
sqlite_path = "history.sqlite3"
"#;

fn source_name_filter(source_name: &str) -> ua::EventFilter {
    use open62541::{DataType, FilterOperand};
    let operand = |name: &str| {
        ua::SimpleAttributeOperand::init()
            .with_type_definition_id(ua::NodeId::ns0(open62541_sys::UA_NS0ID_BASEEVENTTYPE))
            .with_browse_path(&[ua::QualifiedName::new(0, name)])
            .with_attribute_id(&ua::AttributeId::VALUE)
    };
    let select: Vec<_> = [
        "EventId",
        "EventType",
        "SourceName",
        "Severity",
        "Time",
        "Message",
        "ReceiveTime",
    ]
    .iter()
    .map(|name| operand(name))
    .collect();
    let field: Box<dyn FilterOperand> = Box::new(operand("SourceName"));
    let literal: Box<dyn FilterOperand> = Box::new(ua::LiteralOperand::new(ua::Variant::scalar(
        ua::String::new(source_name).unwrap(),
    )));
    let element = ua::ContentFilterElement::init()
        .with_filter_operator(ua::FilterOperator::EQUALS)
        .with_filter_operands(&[field, literal]);
    ua::EventFilter::init()
        .with_select_clauses(&select)
        .with_where_clause(ua::ContentFilter::init().with_elements(&[element]))
}

async fn wait_event(
    rx: &mut mpsc::UnboundedReceiver<comm_opcua::client::EventNotification>,
) -> Result<comm_opcua::client::EventNotification> {
    timeout(NOTIFICATION_TIMEOUT, rx.recv())
        .await
        .context("等待事件超时")?
        .context("事件通道关闭")
}

const CUSTOM_EVENT_POINTS: &str = r#"[[objects]]
id = "Process"
browse_name = "Process"
display_name = "DTSP Process"

[[points]]
id = "Temperature"
parent = "Process"
browse_name = "Temperature"
display_name = "Temperature"
data_type = "double"
initial_value = 25.0
access = "read_write"

[[event_types]]
id = "Process.HighTemperature"
display_name = "High Temperature"
description = "温度越限事件"
fields = [
  { name = "CurrentValue", data_type = "double", description = "当前值" },
  { name = "Threshold", data_type = "double" },
  { name = "Point", data_type = "string" },
  { name = "Active", data_type = "boolean" },
]

[[events]]
id = "CustomTemperatureHigh"
display_name = "Custom Temperature High"
source = "Process"
point = "Temperature"
condition = "above"
threshold = 30.0
severity = 700
message = "Custom temperature alarm"
event_type = "Process.HighTemperature"
fields = { CurrentValue = "{value}", Threshold = 30.0, Point = "{point}", Active = true }
"#;

const INHERITED_EVENT_POINTS: &str = r#"[[objects]]
id = "Process"
browse_name = "Process"
display_name = "DTSP Process"

[[points]]
id = "Temperature"
parent = "Process"
browse_name = "Temperature"
display_name = "Temperature"
data_type = "double"
initial_value = 25.0
access = "read_write"

[[event_types]]
id = "Process.HighTemperatureDerived"
super_type = "Process.BaseAlarm"
display_name = "Derived High Temperature"
description = "继承 BaseAlarm 字段"
fields = []

[[event_types]]
id = "Process.BaseAlarm"
display_name = "Base Alarm"
description = "基础报警字段"
fields = [
  { name = "CurrentValue", data_type = "double", description = "当前值" },
  { name = "Point", data_type = "string" },
  { name = "LimitLabel", data_type = "string" },
  { name = "Samples", data_type = "double_array" },
  { name = "Active", data_type = "boolean" },
]

[[events]]
id = "DerivedTemperatureHigh"
display_name = "Derived Temperature High"
source = "Process"
point = "Temperature"
condition = "above"
threshold = 30.0
severity = 700
message = "Derived temperature alarm"
event_type = "Process.HighTemperatureDerived"
fields = { CurrentValue = "{value}", Point = "{point}", LimitLabel = "inherited-parent", Samples = "[{value}, 2.5]", Active = true }
"#;

const INT64_EVENT_POINTS: &str = r#"[[objects]]
id = "Process"
browse_name = "Process"
display_name = "DTSP Process"

[[points]]
id = "Temperature"
parent = "Process"
browse_name = "Temperature"
display_name = "Temperature"
data_type = "double"
initial_value = 25.0
access = "read_write"

[[event_types]]
id = "Process.BigCounter"
display_name = "Big Counter"
fields = [
  { name = "Counter", data_type = "int64", description = "精确计数值" },
]

[[events]]
id = "CounterEven"
display_name = "Counter Even"
source = "Process"
point = "Temperature"
condition = "above"
threshold = 30.0
severity = 700
message = "Counter even alarm"
event_type = "Process.BigCounter"
fields = { Counter = 9007199254740992 }

[[events]]
id = "CounterOdd"
display_name = "Counter Odd"
source = "Process"
point = "Temperature"
condition = "above"
threshold = 50.0
severity = 700
message = "Counter odd alarm"
event_type = "Process.BigCounter"
fields = { Counter = 9007199254740993 }

[history]
sqlite_path = "history-int64.sqlite3"
"#;

#[tokio::test]
async fn custom_event_type_inherits_configured_parent_fields() -> Result<()> {
    let port = free_port()?;
    let (endpoint, _server) = TestServer::start(port, INHERITED_EVENT_POINTS)?;
    let client = wait_connectable(&endpoint).await?;
    let ns = resolve_namespace(&client, NAMESPACE_URI).await?;
    let process = ua::NodeId::string(ns, "Process");
    let temperature = ua::NodeId::string(ns, "Temperature");
    let child_node = ua::NodeId::string(ns, "Process.HighTemperatureDerived");
    let parent_node = ua::NodeId::string(ns, "Process.BaseAlarm");

    let (parents, _) = client
        .browse(
            &ua::BrowseDescription::default()
                .with_node_id(&child_node)
                .with_reference_type_id(&ua::NodeId::ns0(open62541_sys::UA_NS0ID_HASSUBTYPE))
                .with_browse_direction(&ua::BrowseDirection::INVERSE)
                .with_include_subtypes(true),
        )
        .await?;
    let parent_ids = parents
        .iter()
        .map(|reference| reference.node_id().node_id().clone())
        .collect::<Vec<_>>();
    assert_eq!(
        parent_ids,
        vec![parent_node],
        "子 EventType 的 HasSubtype 父引用应指向配置内父类型"
    );

    let (tx, mut rx) = mpsc::unbounded_channel();
    let options = EventOptions {
        extra_fields: vec!["CurrentValue".into(), "Point".into(), "LimitLabel".into()],
        ..EventOptions::default()
    };
    let _events = EventSession::start(&client, &process, tx, options).await?;

    write_typed_value(&client, &temperature, "41").await?;
    let event = wait_event(&mut rx).await?;
    assert_eq!(event.severity, 700);
    assert!(
        event.event_type.contains("Process.HighTemperatureDerived"),
        "事件类型应为子类型: {:?}",
        event.event_type
    );
    let extras = event
        .extra_fields
        .iter()
        .cloned()
        .collect::<std::collections::HashMap<_, _>>();
    assert_eq!(extras.get("Point").map(String::as_str), Some("Temperature"));
    assert_eq!(
        extras.get("LimitLabel").map(String::as_str),
        Some("inherited-parent")
    );
    let current = extras.get("CurrentValue").map(String::as_str).unwrap_or("");
    assert!(
        current.starts_with("41"),
        "继承字段 CurrentValue 应由模板生成: {current:?}"
    );

    disconnect(client).await;
    Ok(())
}

#[tokio::test]
async fn event_history_persists_custom_event_fields_and_filters() -> Result<()> {
    let port = free_port()?;
    let config =
        format!("{INHERITED_EVENT_POINTS}\n[history]\nsqlite_path = \"history-custom.sqlite3\"\n");
    let (endpoint, mut server) = TestServer::start(port, &config)?;
    let client = wait_connectable(&endpoint).await?;
    let ns = resolve_namespace(&client, NAMESPACE_URI).await?;
    let process = ua::NodeId::string(ns, "Process");
    let temperature = ua::NodeId::string(ns, "Temperature");

    let (tx, mut rx) = mpsc::unbounded_channel();
    let options = EventOptions {
        extra_fields: vec!["CurrentValue".into(), "Point".into(), "LimitLabel".into()],
        ..EventOptions::default()
    };
    let _events = EventSession::start(&client, &process, tx, options).await?;
    write_typed_value(&client, &temperature, "41").await?;
    let pushed = wait_event(&mut rx).await?;
    disconnect(client).await;

    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .context("系统时间早于 Unix epoch")?
        .as_nanos();
    let start = ua::DateTime::try_from_unix_timestamp_nanos(i128::try_from(now)? - 60_000_000_000)?;
    let end = ua::DateTime::try_from_unix_timestamp_nanos(i128::try_from(now)? + 60_000_000_000)?;
    let extra_names: Vec<String> = [
        "CurrentValue",
        "Point",
        "LimitLabel",
        "Samples",
        "Active",
        "Missing",
    ]
    .iter()
    .map(|name| (*name).to_owned())
    .collect();

    let mut history = connect_sync(&endpoint, &SecuritySettings::default())?;
    let events =
        read_event_history_with_fields(&mut history, &process, &start, &end, 0, &extra_names)?;
    let recorded = events
        .iter()
        .find(|event| event.message.contains("Derived temperature alarm"))
        .context("事件历史应包含自定义事件")?;
    assert!(
        recorded
            .event_type
            .contains("Process.HighTemperatureDerived"),
        "历史事件 EventType 应保留自定义事件类型: {}",
        recorded.event_type
    );
    assert_eq!(
        recorded.event_type, pushed.event_type,
        "历史事件 EventType 应与实时事件一致"
    );
    let extras: std::collections::HashMap<_, _> = recorded.extra_fields.iter().cloned().collect();
    assert_eq!(extras.get("Point").map(String::as_str), Some("Temperature"));
    assert_eq!(
        extras.get("LimitLabel").map(String::as_str),
        Some("inherited-parent")
    );
    assert!(
        extras
            .get("CurrentValue")
            .is_some_and(|value| value.starts_with("41")),
        "历史自定义 Double 字段应保留原值: {extras:?}"
    );
    assert_eq!(
        extras.get("Samples").map(String::as_str),
        Some("[41.000, 2.500]"),
        "历史自定义数组字段应保留数组值"
    );
    assert_eq!(
        extras.get("Active").map(String::as_str),
        Some("true"),
        "历史自定义布尔字段应保留原值"
    );
    assert_eq!(
        extras.get("Missing").map(String::as_str),
        Some(""),
        "未记录的自定义字段应解析为空串"
    );

    // whereClause 可直接过滤自定义字段（文本 Equal）。
    {
        use open62541::{DataType, FilterOperand};
        let operand = |name: &str| {
            ua::SimpleAttributeOperand::init()
                .with_type_definition_id(ua::NodeId::ns0(open62541_sys::UA_NS0ID_BASEEVENTTYPE))
                .with_browse_path(&[ua::QualifiedName::new(0, name)])
                .with_attribute_id(&ua::AttributeId::VALUE)
        };
        let field: Box<dyn FilterOperand> = Box::new(operand("LimitLabel"));
        let literal: Box<dyn FilterOperand> = Box::new(ua::LiteralOperand::new(
            ua::Variant::scalar(ua::String::new("inherited-parent")?),
        ));
        let element = ua::ContentFilterElement::init()
            .with_filter_operator(ua::FilterOperator::EQUALS)
            .with_filter_operands(&[field, literal]);
        let filter = event_history_filter_with_fields(0, &extra_names)
            .with_where_clause(ua::ContentFilter::init().with_elements(&[element]));
        let filtered = read_event_history_with_filter_and_fields(
            &mut history,
            &process,
            &start,
            &end,
            0,
            &filter,
            &extra_names,
        )?;
        assert!(
            filtered
                .iter()
                .any(|event| event.message.contains("Derived temperature alarm")),
            "按自定义字段过滤应命中事件: {filtered:?}"
        );

        let numeric_field: Box<dyn FilterOperand> = Box::new(operand("CurrentValue"));
        let numeric_literal: Box<dyn FilterOperand> = Box::new(ua::LiteralOperand::new(
            ua::Variant::scalar(ua::Double::new(40.0)),
        ));
        let numeric_element = ua::ContentFilterElement::init()
            .with_filter_operator(ua::FilterOperator::GREATERTHANOREQUAL)
            .with_filter_operands(&[numeric_field, numeric_literal]);
        let numeric_filter = event_history_filter_with_fields(0, &extra_names)
            .with_where_clause(ua::ContentFilter::init().with_elements(&[numeric_element]));
        let numeric_hits = read_event_history_with_filter_and_fields(
            &mut history,
            &process,
            &start,
            &end,
            0,
            &numeric_filter,
            &extra_names,
        )?;
        assert!(
            numeric_hits
                .iter()
                .any(|event| event.message.contains("Derived temperature alarm")),
            "按数值自定义字段过滤应命中事件: {numeric_hits:?}"
        );

        // 布尔字段 Equal。
        let bool_field: Box<dyn FilterOperand> = Box::new(operand("Active"));
        let true_literal: Box<dyn FilterOperand> = Box::new(ua::LiteralOperand::new(
            ua::Variant::scalar(ua::Boolean::new(true)),
        ));
        let active_true = ua::ContentFilterElement::init()
            .with_filter_operator(ua::FilterOperator::EQUALS)
            .with_filter_operands(&[bool_field, true_literal]);
        let active_true_filter = event_history_filter_with_fields(0, &extra_names)
            .with_where_clause(ua::ContentFilter::init().with_elements(&[active_true]));
        let active_true_hits = read_event_history_with_filter_and_fields(
            &mut history,
            &process,
            &start,
            &end,
            0,
            &active_true_filter,
            &extra_names,
        )?;
        assert!(
            active_true_hits
                .iter()
                .any(|event| event.message.contains("Derived temperature alarm")),
            "布尔字段 Active=true 应命中事件: {active_true_hits:?}"
        );

        let false_literal: Box<dyn FilterOperand> = Box::new(ua::LiteralOperand::new(
            ua::Variant::scalar(ua::Boolean::new(false)),
        ));
        let active_false = ua::ContentFilterElement::init()
            .with_filter_operator(ua::FilterOperator::EQUALS)
            .with_filter_operands(&[Box::new(operand("Active")), false_literal]);
        let active_false_filter = event_history_filter_with_fields(0, &extra_names)
            .with_where_clause(ua::ContentFilter::init().with_elements(&[active_false]));
        let active_false_hits = read_event_history_with_filter_and_fields(
            &mut history,
            &process,
            &start,
            &end,
            0,
            &active_false_filter,
            &extra_names,
        )?;
        assert!(
            active_false_hits.is_empty(),
            "布尔字段 Active=false 不应命中 Active=true 的事件: {active_false_hits:?}"
        );

        // 数组字段 Equal（精确匹配元素与长度）。
        let array_field: Box<dyn FilterOperand> = Box::new(operand("Samples"));
        let array_literal: Box<dyn FilterOperand> =
            Box::new(ua::LiteralOperand::new(ua::Variant::array(
                ua::Array::from_slice(&[ua::Double::new(41.0), ua::Double::new(2.5)]),
            )));
        let samples_equal = ua::ContentFilterElement::init()
            .with_filter_operator(ua::FilterOperator::EQUALS)
            .with_filter_operands(&[array_field, array_literal]);
        let samples_filter = event_history_filter_with_fields(0, &extra_names)
            .with_where_clause(ua::ContentFilter::init().with_elements(&[samples_equal]));
        let samples_hits = read_event_history_with_filter_and_fields(
            &mut history,
            &process,
            &start,
            &end,
            0,
            &samples_filter,
            &extra_names,
        )?;
        assert!(
            samples_hits
                .iter()
                .any(|event| event.message.contains("Derived temperature alarm")),
            "数组字段 Samples 精确匹配应命中事件: {samples_hits:?}"
        );

        let wrong_array_literal: Box<dyn FilterOperand> =
            Box::new(ua::LiteralOperand::new(ua::Variant::array(
                ua::Array::from_slice(&[ua::Double::new(41.0), ua::Double::new(2.0)]),
            )));
        let samples_wrong = ua::ContentFilterElement::init()
            .with_filter_operator(ua::FilterOperator::EQUALS)
            .with_filter_operands(&[Box::new(operand("Samples")), wrong_array_literal]);
        let samples_wrong_filter = event_history_filter_with_fields(0, &extra_names)
            .with_where_clause(ua::ContentFilter::init().with_elements(&[samples_wrong]));
        let samples_wrong_hits = read_event_history_with_filter_and_fields(
            &mut history,
            &process,
            &start,
            &end,
            0,
            &samples_wrong_filter,
            &extra_names,
        )?;
        assert!(
            samples_wrong_hits.is_empty(),
            "数组字段不等值不应命中事件: {samples_wrong_hits:?}"
        );

        // 字符串 Like：% 任意长度、_ 单字符，大小写敏感。
        let label_like = ua::ContentFilterElement::init()
            .with_filter_operator(ua::FilterOperator::LIKE)
            .with_filter_operands(&[
                Box::new(operand("LimitLabel")) as Box<dyn FilterOperand>,
                Box::new(ua::LiteralOperand::new(ua::Variant::scalar(
                    ua::String::new("inherited-%")?,
                ))),
            ]);
        let label_like_filter = event_history_filter_with_fields(0, &extra_names)
            .with_where_clause(ua::ContentFilter::init().with_elements(&[label_like]));
        let label_like_hits = read_event_history_with_filter_and_fields(
            &mut history,
            &process,
            &start,
            &end,
            0,
            &label_like_filter,
            &extra_names,
        )?;
        assert!(
            label_like_hits
                .iter()
                .any(|event| event.message.contains("Derived temperature alarm")),
            "Like 模式应命中自定义字符串字段: {label_like_hits:?}"
        );

        let label_like_miss = ua::ContentFilterElement::init()
            .with_filter_operator(ua::FilterOperator::LIKE)
            .with_filter_operands(&[
                Box::new(operand("LimitLabel")) as Box<dyn FilterOperand>,
                Box::new(ua::LiteralOperand::new(ua::Variant::scalar(
                    ua::String::new("Inherited-%")?,
                ))),
            ]);
        let label_like_miss_filter = event_history_filter_with_fields(0, &extra_names)
            .with_where_clause(ua::ContentFilter::init().with_elements(&[label_like_miss]));
        let label_like_miss_hits = read_event_history_with_filter_and_fields(
            &mut history,
            &process,
            &start,
            &end,
            0,
            &label_like_miss_filter,
            &extra_names,
        )?;
        assert!(
            label_like_miss_hits.is_empty(),
            "Like 应大小写敏感: {label_like_miss_hits:?}"
        );

        // 逻辑组合：(Point=Other OR LimitLabel Like inherited-%) AND NOT(Active=false)。
        // 元素 0 为根，ElementOperand 引用后续元素（open62541 规则）。
        let reference = |index: u32| -> Box<dyn FilterOperand> {
            Box::new(ua::ElementOperand::init().with_index(index))
        };
        let root_and = ua::ContentFilterElement::init()
            .with_filter_operator(ua::FilterOperator::AND)
            .with_filter_operands(&[reference(1), reference(2)]);
        let or_element = ua::ContentFilterElement::init()
            .with_filter_operator(ua::FilterOperator::OR)
            .with_filter_operands(&[reference(3), reference(4)]);
        let not_element = ua::ContentFilterElement::init()
            .with_filter_operator(ua::FilterOperator::NOT)
            .with_filter_operands(&[reference(5)]);
        let point_other = ua::ContentFilterElement::init()
            .with_filter_operator(ua::FilterOperator::EQUALS)
            .with_filter_operands(&[
                Box::new(operand("Point")) as Box<dyn FilterOperand>,
                Box::new(ua::LiteralOperand::new(ua::Variant::scalar(
                    ua::String::new("Other")?,
                ))),
            ]);
        let label_like_for_logic = ua::ContentFilterElement::init()
            .with_filter_operator(ua::FilterOperator::LIKE)
            .with_filter_operands(&[
                Box::new(operand("LimitLabel")) as Box<dyn FilterOperand>,
                Box::new(ua::LiteralOperand::new(ua::Variant::scalar(
                    ua::String::new("inherited-%")?,
                ))),
            ]);
        let active_false_for_logic = ua::ContentFilterElement::init()
            .with_filter_operator(ua::FilterOperator::EQUALS)
            .with_filter_operands(&[
                Box::new(operand("Active")) as Box<dyn FilterOperand>,
                Box::new(ua::LiteralOperand::new(ua::Variant::scalar(
                    ua::Boolean::new(false),
                ))),
            ]);
        let logic_filter = event_history_filter_with_fields(0, &extra_names).with_where_clause(
            ua::ContentFilter::init().with_elements(&[
                root_and,
                or_element,
                not_element,
                point_other,
                label_like_for_logic,
                active_false_for_logic,
            ]),
        );
        let logic_hits = read_event_history_with_filter_and_fields(
            &mut history,
            &process,
            &start,
            &end,
            0,
            &logic_filter,
            &extra_names,
        )?;
        assert!(
            logic_hits
                .iter()
                .any(|event| event.message.contains("Derived temperature alarm")),
            "AND/OR/NOT + ElementOperand 组合应命中事件: {logic_hits:?}"
        );
    }

    // Between / InList，以及通过 NOT(Equals) 表达布尔与数组的非等值比较。
    {
        use open62541::{DataType, FilterOperand};
        let operand = |name: &str| {
            ua::SimpleAttributeOperand::init()
                .with_type_definition_id(ua::NodeId::ns0(open62541_sys::UA_NS0ID_BASEEVENTTYPE))
                .with_browse_path(&[ua::QualifiedName::new(0, name)])
                .with_attribute_id(&ua::AttributeId::VALUE)
        };
        let num_literal = |value: f64| -> Box<dyn FilterOperand> {
            Box::new(ua::LiteralOperand::new(ua::Variant::scalar(
                ua::Double::new(value),
            )))
        };
        let mut query = |filter: ua::EventFilter| {
            read_event_history_with_filter_and_fields(
                &mut history,
                &process,
                &start,
                &end,
                0,
                &filter,
                &extra_names,
            )
        };
        let hit = |events: &[comm_opcua::client::EventNotification]| {
            events
                .iter()
                .any(|event| event.message.contains("Derived temperature alarm"))
        };

        // Between 闭区间（3 个操作数：字段、下界、上界）。
        let between_hit = ua::ContentFilterElement::init()
            .with_filter_operator(ua::FilterOperator::BETWEEN)
            .with_filter_operands(&[
                Box::new(operand("CurrentValue")) as Box<dyn FilterOperand>,
                num_literal(41.0),
                num_literal(41.0),
            ]);
        let hits = query(
            event_history_filter_with_fields(0, &extra_names)
                .with_where_clause(ua::ContentFilter::init().with_elements(&[between_hit])),
        )?;
        assert!(
            hit(&hits),
            "Between 闭区间 41..41 应命中 CurrentValue=41: {hits:?}"
        );

        let between_miss = ua::ContentFilterElement::init()
            .with_filter_operator(ua::FilterOperator::BETWEEN)
            .with_filter_operands(&[
                Box::new(operand("CurrentValue")) as Box<dyn FilterOperand>,
                num_literal(42.0),
                num_literal(50.0),
            ]);
        let hits = query(
            event_history_filter_with_fields(0, &extra_names)
                .with_where_clause(ua::ContentFilter::init().with_elements(&[between_miss])),
        )?;
        assert!(
            hits.is_empty(),
            "Between 42..50 不应命中 CurrentValue=41: {hits:?}"
        );

        // InList：数值候选与字符串候选。
        let inlist_num_hit = ua::ContentFilterElement::init()
            .with_filter_operator(ua::FilterOperator::INLIST)
            .with_filter_operands(&[
                Box::new(operand("CurrentValue")) as Box<dyn FilterOperand>,
                num_literal(39.0),
                num_literal(41.0),
            ]);
        let hits = query(
            event_history_filter_with_fields(0, &extra_names)
                .with_where_clause(ua::ContentFilter::init().with_elements(&[inlist_num_hit])),
        )?;
        assert!(
            hit(&hits),
            "InList 数值候选应命中 CurrentValue=41: {hits:?}"
        );

        let inlist_num_miss = ua::ContentFilterElement::init()
            .with_filter_operator(ua::FilterOperator::INLIST)
            .with_filter_operands(&[
                Box::new(operand("CurrentValue")) as Box<dyn FilterOperand>,
                num_literal(39.0),
                num_literal(42.0),
            ]);
        let hits = query(
            event_history_filter_with_fields(0, &extra_names)
                .with_where_clause(ua::ContentFilter::init().with_elements(&[inlist_num_miss])),
        )?;
        assert!(
            hits.is_empty(),
            "InList 数值候选不应命中 CurrentValue=41: {hits:?}"
        );

        let inlist_text_hit = ua::ContentFilterElement::init()
            .with_filter_operator(ua::FilterOperator::INLIST)
            .with_filter_operands(&[
                Box::new(operand("Point")) as Box<dyn FilterOperand>,
                Box::new(ua::LiteralOperand::new(ua::Variant::scalar(
                    ua::String::new("Other")?,
                ))),
                Box::new(ua::LiteralOperand::new(ua::Variant::scalar(
                    ua::String::new("Temperature")?,
                ))),
            ]);
        let hits = query(
            event_history_filter_with_fields(0, &extra_names)
                .with_where_clause(ua::ContentFilter::init().with_elements(&[inlist_text_hit])),
        )?;
        assert!(
            hit(&hits),
            "InList 字符串候选应命中 Point=Temperature: {hits:?}"
        );

        let inlist_text_miss = ua::ContentFilterElement::init()
            .with_filter_operator(ua::FilterOperator::INLIST)
            .with_filter_operands(&[
                Box::new(operand("Point")) as Box<dyn FilterOperand>,
                Box::new(ua::LiteralOperand::new(ua::Variant::scalar(
                    ua::String::new("Other")?,
                ))),
                Box::new(ua::LiteralOperand::new(ua::Variant::scalar(
                    ua::String::new("Missing")?,
                ))),
            ]);
        let hits = query(
            event_history_filter_with_fields(0, &extra_names)
                .with_where_clause(ua::ContentFilter::init().with_elements(&[inlist_text_miss])),
        )?;
        assert!(
            hits.is_empty(),
            "InList 字符串候选不应命中 Point=Temperature: {hits:?}"
        );

        // NOT(Equals) 表达布尔/数组非等值。
        let reference = |index: u32| -> Box<dyn FilterOperand> {
            Box::new(ua::ElementOperand::init().with_index(index))
        };
        let not_root = ua::ContentFilterElement::init()
            .with_filter_operator(ua::FilterOperator::NOT)
            .with_filter_operands(&[reference(1)]);
        let active_true = ua::ContentFilterElement::init()
            .with_filter_operator(ua::FilterOperator::EQUALS)
            .with_filter_operands(&[
                Box::new(operand("Active")) as Box<dyn FilterOperand>,
                Box::new(ua::LiteralOperand::new(ua::Variant::scalar(
                    ua::Boolean::new(true),
                ))),
            ]);
        let hits = query(
            event_history_filter_with_fields(0, &extra_names).with_where_clause(
                ua::ContentFilter::init().with_elements(&[not_root, active_true]),
            ),
        )?;
        assert!(
            hits.is_empty(),
            "NOT(Active=true) 不应命中 Active=true 的事件: {hits:?}"
        );

        let not_root = ua::ContentFilterElement::init()
            .with_filter_operator(ua::FilterOperator::NOT)
            .with_filter_operands(&[reference(1)]);
        let samples_wrong = ua::ContentFilterElement::init()
            .with_filter_operator(ua::FilterOperator::EQUALS)
            .with_filter_operands(&[
                Box::new(operand("Samples")) as Box<dyn FilterOperand>,
                Box::new(ua::LiteralOperand::new(ua::Variant::array(
                    ua::Array::from_slice(&[ua::Double::new(41.0), ua::Double::new(2.0)]),
                ))),
            ]);
        let hits = query(
            event_history_filter_with_fields(0, &extra_names).with_where_clause(
                ua::ContentFilter::init().with_elements(&[not_root, samples_wrong]),
            ),
        )?;
        assert!(
            hit(&hits),
            "NOT(Samples=[41.0,2.0]) 应命中 Samples=[41.0,2.5] 的事件: {hits:?}"
        );
    }
    history.disconnect();

    // 重启后从 SQLite 读回的事件仍保留自定义字段。
    server.stop_gracefully()?;
    server.restart()?;
    let probe = wait_connectable(&endpoint).await?;
    disconnect(probe).await;
    let mut history = connect_sync(&endpoint, &SecuritySettings::default())?;
    let persisted =
        read_event_history_with_fields(&mut history, &process, &start, &end, 0, &extra_names)?;
    history.disconnect();
    let persisted_event = persisted
        .iter()
        .find(|event| event.message.contains("Derived temperature alarm"))
        .context("重启后事件历史应恢复")?;
    let persisted_extras: std::collections::HashMap<_, _> =
        persisted_event.extra_fields.iter().cloned().collect();
    assert_eq!(
        persisted_extras.get("LimitLabel").map(String::as_str),
        Some("inherited-parent")
    );
    assert!(
        persisted_extras
            .get("CurrentValue")
            .is_some_and(|value| value.starts_with("41")),
        "重启后自定义字段值应保持: {persisted_extras:?}"
    );
    Ok(())
}

#[tokio::test]
async fn event_history_int64_filter_keeps_precision() -> Result<()> {
    const LOWER: i64 = 9_007_199_254_740_992;
    const HIGHER: i64 = 9_007_199_254_740_993;

    let port = free_port()?;
    let (endpoint, _server) = TestServer::start(port, INT64_EVENT_POINTS)?;
    let client = wait_connectable(&endpoint).await?;
    let ns = resolve_namespace(&client, NAMESPACE_URI).await?;
    let process = ua::NodeId::string(ns, "Process");
    let temperature = ua::NodeId::string(ns, "Temperature");

    let (tx, mut rx) = mpsc::unbounded_channel();
    let options = EventOptions {
        extra_fields: vec!["Counter".into()],
        ..EventOptions::default()
    };
    let _events = EventSession::start(&client, &process, tx, options).await?;
    write_typed_value(&client, &temperature, "35").await?;
    let first = wait_event(&mut rx).await?;
    assert_eq!(first.message, "Counter even alarm");
    write_typed_value(&client, &temperature, "55").await?;
    let second = wait_event(&mut rx).await?;
    assert_eq!(second.message, "Counter odd alarm");
    disconnect(client).await;

    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .context("系统时间早于 Unix epoch")?
        .as_nanos();
    let start = ua::DateTime::try_from_unix_timestamp_nanos(i128::try_from(now)? - 60_000_000_000)?;
    let end = ua::DateTime::try_from_unix_timestamp_nanos(i128::try_from(now)? + 60_000_000_000)?;
    let extra_names = vec!["Counter".to_owned()];
    let mut history = connect_sync(&endpoint, &SecuritySettings::default())?;

    use open62541::{DataType as _, FilterOperand};
    let operand = |name: &str| {
        ua::SimpleAttributeOperand::init()
            .with_type_definition_id(ua::NodeId::ns0(open62541_sys::UA_NS0ID_BASEEVENTTYPE))
            .with_browse_path(&[ua::QualifiedName::new(0, name)])
            .with_attribute_id(&ua::AttributeId::VALUE)
    };
    let int_literal = |value: i64| -> Box<dyn FilterOperand> {
        Box::new(ua::LiteralOperand::new(ua::Variant::scalar(
            ua::Int64::new(value),
        )))
    };
    let messages = |events: Vec<comm_opcua::client::EventNotification>| {
        events
            .into_iter()
            .map(|event| event.message)
            .collect::<Vec<_>>()
    };
    let mut query = |filter: ua::EventFilter| {
        read_event_history_with_filter_and_fields(
            &mut history,
            &process,
            &start,
            &end,
            0,
            &filter,
            &extra_names,
        )
    };

    let equal_high = ua::ContentFilterElement::init()
        .with_filter_operator(ua::FilterOperator::EQUALS)
        .with_filter_operands(&[
            Box::new(operand("Counter")) as Box<dyn FilterOperand>,
            int_literal(HIGHER),
        ]);
    let hits = query(
        event_history_filter_with_fields(0, &extra_names)
            .with_where_clause(ua::ContentFilter::init().with_elements(&[equal_high])),
    )?;
    assert_eq!(
        messages(hits),
        vec!["Counter odd alarm".to_owned()],
        "Equal 9007199254740993 只应命中 HIGHER 事件"
    );

    let less_equal_low = ua::ContentFilterElement::init()
        .with_filter_operator(ua::FilterOperator::LESSTHANOREQUAL)
        .with_filter_operands(&[
            Box::new(operand("Counter")) as Box<dyn FilterOperand>,
            int_literal(LOWER),
        ]);
    let hits = query(
        event_history_filter_with_fields(0, &extra_names)
            .with_where_clause(ua::ContentFilter::init().with_elements(&[less_equal_low])),
    )?;
    assert_eq!(
        messages(hits),
        vec!["Counter even alarm".to_owned()],
        "LessThanOrEqual 9007199254740992 不应把 HIGHER 舍入后纳入"
    );

    let between_high = ua::ContentFilterElement::init()
        .with_filter_operator(ua::FilterOperator::BETWEEN)
        .with_filter_operands(&[
            Box::new(operand("Counter")) as Box<dyn FilterOperand>,
            int_literal(HIGHER),
            int_literal(HIGHER),
        ]);
    let hits = query(
        event_history_filter_with_fields(0, &extra_names)
            .with_where_clause(ua::ContentFilter::init().with_elements(&[between_high])),
    )?;
    assert_eq!(
        messages(hits),
        vec!["Counter odd alarm".to_owned()],
        "Between [HIGHER, HIGHER] 只应命中 HIGHER 事件"
    );

    let inlist_high = ua::ContentFilterElement::init()
        .with_filter_operator(ua::FilterOperator::INLIST)
        .with_filter_operands(&[
            Box::new(operand("Counter")) as Box<dyn FilterOperand>,
            int_literal(HIGHER),
        ]);
    let hits = query(
        event_history_filter_with_fields(0, &extra_names)
            .with_where_clause(ua::ContentFilter::init().with_elements(&[inlist_high])),
    )?;
    assert_eq!(
        messages(hits),
        vec!["Counter odd alarm".to_owned()],
        "InList [HIGHER] 只应命中 HIGHER 事件"
    );

    let inlist_low = ua::ContentFilterElement::init()
        .with_filter_operator(ua::FilterOperator::INLIST)
        .with_filter_operands(&[
            Box::new(operand("Counter")) as Box<dyn FilterOperand>,
            int_literal(LOWER),
        ]);
    let hits = query(
        event_history_filter_with_fields(0, &extra_names)
            .with_where_clause(ua::ContentFilter::init().with_elements(&[inlist_low])),
    )?;
    assert_eq!(
        messages(hits),
        vec!["Counter even alarm".to_owned()],
        "InList [LOWER] 只应命中 LOWER 事件"
    );

    drop(query);
    history.disconnect();
    Ok(())
}

#[tokio::test]
async fn event_history_rejects_exponential_where_clause() -> Result<()> {
    let port = free_port()?;
    let (endpoint, _server) = TestServer::start(port, POINTS)?;
    let client = wait_connectable(&endpoint).await?;
    let ns = resolve_namespace(&client, NAMESPACE_URI).await?;
    let process = ua::NodeId::string(ns, "Process");
    disconnect(client).await;

    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .context("系统时间早于 Unix epoch")?
        .as_nanos();
    let start = ua::DateTime::try_from_unix_timestamp_nanos(i128::try_from(now)? - 60_000_000_000)?;
    let end = ua::DateTime::try_from_unix_timestamp_nanos(i128::try_from(now)? + 60_000_000_000)?;
    let mut history = connect_sync(&endpoint, &SecuritySettings::default())?;

    use open62541::{DataType as _, FilterOperand};
    let operand = |name: &str| {
        ua::SimpleAttributeOperand::init()
            .with_type_definition_id(ua::NodeId::ns0(open62541_sys::UA_NS0ID_BASEEVENTTYPE))
            .with_browse_path(&[ua::QualifiedName::new(0, name)])
            .with_attribute_id(&ua::AttributeId::VALUE)
    };
    let reference = |index: u32| -> Box<dyn FilterOperand> {
        Box::new(ua::ElementOperand::init().with_index(index))
    };
    // 29 个 OR(ElementOperand(i+1), ElementOperand(i+1)) + 末尾普通比较。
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
                Box::new(operand("Message")) as Box<dyn FilterOperand>,
                Box::new(ua::LiteralOperand::new(ua::Variant::scalar(
                    ua::String::new("x")?,
                ))),
            ]),
    );
    let filter = event_history_filter_with_fields(0, &[])
        .with_where_clause(ua::ContentFilter::init().with_elements(&elements));
    let started = std::time::Instant::now();
    let error = read_event_history_with_filter(&mut history, &process, &start, &end, 0, &filter)
        .expect_err("超预算 WhereClause 应返回错误状态");
    assert!(
        error.to_string().contains("BadFilterNotAllowed"),
        "应返回 BadFilterNotAllowed: {error:#}"
    );
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "服务端应在有界时间内拒绝超预算过滤器"
    );
    history.disconnect();
    Ok(())
}

#[tokio::test]
async fn custom_event_type_is_created_and_fields_selected() -> Result<()> {
    let port = free_port()?;
    let (endpoint, _server) = TestServer::start(port, CUSTOM_EVENT_POINTS)?;
    let client = wait_connectable(&endpoint).await?;
    let ns = resolve_namespace(&client, NAMESPACE_URI).await?;
    let process = ua::NodeId::string(ns, "Process");
    let temperature = ua::NodeId::string(ns, "Temperature");

    let (tx, mut rx) = mpsc::unbounded_channel();
    let options = EventOptions {
        extra_fields: vec![
            "CurrentValue".into(),
            "Threshold".into(),
            "Point".into(),
            "Active".into(),
        ],
        ..EventOptions::default()
    };
    let _events = EventSession::start(&client, &process, tx, options).await?;

    write_typed_value(&client, &temperature, "40").await?;
    let event = wait_event(&mut rx).await?;
    assert_eq!(event.severity, 700);
    assert_eq!(event.message, "Custom temperature alarm");
    assert!(
        event.event_type.contains("Process.HighTemperature"),
        "事件类型应为自定义类型: {:?}",
        event.event_type
    );
    let extras = event
        .extra_fields
        .iter()
        .cloned()
        .collect::<std::collections::HashMap<_, _>>();
    assert_eq!(extras.get("Point").map(String::as_str), Some("Temperature"));
    assert_eq!(extras.get("Active").map(String::as_str), Some("true"));
    let current = extras.get("CurrentValue").map(String::as_str).unwrap_or("");
    assert!(
        current.starts_with("40"),
        "CurrentValue 应由模板 {{value}} 生成: {current:?}"
    );
    assert!(
        event.summary().contains("Point=Temperature"),
        "{}",
        event.summary()
    );

    tokio::time::sleep(Duration::from_millis(1200)).await;
    let metrics = read_server_metrics(&client, ns, Duration::from_secs(3))
        .await
        .context("读取事件指标失败")?;
    assert!(
        metrics.event_triggers >= 1,
        "自定义事件触发计数应增加: {metrics:?}"
    );

    disconnect(client).await;
    Ok(())
}

#[tokio::test]
async fn threshold_event_is_triggered_once_per_rising_edge() -> Result<()> {
    let port = free_port()?;
    let (endpoint, _server) = TestServer::start(port, POINTS)?;
    let client = wait_connectable(&endpoint).await?;
    let ns = resolve_namespace(&client, NAMESPACE_URI).await?;
    let process = ua::NodeId::string(ns, "Process");
    let temperature = ua::NodeId::string(ns, "Temperature");

    let sources = discover_event_sources(&client, &[process.clone(), temperature.clone()]).await;
    assert_eq!(
        sources,
        vec![process.clone()],
        "只有 Process 打开 EventNotifier"
    );

    let (tx, mut rx) = mpsc::unbounded_channel();
    let _events = EventSession::start(&client, &process, tx, EventOptions::default()).await?;

    // 持续越限只报一次：第一次越限触发，继续写入更高值不重复触发。
    write_typed_value(&client, &temperature, "35").await?;
    let event = wait_event(&mut rx).await?;
    assert_eq!(event.severity, 600);
    assert!(
        event.message.contains("Temperature over limit"),
        "事件消息应来自配置: {event:?}"
    );
    assert!(!event.source_name.is_empty(), "SourceName 应被服务端填充");
    assert!(!event.event_id.is_empty(), "EventId 应被服务端填充");

    write_typed_value(&client, &temperature, "31").await?;
    tokio::time::sleep(Duration::from_millis(900)).await;
    assert!(rx.try_recv().is_err(), "阈值持续越限不应重复触发");

    // 回落后再次越限：重新触发，验证边沿检测。
    write_typed_value(&client, &temperature, "25").await?;
    tokio::time::sleep(Duration::from_millis(600)).await;
    write_typed_value(&client, &temperature, "36").await?;
    let second = wait_event(&mut rx).await?;
    assert_eq!(second.severity, 600);

    disconnect(client).await;
    Ok(())
}

#[tokio::test]
async fn event_history_returns_triggered_base_events() -> Result<()> {
    let port = free_port()?;
    let (endpoint, mut server) = TestServer::start(port, POINTS)?;
    let client = wait_connectable(&endpoint).await?;
    let ns = resolve_namespace(&client, NAMESPACE_URI).await?;
    let process = ua::NodeId::string(ns, "Process");
    let temperature = ua::NodeId::string(ns, "Temperature");

    let (tx, mut rx) = mpsc::unbounded_channel();
    let _events = EventSession::start(&client, &process, tx, EventOptions::default()).await?;
    write_typed_value(&client, &temperature, "35").await?;
    let event = wait_event(&mut rx).await?;
    assert_eq!(event.severity, 600);

    // 回落再越限，产生第二条事件，用 max=1 验证事件历史分页。
    write_typed_value(&client, &temperature, "25").await?;
    tokio::time::sleep(Duration::from_millis(700)).await;
    write_typed_value(&client, &temperature, "36").await?;
    wait_event(&mut rx).await?;
    disconnect(client).await;

    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .context("系统时间早于 Unix epoch")?
        .as_nanos();
    let start = ua::DateTime::try_from_unix_timestamp_nanos(i128::try_from(now)? - 60_000_000_000)?;
    let end = ua::DateTime::try_from_unix_timestamp_nanos(i128::try_from(now)? + 60_000_000_000)?;
    let mut history = connect_sync(&endpoint, &SecuritySettings::default())?;
    let events = read_event_history(&mut history, &process, &start, &end, 1)?;
    history.disconnect();
    assert!(
        events.len() >= 2,
        "应至少返回两条事件，实际 {}",
        events.len()
    );

    // 事件历史随 SQLite 持久化，优雅重启后仍能读回。
    server.stop_gracefully()?;
    server.restart()?;
    let probe = wait_connectable(&endpoint).await?;
    disconnect(probe).await;
    let mut history = connect_sync(&endpoint, &SecuritySettings::default())?;
    let persisted = read_event_history(&mut history, &process, &start, &end, 0)?;
    history.disconnect();
    assert!(
        persisted.len() >= 2,
        "重启后事件应恢复，实际 {} 条",
        persisted.len()
    );

    let recorded = events
        .iter()
        .find(|event| event.message.contains("Temperature over limit"))
        .context("服务端没有记录阈值事件")?;
    assert_eq!(recorded.severity, 600);
    assert_eq!(recorded.source_name, "DTSP Process");
    assert!(!recorded.event_id.is_empty(), "EventId 应被填充");
    assert!(recorded.time.is_some(), "Time 应被填充");
    Ok(())
}

#[tokio::test]
async fn event_history_honors_severity_where_clause() -> Result<()> {
    let port = free_port()?;
    let (endpoint, _server) = TestServer::start(port, POINTS)?;
    let client = wait_connectable(&endpoint).await?;
    let ns = resolve_namespace(&client, NAMESPACE_URI).await?;
    let process = ua::NodeId::string(ns, "Process");
    let temperature = ua::NodeId::string(ns, "Temperature");

    let (tx, mut rx) = mpsc::unbounded_channel();
    let _events = EventSession::start(&client, &process, tx, EventOptions::default()).await?;
    write_typed_value(&client, &temperature, "35").await?;
    assert_eq!(wait_event(&mut rx).await?.severity, 600);
    // 继续升高只越过 900 阈值；600 规则已处于越限状态，不会重复触发。
    write_typed_value(&client, &temperature, "55").await?;
    assert_eq!(wait_event(&mut rx).await?.severity, 900);
    disconnect(client).await;

    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .context("系统时间早于 Unix epoch")?
        .as_nanos();
    let start = ua::DateTime::try_from_unix_timestamp_nanos(i128::try_from(now)? - 60_000_000_000)?;
    let end = ua::DateTime::try_from_unix_timestamp_nanos(i128::try_from(now)? + 60_000_000_000)?;
    let mut history = connect_sync(&endpoint, &SecuritySettings::default())?;

    // max=1 同时验证过滤后的分页：只有 severity >= 800 的事件。
    let high = read_event_history_with_filter(
        &mut history,
        &process,
        &start,
        &end,
        1,
        &event_history_filter(800),
    )?;
    assert_eq!(high.len(), 1, "severity >= 800 应只返回一条事件");
    assert_eq!(high[0].severity, 900);

    let all = read_event_history_with_filter(
        &mut history,
        &process,
        &start,
        &end,
        1,
        &event_history_filter(500),
    )?;
    assert_eq!(
        all.iter().map(|event| event.severity).collect::<Vec<_>>(),
        vec![600, 900],
        "过滤后的事件应按记录顺序返回"
    );

    let none = read_event_history_with_filter(
        &mut history,
        &process,
        &start,
        &end,
        0,
        &event_history_filter(950),
    )?;
    assert!(none.is_empty(), "severity >= 950 不应返回事件");
    history.disconnect();
    Ok(())
}

#[tokio::test]
async fn event_history_time_and_source_name_semantics() -> Result<()> {
    let port = free_port()?;
    let (endpoint, _server) = TestServer::start(port, POINTS)?;
    let client = wait_connectable(&endpoint).await?;
    let ns = resolve_namespace(&client, NAMESPACE_URI).await?;
    let process = ua::NodeId::string(ns, "Process");
    let temperature = ua::NodeId::string(ns, "Temperature");

    let (tx, mut rx) = mpsc::unbounded_channel();
    let _events = EventSession::start(&client, &process, tx, EventOptions::default()).await?;
    let before = SystemTime::now();
    write_typed_value(&client, &temperature, "35").await?;
    let after_write = SystemTime::now();
    let live = wait_event(&mut rx).await?;
    disconnect(client).await;

    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .context("系统时间早于 Unix epoch")?
        .as_nanos();
    let start = ua::DateTime::try_from_unix_timestamp_nanos(i128::try_from(now)? - 60_000_000_000)?;
    let end = ua::DateTime::try_from_unix_timestamp_nanos(i128::try_from(now)? + 60_000_000_000)?;
    let mut history = connect_sync(&endpoint, &SecuritySettings::default())?;
    let events = read_event_history(&mut history, &process, &start, &end, 0)?;
    let recorded = events
        .iter()
        .find(|event| event.severity == 600)
        .context("缺少 severity 600 事件")?;

    // SourceName 用对象 display name，与 live 事件一致。
    assert_eq!(recorded.source_name, "DTSP Process");
    assert_eq!(live.source_name, "DTSP Process");

    // Time = 触发点位的源时间戳（落在写入区间内，而非监控检测时刻）；
    // ReceiveTime = 服务端记录时间，不早于 Time。
    let time = recorded.time.context("Time 应被填充")?;
    let receive_time = recorded.receive_time.context("ReceiveTime 应被填充")?;
    assert!(
        time >= before && time <= after_write,
        "Time 应落在写入区间内: {time:?} not in [{before:?}, {after_write:?}]"
    );
    assert!(receive_time >= time, "ReceiveTime 不应早于 Time");

    // SourceName 等值过滤按 display name 匹配，旧 source ID 不再命中。
    let filtered = read_event_history_with_filter(
        &mut history,
        &process,
        &start,
        &end,
        0,
        &source_name_filter("DTSP Process"),
    )?;
    assert_eq!(filtered.len(), 1);
    let none = read_event_history_with_filter(
        &mut history,
        &process,
        &start,
        &end,
        0,
        &source_name_filter("Process"),
    )?;
    assert!(none.is_empty(), "按旧 source ID 过滤不应再匹配");
    history.disconnect();
    Ok(())
}

#[tokio::test]
async fn event_history_delete_event_removes_only_target() -> Result<()> {
    let port = free_port()?;
    let (endpoint, mut server) = TestServer::start(port, POINTS)?;
    let client = wait_connectable(&endpoint).await?;
    let ns = resolve_namespace(&client, NAMESPACE_URI).await?;
    let process = ua::NodeId::string(ns, "Process");
    let temperature = ua::NodeId::string(ns, "Temperature");

    let (tx, mut rx) = mpsc::unbounded_channel();
    let _events = EventSession::start(&client, &process, tx, EventOptions::default()).await?;
    write_typed_value(&client, &temperature, "35").await?;
    assert_eq!(wait_event(&mut rx).await?.severity, 600);
    write_typed_value(&client, &temperature, "55").await?;
    assert_eq!(wait_event(&mut rx).await?.severity, 900);
    disconnect(client).await;

    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .context("系统时间早于 Unix epoch")?
        .as_nanos();
    let start = ua::DateTime::try_from_unix_timestamp_nanos(i128::try_from(now)? - 60_000_000_000)?;
    let end = ua::DateTime::try_from_unix_timestamp_nanos(i128::try_from(now)? + 60_000_000_000)?;
    let mut history = connect_sync(&endpoint, &SecuritySettings::default())?;
    let events = read_event_history(&mut history, &process, &start, &end, 1)?;
    assert_eq!(events.len(), 2);
    let critical = events
        .iter()
        .find(|event| event.severity == 900)
        .context("缺少 severity 900 事件")?;
    assert_eq!(critical.event_id_bytes.len(), 16, "EventId 应为 16 字节");

    // 同时提交一个未知 ID：目标删除成功，未知 ID 返回 BadEventIdUnknown。
    let unknown = [0u8; 16];
    let statuses = delete_event_history(
        &mut history,
        &process,
        &[&critical.event_id_bytes, &unknown],
    )?;
    assert_eq!(statuses.len(), 2);
    assert!(statuses[0].is_good(), "目标事件应删除成功: {statuses:?}");
    assert!(!statuses[1].is_good(), "未知 EventId 应失败: {statuses:?}");

    let remaining = read_event_history(&mut history, &process, &start, &end, 0)?;
    assert_eq!(
        remaining
            .iter()
            .map(|event| event.severity)
            .collect::<Vec<_>>(),
        vec![600],
        "只应删除目标事件"
    );
    history.disconnect();

    // 删除随 SQLite 持久化：优雅重启后 900 事件不恢复。
    server.stop_gracefully()?;
    server.restart()?;
    let probe = wait_connectable(&endpoint).await?;
    disconnect(probe).await;
    let mut history = connect_sync(&endpoint, &SecuritySettings::default())?;
    let persisted = read_event_history(&mut history, &process, &start, &end, 0)?;
    history.disconnect();
    assert_eq!(
        persisted
            .iter()
            .map(|event| event.severity)
            .collect::<Vec<_>>(),
        vec![600],
        "重启后已删除事件不应恢复"
    );
    Ok(())
}

/// 证明 severity 下限由服务端 WhereClause 过滤：用原始订阅回调只计数、不在客户端过滤。
#[tokio::test]
async fn where_clause_filters_low_severity_on_server_side() -> Result<()> {
    use open62541::{MonitoredItemCreateRequestBuilder, MonitoredItemValue, SubscriptionBuilder};

    let port = free_port()?;
    let (endpoint, _server) = TestServer::start(port, POINTS)?;
    let client = wait_connectable(&endpoint).await?;
    let ns = resolve_namespace(&client, NAMESPACE_URI).await?;
    let process = ua::NodeId::string(ns, "Process");
    let temperature = ua::NodeId::string(ns, "Temperature");

    let (_, subscription) = SubscriptionBuilder::default()
        .requested_publishing_interval(Some(Duration::from_millis(200)))
        .create(&client)
        .await
        .context("创建原始事件订阅失败")?;
    let request = MonitoredItemCreateRequestBuilder::new([process.clone()])
        .attribute_id(ua::AttributeId::EVENTNOTIFIER)
        .filter(comm_opcua::client::event_filter_with_min_severity(700))
        .queue_size(16)
        .discard_oldest(true);
    let (tx, mut rx) = mpsc::unbounded_channel::<u16>();
    let results = subscription
        .create_monitored_items_callback(request, move |_| {
            let tx = tx.clone();
            move |value: MonitoredItemValue| {
                // 不做任何客户端 severity 过滤：收到什么就上报什么。
                if let Some(fields) = value.fields() {
                    let severity = fields
                        .get(3)
                        .and_then(|field| field.to_scalar::<ua::UInt16>())
                        .map(|value| value.value())
                        .unwrap_or(0);
                    let _unused = tx.send(severity);
                }
            }
        })
        .await
        .context("创建原始事件监控项失败")?;
    let mut _items = Vec::new();
    for result in results {
        let (_, item) = result.context("服务端拒绝带 WhereClause 的事件监控项")?;
        _items.push(item);
    }

    // 40 越过 30 阈值触发 severity=600 事件：低于 700，服务端应直接过滤掉。
    write_typed_value(&client, &temperature, "40").await?;
    assert!(
        timeout(Duration::from_millis(1500), rx.recv())
            .await
            .is_err(),
        "severity 600 事件不应被服务端下发到 >=700 的监控项"
    );

    // 回落后再越限到 60：同时触发 600 与 900，只有 900 应到达。
    write_typed_value(&client, &temperature, "25").await?;
    tokio::time::sleep(Duration::from_millis(500)).await;
    write_typed_value(&client, &temperature, "60").await?;
    let severity = timeout(NOTIFICATION_TIMEOUT, rx.recv())
        .await
        .context("等待 severity 900 事件超时")?
        .context("事件通道关闭")?;
    assert_eq!(severity, 900, "应只收到 >=700 的 severity 900 事件");
    assert!(
        timeout(Duration::from_millis(800), rx.recv())
            .await
            .is_err(),
        "同一次越限的 severity 600 事件不应被下发"
    );

    disconnect(client).await;
    Ok(())
}

#[tokio::test]
async fn severity_below_threshold_is_filtered() -> Result<()> {
    let port = free_port()?;
    let (endpoint, _server) = TestServer::start(port, POINTS)?;
    let client = wait_connectable(&endpoint).await?;
    let ns = resolve_namespace(&client, NAMESPACE_URI).await?;
    let process = ua::NodeId::string(ns, "Process");
    let temperature = ua::NodeId::string(ns, "Temperature");

    let (filtered_tx, mut filtered_rx) = mpsc::unbounded_channel();
    let _filtered = EventSession::start(
        &client,
        &process,
        filtered_tx,
        EventOptions {
            min_severity: 700,
            ..EventOptions::default()
        },
    )
    .await?;

    write_typed_value(&client, &temperature, "40").await?;
    tokio::time::sleep(Duration::from_millis(800)).await;
    assert!(
        filtered_rx.try_recv().is_err(),
        "severity 600 低于 700 下限，不应进入客户端通道"
    );

    // 同一服务端事件仍在上升沿；回落再越限后，低阈值订阅应收到。
    let (tx, mut rx) = mpsc::unbounded_channel();
    let _accepted = EventSession::start(
        &client,
        &process,
        tx,
        EventOptions {
            min_severity: 500,
            ..EventOptions::default()
        },
    )
    .await?;
    write_typed_value(&client, &temperature, "25").await?;
    tokio::time::sleep(Duration::from_millis(600)).await;
    write_typed_value(&client, &temperature, "40").await?;
    let event = wait_event(&mut rx).await?;
    assert_eq!(event.severity, 600);

    disconnect(client).await;
    Ok(())
}

#[tokio::test]
async fn event_subscription_recovers_after_client_reconnect() -> Result<()> {
    let port = free_port()?;
    let (endpoint, _server) = TestServer::start(port, POINTS)?;
    let probe = wait_connectable(&endpoint).await?;
    let ns = resolve_namespace(&probe, NAMESPACE_URI).await?;
    disconnect(probe).await;
    let process = ua::NodeId::string(ns, "Process");
    let temperature = ua::NodeId::string(ns, "Temperature");

    let first = wait_connectable(&endpoint).await?;
    let (tx, mut rx) = mpsc::unbounded_channel();
    let _events = EventSession::start(&first, &process, tx, EventOptions::default()).await?;
    write_typed_value(&first, &temperature, "40").await?;
    wait_event(&mut rx).await?;
    disconnect(first).await;

    // 新客户端模拟 TUI 重连后的会话：重新发现、重新订阅，再触发一次上升沿。
    let second = wait_connectable(&endpoint).await?;
    let sources = discover_event_sources(&second, std::slice::from_ref(&process)).await;
    assert_eq!(sources, vec![process.clone()]);
    let (tx, mut rx) = mpsc::unbounded_channel();
    let _events = EventSession::start(&second, &process, tx, EventOptions::default()).await?;
    write_typed_value(&second, &temperature, "25").await?;
    tokio::time::sleep(Duration::from_millis(600)).await;
    write_typed_value(&second, &temperature, "40").await?;
    let event = wait_event(&mut rx).await?;
    assert_eq!(event.severity, 600);

    disconnect(second).await;
    Ok(())
}

const ARRAY_EVENT_POINTS: &str = r#"[[objects]]
id = "Process"
browse_name = "Process"
display_name = "DTSP Process"

[[points]]
id = "Temperature"
parent = "Process"
browse_name = "Temperature"
display_name = "Temperature"
data_type = "double"
initial_value = 25.0
access = "read_write"

[[event_types]]
id = "Process.ArrayAlarm"
display_name = "Array Alarm"
fields = [
  { name = "Samples", data_type = "double_array" },
  { name = "Levels", data_type = "int32_array" },
]

[[events]]
id = "ArrayTemperatureHigh"
display_name = "Array Temperature High"
source = "Process"
point = "Temperature"
condition = "above"
threshold = 30.0
severity = 650
message = "Array temperature alarm"
event_type = "Process.ArrayAlarm"
fields = { Samples = "[{value}, 2.5]", Levels = [1, 2, 3] }
"#;

#[tokio::test]
async fn custom_event_type_supports_array_fields() -> Result<()> {
    let port = free_port()?;
    let (endpoint, _server) = TestServer::start(port, ARRAY_EVENT_POINTS)?;
    let client = wait_connectable(&endpoint).await?;
    let ns = resolve_namespace(&client, NAMESPACE_URI).await?;
    let process = ua::NodeId::string(ns, "Process");
    let temperature = ua::NodeId::string(ns, "Temperature");

    let (tx, mut rx) = mpsc::unbounded_channel();
    let options = EventOptions {
        extra_fields: vec!["Samples".into(), "Levels".into()],
        ..EventOptions::default()
    };
    let _events = EventSession::start(&client, &process, tx, options).await?;

    write_typed_value(&client, &temperature, "40").await?;
    let event = wait_event(&mut rx).await?;
    assert_eq!(event.severity, 650);
    assert_eq!(event.message, "Array temperature alarm");
    let extras = event
        .extra_fields
        .iter()
        .cloned()
        .collect::<std::collections::HashMap<_, _>>();
    assert_eq!(
        extras.get("Samples").map(String::as_str),
        Some("[40.000, 2.500]")
    );
    assert_eq!(extras.get("Levels").map(String::as_str), Some("[1, 2, 3]"));

    disconnect(client).await;
    Ok(())
}
