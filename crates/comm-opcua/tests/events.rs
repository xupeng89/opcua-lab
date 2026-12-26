//! 服务端事件规则 + 客户端事件订阅端到端测试。

use std::{
    collections::HashMap,
    time::{Duration, SystemTime},
};

use comm_config::OpcuaConfig;
use comm_core::{PointStore, PointValue};
use comm_opcua::{
    client::{
        ClientHandle, EventOptions, EventSession, HistoryEventOptions, NodeRef,
        delete_event_history, discover_event_sources, event_filter_with_min_severity,
        read_event_history, read_event_history_with_filter,
    },
    security::SecuritySettings,
    server::{start_server_instance, sync_points_to_store},
};
use comm_points::PointsConfig;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

fn free_port() -> u16 {
    std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

fn test_config(port: u16) -> OpcuaConfig {
    OpcuaConfig {
        endpoint: format!("opc.tcp://127.0.0.1:{port}/opcua-lab"),
        application_uri: "urn:opcua-lab:events-test".to_owned(),
        namespace_uris: vec!["urn:opcua-lab:events".to_owned()],
        namespace_aliases: HashMap::new(),
        security_policy: "None".to_owned(),
        security_mode: "None".to_owned(),
        subscription: None,
        reliability: None,
        security: None,
        discovery: None,
        events: None,
        lds_server: None,
        mapping_cache_path: None,
    }
}

const BASE_POINTS: &str = r#"
[[objects]]
id = "plant"
browse_name = "Plant"
display_name = "Plant"

[[points]]
id = "temp"
parent = "plant"
browse_name = "Temperature"
display_name = "Temperature"
data_type = "double"
initial_value = 20.0
access = "read_only"

[[events]]
id = "TemperatureHigh"
display_name = "Temperature High"
source = "plant"
point = "temp"
condition = "above"
threshold = 38.0
severity = 600
"#;

async fn set_temp(store: &PointStore, value: f64) {
    store
        .update_with_quality_at(
            "temp",
            PointValue::Double(value),
            comm_core::PointQuality::Good,
            Some(std::time::SystemTime::now()),
        )
        .expect("update temp");
}

#[tokio::test]
async fn server_threshold_event_reaches_client_subscription() {
    let port = free_port();
    let config = test_config(port);
    let points: PointsConfig = toml::from_str(BASE_POINTS).unwrap();
    let store = PointStore::new(256);
    sync_points_to_store(&store, &points).unwrap();
    let cancel = CancellationToken::new();
    let server = start_server_instance(&config, &points, store.clone(), cancel.child_token())
        .await
        .expect("start server");
    let security = SecuritySettings::from_config(&config).unwrap();
    let client = ClientHandle::connect(&config, &security)
        .await
        .expect("connect client");
    let ns = *server
        .shared()
        .namespaces
        .read()
        .unwrap()
        .get("urn:opcua-lab:events")
        .expect("primary namespace registered");
    let plant = NodeRef::string(ns, "plant");

    let sources = discover_event_sources(&client, std::slice::from_ref(&plant)).await;
    assert_eq!(sources, vec![plant.clone()]);

    let (tx, mut rx) = mpsc::unbounded_channel();
    let options = EventOptions {
        publishing_interval: Duration::from_millis(100),
        ..EventOptions::default()
    };
    let session = EventSession::start(&client, &plant, tx, options)
        .await
        .expect("start event session");

    set_temp(&store, 42.5).await;
    let event = tokio::time::timeout(Duration::from_secs(3), rx.recv())
        .await
        .expect("event timeout")
        .expect("event channel closed");
    assert_eq!(event.severity, 600);
    assert_eq!(event.source_name, "Plant");
    assert!(event.message.contains("temp=42.500"), "{}", event.message);
    assert!(!event.event_id_bytes.is_empty());
    assert!(event.event_type.contains("2041"), "{}", event.event_type);
    assert!(event.time.is_some());
    assert!(event.receive_time.is_some());

    // 阈值持续越限只报一次；回落后再次越限才重新报。
    set_temp(&store, 45.0).await;
    assert!(
        tokio::time::timeout(Duration::from_millis(700), rx.recv())
            .await
            .is_err(),
        "持续越限不应重复触发"
    );
    set_temp(&store, 30.0).await;
    tokio::time::sleep(Duration::from_millis(400)).await;
    set_temp(&store, 50.0).await;
    let second = tokio::time::timeout(Duration::from_secs(3), rx.recv())
        .await
        .expect("second event timeout")
        .expect("event channel closed");
    assert!(second.message.contains("50.000"), "{}", second.message);

    // 服务端 WhereClause：severity 下限高于事件 severity 时不下发。
    let (filtered_tx, mut filtered_rx) = mpsc::unbounded_channel();
    let filtered_options = EventOptions {
        publishing_interval: Duration::from_millis(100),
        min_severity: 700,
        ..EventOptions::default()
    };
    let filtered_session = EventSession::start(&client, &plant, filtered_tx, filtered_options)
        .await
        .expect("start filtered event session");
    set_temp(&store, 30.0).await;
    tokio::time::sleep(Duration::from_millis(400)).await;
    set_temp(&store, 60.0).await;
    assert!(
        tokio::time::timeout(Duration::from_millis(900), filtered_rx.recv())
            .await
            .is_err(),
        "低于 min_severity 的事件不应到达客户端"
    );

    let triggers = server
        .shared()
        .counters
        .event_triggers
        .load(std::sync::atomic::Ordering::Relaxed);
    assert!(
        triggers >= 3,
        "EventTriggers 计数应至少为 3，实际 {triggers}"
    );

    filtered_session
        .shutdown()
        .await
        .expect("shutdown filtered");
    session.shutdown().await.expect("shutdown event");
    client.disconnect().await.expect("disconnect");
    server.shutdown().await.expect("server shutdown");
}

#[tokio::test]
async fn custom_event_type_fields_are_delivered() {
    let points: PointsConfig = toml::from_str(&format!(
        r#"{BASE_POINTS}

[[event_types]]
id = "ProcessAlarm"
display_name = "Process Alarm"

[[event_types.fields]]
name = "CurrentValue"
data_type = "double"

[[event_types.fields]]
name = "Threshold"
data_type = "double"

[[events]]
id = "CustomHigh"
display_name = "Custom High"
source = "plant"
point = "temp"
condition = "above"
threshold = 30.0
severity = 700
event_type = "ProcessAlarm"
fields = {{ CurrentValue = "{{value}}", Threshold = "{{threshold}}" }}
"#
    ))
    .unwrap();
    let port = free_port();
    let config = test_config(port);
    let store = PointStore::new(256);
    sync_points_to_store(&store, &points).unwrap();
    let cancel = CancellationToken::new();
    let server = start_server_instance(&config, &points, store.clone(), cancel.child_token())
        .await
        .expect("start server");
    let security = SecuritySettings::from_config(&config).unwrap();
    let client = ClientHandle::connect(&config, &security)
        .await
        .expect("connect client");
    let ns = *server
        .shared()
        .namespaces
        .read()
        .unwrap()
        .get("urn:opcua-lab:events")
        .expect("primary namespace registered");
    let plant = NodeRef::string(ns, "plant");

    let (tx, mut rx) = mpsc::unbounded_channel();
    let options = EventOptions {
        publishing_interval: Duration::from_millis(100),
        min_severity: 700,
        extra_fields: vec!["CurrentValue".to_owned(), "Threshold".to_owned()],
        ..EventOptions::default()
    };
    let session = EventSession::start(&client, &plant, tx, options)
        .await
        .expect("start custom event session");
    set_temp(&store, 35.0).await;
    let event = tokio::time::timeout(Duration::from_secs(3), rx.recv())
        .await
        .expect("custom event timeout")
        .expect("event channel closed");
    assert_eq!(event.severity, 700);
    assert!(
        event.event_type.contains("ProcessAlarm"),
        "event_type 应为自定义类型: {}",
        event.event_type
    );
    assert_eq!(
        event.extra_fields,
        vec![
            ("CurrentValue".to_owned(), "35".to_owned()),
            ("Threshold".to_owned(), "30".to_owned()),
        ]
    );

    session.shutdown().await.expect("shutdown event");
    client.disconnect().await.expect("disconnect");
    server.shutdown().await.expect("server shutdown");
}

#[tokio::test]
async fn event_history_read_filter_paginate_and_delete() {
    let port = free_port();
    let config = test_config(port);
    let points_text = format!("{BASE_POINTS}\n[history]\nenabled = true\ncapacity = 8\n");
    let points: PointsConfig = toml::from_str(&points_text).unwrap();
    let store = PointStore::new(256);
    sync_points_to_store(&store, &points).unwrap();
    let cancel = CancellationToken::new();
    let server = start_server_instance(&config, &points, store.clone(), cancel.child_token())
        .await
        .expect("start server");
    let security = SecuritySettings::from_config(&config).unwrap();
    let client = ClientHandle::connect(&config, &security)
        .await
        .expect("connect client");
    let ns = *server
        .shared()
        .namespaces
        .read()
        .unwrap()
        .get("urn:opcua-lab:events")
        .expect("primary namespace registered");
    let plant = NodeRef::string(ns, "plant");

    // 触发两次上升沿事件（中间回落），等待事件监控任务记录。
    let start = SystemTime::now() - Duration::from_secs(60);
    set_temp(&store, 42.5).await;
    tokio::time::sleep(Duration::from_millis(450)).await;
    set_temp(&store, 30.0).await;
    tokio::time::sleep(Duration::from_millis(400)).await;
    set_temp(&store, 50.0).await;
    let end = SystemTime::now() + Duration::from_secs(60);
    let mut all = Vec::new();
    for _ in 0..40 {
        let mut options = HistoryEventOptions::new(start, end);
        // 每页 1 条，验证客户端自动跟随 continuation point。
        options.max_values_per_node = 1;
        all = read_event_history(&client, &plant, &options)
            .await
            .expect("read event history");
        if all.len() == 2 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert_eq!(all.len(), 2, "应记录两次事件，实际 {all:?}");
    assert_eq!(all[0].severity, 600);
    assert_eq!(all[0].source_name, "Plant");
    assert!(all[0].message.contains("42.500"), "{}", all[0].message);
    assert!(all[1].message.contains("50.000"), "{}", all[1].message);
    assert!(!all[0].event_id_bytes.is_empty());
    assert_ne!(all[0].event_id_bytes, all[1].event_id_bytes);
    assert!(all[0].time.is_some());
    assert!(all[0].receive_time.is_some());

    // WhereClause：severity 下限高于事件 severity 时读不到，等于时全部返回。
    let mut filtered_options = HistoryEventOptions::new(start, end);
    filtered_options.min_severity = 700;
    let filtered = read_event_history(&client, &plant, &filtered_options)
        .await
        .expect("read filtered event history");
    assert!(filtered.is_empty());
    filtered_options.min_severity = 600;
    let filtered = read_event_history(&client, &plant, &filtered_options)
        .await
        .expect("read filtered event history");
    assert_eq!(filtered.len(), 2);

    // Like 过滤：只返回 Message 包含 42.500 的事件（验证服务端 Like 模式匹配）。
    let mut like_filter = event_filter_with_min_severity(0);
    like_filter.where_clause = opcua::types::ContentFilter {
        elements: Some(vec![opcua::types::ContentFilterElement {
            filter_operator: opcua::types::FilterOperator::Like,
            filter_operands: Some(vec![
                opcua::types::ExtensionObject::from_message(opcua::types::SimpleAttributeOperand {
                    type_definition_id: opcua::types::ObjectTypeId::BaseEventType.into(),
                    browse_path: Some(vec![opcua::types::QualifiedName::new(0, "Message")]),
                    attribute_id: 13,
                    index_range: Default::default(),
                }),
                opcua::types::ExtensionObject::from_message(opcua::types::LiteralOperand {
                    value: opcua::types::Variant::String(opcua::types::UAString::from("%42.500%")),
                }),
            ]),
        }]),
    };
    let liked = read_event_history_with_filter(&client, &plant, start, end, 10, &like_filter, &[])
        .await
        .expect("read like-filtered event history");
    assert_eq!(liked.len(), 1, "Like 过滤应只保留 42.500 事件: {liked:?}");
    assert!(liked[0].message.contains("42.500"));

    let single_filter = |operator: opcua::types::FilterOperator,
                         operands: Vec<opcua::types::ExtensionObject>| {
        let mut filter = event_filter_with_min_severity(0);
        filter.where_clause = opcua::types::ContentFilter {
            elements: Some(vec![opcua::types::ContentFilterElement {
                filter_operator: operator,
                filter_operands: Some(operands),
            }]),
        };
        filter
    };
    let field_operand = |name: &str| {
        opcua::types::ExtensionObject::from_message(opcua::types::SimpleAttributeOperand {
            type_definition_id: opcua::types::ObjectTypeId::BaseEventType.into(),
            browse_path: Some(vec![opcua::types::QualifiedName::new(0, name)]),
            attribute_id: 13,
            index_range: Default::default(),
        })
    };
    let bitwise_filter = single_filter(
        opcua::types::FilterOperator::BitwiseAnd,
        vec![
            field_operand("Severity"),
            opcua::types::ExtensionObject::from_message(opcua::types::LiteralOperand {
                value: opcua::types::Variant::UInt16(0x200),
            }),
        ],
    );
    let bitwise =
        read_event_history_with_filter(&client, &plant, start, end, 10, &bitwise_filter, &[])
            .await
            .expect("read bitwise-filtered event history");
    assert_eq!(bitwise.len(), 2, "Severity 600 应匹配 BitwiseAnd 0x200");

    let is_null_time = single_filter(
        opcua::types::FilterOperator::IsNull,
        vec![field_operand("LocalTime")],
    );
    let null_times =
        read_event_history_with_filter(&client, &plant, start, end, 10, &is_null_time, &[])
            .await
            .expect("read is-null event history");
    assert_eq!(null_times.len(), 2, "LocalTime 恒为空应匹配 IsNull");
    let is_null_message = single_filter(
        opcua::types::FilterOperator::IsNull,
        vec![field_operand("Message")],
    );
    let non_null =
        read_event_history_with_filter(&client, &plant, start, end, 10, &is_null_message, &[])
            .await
            .expect("read is-null message event history");
    assert!(non_null.is_empty(), "Message 非空不应匹配 IsNull");

    // InView / RelatedTo：当前事件模型无 View 节点与事件关联关系，保持明确不支持。
    let in_view = single_filter(
        opcua::types::FilterOperator::InView,
        vec![opcua::types::ExtensionObject::from_message(
            opcua::types::LiteralOperand {
                value: opcua::types::Variant::NodeId(Box::new(plant.as_ua_node_id().clone())),
            },
        )],
    );
    let related_to = single_filter(
        opcua::types::FilterOperator::RelatedTo,
        vec![
            field_operand("SourceNode"),
            opcua::types::ExtensionObject::from_message(opcua::types::LiteralOperand {
                value: opcua::types::Variant::String(opcua::types::UAString::from("related")),
            }),
            opcua::types::ExtensionObject::from_message(opcua::types::LiteralOperand {
                value: opcua::types::Variant::String(opcua::types::UAString::from("source")),
            }),
            opcua::types::ExtensionObject::from_message(opcua::types::LiteralOperand {
                value: opcua::types::Variant::String(opcua::types::UAString::from("field")),
            }),
            opcua::types::ExtensionObject::from_message(opcua::types::LiteralOperand {
                value: opcua::types::Variant::String(opcua::types::UAString::from("x")),
            }),
            opcua::types::ExtensionObject::from_message(opcua::types::LiteralOperand {
                value: opcua::types::Variant::String(opcua::types::UAString::from("y")),
            }),
        ],
    );
    for (label, filter) in [("InView", &in_view), ("RelatedTo", &related_to)] {
        let rejected = read_event_history_with_filter(&client, &plant, start, end, 10, filter, &[])
            .await
            .expect_err("InView/RelatedTo 应明确返回不支持");
        assert!(
            matches!(
                rejected,
                comm_opcua::client::HistoryReadError::Rejected {
                    ref status_name,
                    ..
                } if status_name.contains("BadHistoryOperationUnsupported")
            ),
            "{label} 应返回 BadHistoryOperationUnsupported，实际: {rejected:?}"
        );
    }

    // Cast：Severity(UInt16, 600) -> Double 后与 600.0 比较。
    let mut cast_filter = event_filter_with_min_severity(0);
    cast_filter.where_clause = opcua::types::ContentFilter {
        elements: Some(vec![
            opcua::types::ContentFilterElement {
                filter_operator: opcua::types::FilterOperator::GreaterThanOrEqual,
                filter_operands: Some(vec![
                    opcua::types::ExtensionObject::from_message(opcua::types::ElementOperand {
                        index: 1,
                    }),
                    opcua::types::ExtensionObject::from_message(opcua::types::LiteralOperand {
                        value: opcua::types::Variant::Double(600.0),
                    }),
                ]),
            },
            opcua::types::ContentFilterElement {
                filter_operator: opcua::types::FilterOperator::Cast,
                filter_operands: Some(vec![
                    field_operand("Severity"),
                    opcua::types::ExtensionObject::from_message(opcua::types::LiteralOperand {
                        value: opcua::types::Variant::NodeId(Box::new(opcua::types::NodeId::new(
                            0, 11u32,
                        ))),
                    }),
                ]),
            },
        ]),
    };
    let casted = read_event_history_with_filter(&client, &plant, start, end, 10, &cast_filter, &[])
        .await
        .expect("read cast-filtered event history");
    assert_eq!(casted.len(), 2, "Severity Cast Double 后应匹配 >= 600.0");

    // 删除首个事件 + 一个未知 ID：逐条状态返回，只删除目标。
    let outcome = delete_event_history(
        &client,
        &plant,
        &[all[0].event_id_bytes.clone(), vec![0xDE, 0xAD]],
    )
    .await
    .expect("delete event history");
    assert!(outcome.status.is_good(), "{:?}", outcome.status);
    assert_eq!(
        outcome.operation_results,
        vec![
            opcua::types::StatusCode::Good,
            opcua::types::StatusCode::BadEventIdUnknown
        ]
    );
    let mut options = HistoryEventOptions::new(start, end);
    options.max_values_per_node = 10;
    let remaining = read_event_history(&client, &plant, &options)
        .await
        .expect("read remaining events");
    assert_eq!(remaining.len(), 1);
    assert_eq!(remaining[0].event_id_bytes, all[1].event_id_bytes);
    assert!(remaining[0].message.contains("50.000"));

    let outcome = delete_event_history(&client, &plant, &[all[1].event_id_bytes.clone()])
        .await
        .expect("delete remaining event");
    assert_eq!(
        outcome.operation_results,
        vec![opcua::types::StatusCode::Good]
    );
    let remaining = read_event_history(&client, &plant, &options)
        .await
        .expect("read after delete");
    assert!(remaining.is_empty());

    client.disconnect().await.expect("disconnect");
    server.shutdown().await.expect("server shutdown");
}

#[tokio::test]
async fn event_history_of_type_filter_matches_subtype_chain() {
    let port = free_port();
    let config = test_config(port);
    let points_text = format!(
        r#"{BASE_POINTS}

[history]
enabled = true
capacity = 8

[[event_types]]
id = "ProcessEvent"
display_name = "Process Event"
fields = []

[[event_types]]
id = "ProcessAlarm"
display_name = "Process Alarm"
super_type = "ProcessEvent"
fields = []

[[events]]
id = "SubtypeHigh"
display_name = "Subtype High"
source = "plant"
point = "temp"
condition = "above"
threshold = 30.0
severity = 700
event_type = "ProcessAlarm"
"#
    );
    let points: PointsConfig = toml::from_str(&points_text).unwrap();
    let store = PointStore::new(256);
    sync_points_to_store(&store, &points).unwrap();
    let cancel = CancellationToken::new();
    let server = start_server_instance(&config, &points, store.clone(), cancel.child_token())
        .await
        .expect("start server");
    let security = SecuritySettings::from_config(&config).unwrap();
    let client = ClientHandle::connect(&config, &security)
        .await
        .expect("connect client");
    let ns = *server
        .shared()
        .namespaces
        .read()
        .unwrap()
        .get("urn:opcua-lab:events")
        .expect("primary namespace registered");
    let plant = NodeRef::string(ns, "plant");

    let start = SystemTime::now() - Duration::from_secs(60);
    set_temp(&store, 35.0).await;
    let end = SystemTime::now() + Duration::from_secs(60);
    let mut all = Vec::new();
    for _ in 0..40 {
        all = read_event_history(&client, &plant, &HistoryEventOptions::new(start, end))
            .await
            .expect("read event history");
        if !all.is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert_eq!(all.len(), 1, "应记录一条自定义子类型事件: {all:?}");

    let read_matching = |target: opcua::types::NodeId| {
        let mut filter = event_filter_with_min_severity(0);
        filter.where_clause = opcua::types::ContentFilter {
            elements: Some(vec![opcua::types::ContentFilterElement {
                filter_operator: opcua::types::FilterOperator::OfType,
                filter_operands: Some(vec![opcua::types::ExtensionObject::from_message(
                    opcua::types::LiteralOperand {
                        value: opcua::types::Variant::NodeId(Box::new(target)),
                    },
                )]),
            }]),
        };
        filter
    };

    let exact_filter = read_matching(opcua::types::NodeId::new(ns, "ProcessAlarm"));
    let exact = read_event_history_with_filter(&client, &plant, start, end, 10, &exact_filter, &[])
        .await
        .expect("read exact of-type filtered event history");
    assert_eq!(exact.len(), 1, "OfType 应匹配精确事件类型");

    let parent_filter = read_matching(opcua::types::NodeId::new(ns, "ProcessEvent"));
    let parent =
        read_event_history_with_filter(&client, &plant, start, end, 10, &parent_filter, &[])
            .await
            .expect("read parent of-type filtered event history");
    assert_eq!(parent.len(), 1, "OfType 应匹配配置的父事件类型");

    let base_filter = read_matching(opcua::types::ObjectTypeId::BaseEventType.into());
    let base = read_event_history_with_filter(&client, &plant, start, end, 10, &base_filter, &[])
        .await
        .expect("read base of-type filtered event history");
    assert_eq!(base.len(), 1, "OfType 应沿配置继承链匹配 BaseEventType");

    let unrelated_filter = read_matching(opcua::types::NodeId::new(ns, "OtherEvent"));
    let unrelated =
        read_event_history_with_filter(&client, &plant, start, end, 10, &unrelated_filter, &[])
            .await
            .expect("read unrelated of-type filtered event history");
    assert!(unrelated.is_empty(), "无关事件类型不应匹配");

    client.disconnect().await.expect("disconnect");
    server.shutdown().await.expect("server shutdown");
}

#[tokio::test]
async fn reload_history_enables_event_history_and_preserves_events() {
    let port = free_port();
    let config = test_config(port);
    let points_text = format!("{BASE_POINTS}\n[history]\nenabled = false\n");
    let points: PointsConfig = toml::from_str(&points_text).unwrap();
    let store = PointStore::new(256);
    sync_points_to_store(&store, &points).unwrap();
    let cancel = CancellationToken::new();
    let server = start_server_instance(&config, &points, store.clone(), cancel.child_token())
        .await
        .expect("start server");
    let security = SecuritySettings::from_config(&config).unwrap();
    let client = ClientHandle::connect(&config, &security)
        .await
        .expect("connect client");
    let ns = *server
        .shared()
        .namespaces
        .read()
        .unwrap()
        .get("urn:opcua-lab:events")
        .expect("primary namespace registered");
    let plant = NodeRef::string(ns, "plant");

    // 关闭状态下触发一次事件并等待监控任务处理，此时不应写入事件历史。
    set_temp(&store, 45.0).await;
    tokio::time::sleep(Duration::from_millis(450)).await;
    set_temp(&store, 30.0).await;
    tokio::time::sleep(Duration::from_millis(400)).await;

    let enabled: PointsConfig = toml::from_str(&format!(
        "{BASE_POINTS}\n[history]\nenabled = true\ncapacity = 8\n"
    ))
    .unwrap();
    server
        .reload_history(&enabled)
        .expect("reload history enabled");

    let start = SystemTime::now() - Duration::from_secs(60);
    let end = SystemTime::now() + Duration::from_secs(60);
    let before = read_event_history(&client, &plant, &HistoryEventOptions::new(start, end))
        .await
        .expect("read disabled event history");
    assert!(before.is_empty(), "启用前的事件不应出现在历史中");

    // 热更新后触发新事件，事件历史存储及事件源历史通知位立即生效。
    set_temp(&store, 50.0).await;
    let mut events = Vec::new();
    for _ in 0..40 {
        events = read_event_history(&client, &plant, &HistoryEventOptions::new(start, end))
            .await
            .expect("read reloaded event history");
        if events.len() == 1 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert_eq!(events.len(), 1, "热更新后应记录一条事件: {events:?}");
    assert!(events[0].message.contains("50.000"));

    // 再次热更新收缩容量：合并保留事件窗口。
    let compact: PointsConfig = toml::from_str(&format!(
        "{BASE_POINTS}\n[history]\nenabled = true\ncapacity = 1\n"
    ))
    .unwrap();
    server
        .reload_history(&compact)
        .expect("reload history compact");
    let preserved = read_event_history(&client, &plant, &HistoryEventOptions::new(start, end))
        .await
        .expect("read preserved event history");
    assert_eq!(preserved.len(), 1);
    assert!(preserved[0].message.contains("50.000"));

    client.disconnect().await.expect("disconnect");
    server.shutdown().await.expect("server shutdown");
}

/// 事件突发压测：250 条规则每个扫描周期同时越限，连续 4 轮共 1000 条事件，
/// 验证服务端事件通知队列、Publish 分片与客户端订阅在突发下不丢事件且服务端仍可读。
#[tokio::test]
async fn event_burst_1000_events_are_delivered_without_loss() {
    const RULES: usize = 250;
    const ROUNDS: usize = 4;
    let mut toml_text = String::from(
        "[[objects]]\nid = \"plant\"\nbrowse_name = \"Plant\"\ndisplay_name = \"Plant\"\n",
    );
    for index in 0..RULES {
        toml_text.push_str(&format!(
            "\n[[points]]\nid = \"p{index}\"\nparent = \"plant\"\nbrowse_name = \"P{index}\"\ndisplay_name = \"P{index}\"\ndata_type = \"double\"\ninitial_value = 0.0\naccess = \"read_only\"\n"
        ));
    }
    for index in 0..RULES {
        toml_text.push_str(&format!(
            "\n[[events]]\nid = \"Burst{index}\"\ndisplay_name = \"Burst {index}\"\nsource = \"plant\"\npoint = \"p{index}\"\ncondition = \"above\"\nthreshold = 10.0\nseverity = 600\nmessage = \"burst\"\n"
        ));
    }
    let points: PointsConfig = toml::from_str(&toml_text).expect("parse burst points");
    let store = PointStore::new(RULES * 2);
    sync_points_to_store(&store, &points).expect("sync burst points");
    let port = free_port();
    let config = test_config(port);
    let cancel = CancellationToken::new();
    let server = start_server_instance(&config, &points, store.clone(), cancel.child_token())
        .await
        .expect("start burst server");
    let security = SecuritySettings::from_config(&config).expect("security");
    let client = ClientHandle::connect(&config, &security)
        .await
        .expect("connect burst client");
    let ns = *server
        .shared()
        .namespaces
        .read()
        .unwrap()
        .get("urn:opcua-lab:events")
        .expect("namespace registered");
    let plant = NodeRef::string(ns, "plant");
    let (tx, mut rx) = mpsc::unbounded_channel();
    let session = EventSession::start(
        &client,
        &plant,
        tx,
        EventOptions {
            publishing_interval: Duration::from_millis(100),
            queue_size: 400,
            ..EventOptions::default()
        },
    )
    .await
    .expect("start burst event session");

    let set_all = |value: f64| {
        let store = store.clone();
        async move {
            for index in 0..RULES {
                store
                    .update_with_quality_at(
                        &format!("p{index}"),
                        PointValue::Double(value),
                        comm_core::PointQuality::Good,
                        Some(SystemTime::now()),
                    )
                    .expect("update burst point");
            }
        }
    };
    for _ in 0..ROUNDS {
        set_all(20.0).await;
        tokio::time::sleep(Duration::from_millis(350)).await;
        set_all(0.0).await;
        tokio::time::sleep(Duration::from_millis(350)).await;
    }

    let expected = RULES * ROUNDS;
    let mut received = 0usize;
    let mut event_ids = std::collections::HashSet::with_capacity(expected);
    let deadline = tokio::time::Instant::now() + Duration::from_secs(8);
    while received < expected {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        assert!(
            !remaining.is_zero(),
            "等待事件突发超时: received {received}/{expected}"
        );
        let event = tokio::time::timeout(remaining, rx.recv())
            .await
            .unwrap_or_else(|_| panic!("等待事件突发超时: received {received}/{expected}"))
            .expect("事件通道关闭");
        assert_eq!(event.severity, 600);
        assert_eq!(event.message, "burst");
        assert!(
            event_ids.insert(event.event_id_bytes.clone()),
            "事件 EventId 不应重复"
        );
        received += 1;
    }
    assert_eq!(received, expected);

    let triggers = server
        .shared()
        .counters
        .event_triggers
        .load(std::sync::atomic::Ordering::Relaxed);
    assert!(
        triggers >= expected as u64,
        "EventTriggers 应至少为 {expected}，实际 {triggers}"
    );
    let reads = comm_opcua::client::read_values(&client, &[NodeRef::string(ns, "p0")])
        .await
        .expect("read after burst");
    assert!(
        reads[0].status.is_good(),
        "洪泛后读取失败: {:?}",
        reads[0].status
    );

    session.shutdown().await.expect("shutdown burst session");
    client.disconnect().await.expect("disconnect");
    server.shutdown().await.expect("shutdown burst server");
}

/// 持续千条每秒事件压测：1000 条阈值规则以 1s 为周期（高/低各保持 500ms），
/// 默认连续 5 轮共触发 5000 条事件（持续约 1000 条/秒），同时另一客户端每 100ms
/// 读取一次点位，验证持续事件洪泛下订阅不丢事件且服务端仍能及时响应普通读。
/// 可用 `EVENT_FLOOD_SECS` 延长轮数做长时事件洪泛验证。
/// 设置 `EVENT_FLOOD_HISTORY_SQLITE=<绝对路径>` 时启用事件历史 SQLite 持久化，
/// 可用 `EVENT_FLOOD_HISTORY_CAPACITY` 指定保留容量（默认 100000，最大 1000000），
/// 用于验证持续洪泛下事件历史磁盘写入与保留容量裁剪。
#[tokio::test]
async fn event_flood_1000_per_second_keeps_delivery_and_server_responsive() {
    let cycles = std::env::var("EVENT_FLOOD_SECS")
        .ok()
        .and_then(|value| value.parse::<usize>().ok())
        .filter(|value| *value >= 1)
        .unwrap_or(5);
    let history_sqlite = std::env::var("EVENT_FLOOD_HISTORY_SQLITE")
        .ok()
        .filter(|path| !path.trim().is_empty());
    let history_capacity = std::env::var("EVENT_FLOOD_HISTORY_CAPACITY")
        .ok()
        .and_then(|value| value.parse::<usize>().ok())
        .unwrap_or(100_000);
    run_event_flood_1000_per_second(cycles, history_sqlite.as_deref(), history_capacity, 1).await;
}

/// 回归：`[history]` 开启 SQLite 持久化时，点位样本与事件历史必须共用同一写线程/连接，
/// 短时并发写入后两张表都应完整落盘（此前各自打开连接会在持续洪泛下互相 `database is locked`）。
#[tokio::test]
async fn event_flood_with_sqlite_history_shares_writer_between_samples_and_events() {
    let nanos = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!(
        "opcua-event-flood-history-{}-{nanos}",
        std::process::id()
    ));
    std::fs::create_dir_all(&dir).expect("create history temp dir");
    let db = dir.join("events.sqlite3");
    run_event_flood_1000_per_second(2, Some(db.to_str().unwrap()), 100_000, 1).await;
    let _ = std::fs::remove_dir_all(dir);
}

#[tokio::test]
async fn event_flood_is_delivered_to_multiple_subscribers() {
    run_event_flood_1000_per_second(2, None, 100_000, 2).await;
}

async fn run_event_flood_1000_per_second(
    cycles: usize,
    history_sqlite: Option<&str>,
    history_capacity: usize,
    subscriber_count: usize,
) {
    const RULES: usize = 1000;
    let expected = RULES * cycles;
    let mut toml_text = String::from(
        "[[objects]]\nid = \"plant\"\nbrowse_name = \"Plant\"\ndisplay_name = \"Plant\"\n",
    );
    for index in 0..RULES {
        toml_text.push_str(&format!(
            "\n[[points]]\nid = \"p{index}\"\nparent = \"plant\"\nbrowse_name = \"P{index}\"\ndisplay_name = \"P{index}\"\ndata_type = \"double\"\ninitial_value = 0.0\naccess = \"read_only\"\n"
        ));
    }
    for index in 0..RULES {
        toml_text.push_str(&format!(
            "\n[[events]]\nid = \"Flood{index}\"\ndisplay_name = \"Flood {index}\"\nsource = \"plant\"\npoint = \"p{index}\"\ncondition = \"above\"\nthreshold = 10.0\nseverity = 600\nmessage = \"flood\"\n"
        ));
    }
    if let Some(path) = history_sqlite {
        let escaped = path.replace('\\', "\\\\").replace('"', "\\\"");
        toml_text.push_str(&format!(
            "\n[history]\nenabled = true\ncapacity = {history_capacity}\nsqlite_path = \"{escaped}\"\n"
        ));
    }
    let points: PointsConfig = toml::from_str(&toml_text).expect("parse flood points");
    let store = PointStore::new(RULES * 2);
    sync_points_to_store(&store, &points).expect("sync flood points");
    let port = free_port();
    let config = test_config(port);
    let cancel = CancellationToken::new();
    let server = start_server_instance(&config, &points, store.clone(), cancel.child_token())
        .await
        .expect("start flood server");
    let security = SecuritySettings::from_config(&config).expect("security");
    let ns = *server
        .shared()
        .namespaces
        .read()
        .unwrap()
        .get("urn:opcua-lab:events")
        .expect("namespace registered");
    let plant = NodeRef::string(ns, "plant");
    let mut subscribers = Vec::with_capacity(subscriber_count);
    for index in 0..subscriber_count {
        let mut subscriber_config = config.clone();
        subscriber_config.application_uri =
            format!("urn:opcua-lab:events-flood-subscriber-{index}");
        let client = ClientHandle::connect(&subscriber_config, &security)
            .await
            .expect("connect flood client");
        let (tx, rx) = mpsc::unbounded_channel();
        let session = EventSession::start(
            &client,
            &plant,
            tx,
            EventOptions {
                publishing_interval: Duration::from_millis(100),
                queue_size: 1000,
                ..EventOptions::default()
            },
        )
        .await
        .expect("start flood event session");
        subscribers.push((client, session, rx));
    }

    let probe_config = {
        let mut probe_config = config.clone();
        probe_config.application_uri = "urn:opcua-lab:events-flood-probe".to_owned();
        probe_config
    };
    let probe_client = ClientHandle::connect(&probe_config, &security)
        .await
        .expect("connect flood probe client");
    let probe_node = NodeRef::string(ns, "p0");
    let flood_done = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let probe_done = flood_done.clone();
    let probe = tokio::spawn(async move {
        let mut samples = 0usize;
        let mut errors = 0usize;
        let mut max_latency = Duration::ZERO;
        while !probe_done.load(std::sync::atomic::Ordering::Relaxed) {
            let started = std::time::Instant::now();
            match tokio::time::timeout(
                Duration::from_secs(2),
                comm_opcua::client::read_values(&probe_client, std::slice::from_ref(&probe_node)),
            )
            .await
            {
                Ok(Ok(items)) if items.len() == 1 && items[0].status.is_good() => {
                    samples += 1;
                    max_latency = max_latency.max(started.elapsed());
                }
                _ => errors += 1,
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        probe_client
            .disconnect()
            .await
            .expect("disconnect flood probe client");
        (samples, errors, max_latency)
    });

    let flood_store = store.clone();
    let flood = tokio::spawn(async move {
        let started = std::time::Instant::now();
        for _ in 0..cycles {
            for index in 0..RULES {
                flood_store
                    .update_with_quality_at(
                        &format!("p{index}"),
                        PointValue::Double(20.0),
                        comm_core::PointQuality::Good,
                        Some(SystemTime::now()),
                    )
                    .expect("update flood high");
            }
            tokio::time::sleep(Duration::from_millis(500)).await;
            for index in 0..RULES {
                flood_store
                    .update_with_quality_at(
                        &format!("p{index}"),
                        PointValue::Double(0.0),
                        comm_core::PointQuality::Good,
                        Some(SystemTime::now()),
                    )
                    .expect("update flood low");
            }
            tokio::time::sleep(Duration::from_millis(500)).await;
        }
        started.elapsed()
    });

    let receive_started = std::time::Instant::now();
    let mut received = vec![0usize; subscriber_count];
    let mut event_ids: Vec<std::collections::HashSet<Vec<u8>>> = (0..subscriber_count)
        .map(|_| std::collections::HashSet::with_capacity(expected))
        .collect();
    let deadline = tokio::time::Instant::now() + Duration::from_secs((cycles * 2 + 5) as u64);
    while received.iter().any(|&count| count < expected) {
        let mut progressed = false;
        for (index, (_, _, rx)) in subscribers.iter_mut().enumerate() {
            while received[index] < expected {
                match rx.try_recv() {
                    Ok(event) => {
                        assert_eq!(event.severity, 600);
                        assert_eq!(event.message, "flood");
                        assert!(
                            event_ids[index].insert(event.event_id_bytes.clone()),
                            "持续事件洪泛的 EventId 不应重复"
                        );
                        received[index] += 1;
                        progressed = true;
                    }
                    Err(tokio::sync::mpsc::error::TryRecvError::Empty) => break,
                    Err(tokio::sync::mpsc::error::TryRecvError::Disconnected) => {
                        panic!("事件通道在 subscriber {index} 关闭")
                    }
                }
            }
        }
        if !progressed {
            assert!(
                tokio::time::Instant::now() < deadline,
                "等待持续事件洪泛超时: received={received:?}/{expected}"
            );
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }
    let receive_elapsed = receive_started.elapsed();
    let flood_elapsed = flood.await.expect("flood task");
    flood_done.store(true, std::sync::atomic::Ordering::Relaxed);
    let (probe_samples, probe_errors, probe_max_latency) = probe.await.expect("probe task");

    let triggers = server
        .shared()
        .counters
        .event_triggers
        .load(std::sync::atomic::Ordering::Relaxed);
    println!(
        "event flood: cycles={cycles}, subscribers={subscriber_count}, flood_elapsed={flood_elapsed:?}, receive_elapsed={receive_elapsed:?}, received={received:?}/{expected}, probe_samples={probe_samples}, probe_errors={probe_errors}, probe_max_latency={probe_max_latency:?}, triggers={triggers}"
    );
    assert!(
        received.iter().all(|&count| count == expected),
        "每个订阅端都应收到完整事件: {received:?}/{expected}"
    );
    assert!(
        triggers >= expected as u64,
        "EventTriggers 应至少为 {expected}，实际 {triggers}"
    );
    assert_eq!(probe_errors, 0, "事件洪泛期间普通读取不应失败");
    assert!(
        probe_samples >= 10,
        "事件洪泛期间应完成至少 10 次普通读取，实际 {probe_samples}"
    );
    let reads = comm_opcua::client::read_values(&subscribers[0].0, &[NodeRef::string(ns, "p0")])
        .await
        .expect("read after flood");
    assert!(
        reads[0].status.is_good(),
        "洪泛后读取失败: {:?}",
        reads[0].status
    );

    for (client, session, _) in subscribers {
        session.shutdown().await.expect("shutdown flood session");
        client.disconnect().await.expect("disconnect flood client");
    }
    server.shutdown().await.expect("shutdown flood server");

    if let Some(path) = history_sqlite {
        let connection = rusqlite::Connection::open(path).expect("open event history sqlite");
        let integrity: String = connection
            .query_row("PRAGMA integrity_check", [], |row| row.get(0))
            .expect("event history integrity_check");
        assert_eq!(integrity, "ok");
        let rows: i64 = connection
            .query_row("SELECT COUNT(*) FROM history_event_records", [], |row| {
                row.get(0)
            })
            .expect("count event history rows");
        let (min_ns, max_ns): (i64, i64) = connection
            .query_row(
                "SELECT COALESCE(MIN(receive_time_ns), 0), COALESCE(MAX(receive_time_ns), 0) FROM history_event_records",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .expect("event history time range");
        let recent_10s: i64 = connection
            .query_row(
                "SELECT COUNT(*) FROM history_event_records WHERE receive_time_ns >= ?1",
                rusqlite::params![max_ns.saturating_sub(10_000_000_000)],
                |row| row.get(0),
            )
            .expect("count recent event history rows");
        let sample_rows: i64 = connection
            .query_row("SELECT COUNT(*) FROM history_samples", [], |row| row.get(0))
            .expect("count sample history rows");
        let retained = expected.min(history_capacity);
        assert_eq!(
            rows as usize, retained,
            "SQLite 事件历史行数应为 min(events, capacity): expected={expected}, capacity={history_capacity}, rows={rows}"
        );
        let per_point_samples = (cycles * 2).min(history_capacity);
        let sample_retained = RULES * per_point_samples;
        assert_eq!(
            sample_rows as usize, sample_retained,
            "SQLite 点位样本行数应为 RULES * min(2 * cycles, capacity): cycles={cycles}, capacity={history_capacity}, rows={sample_rows}, expected={sample_retained}"
        );
        let recent_expected = expected.min(RULES * 10).min(history_capacity);
        assert!(
            recent_10s as usize >= recent_expected * 8 / 10,
            "最近 10 秒事件历史行数不足: recent_10s={recent_10s}, expected≈{recent_expected}"
        );
        let db_bytes: u64 = ["", "-wal", "-shm"]
            .iter()
            .filter_map(|suffix| {
                std::fs::metadata(format!("{}{suffix}", path))
                    .ok()
                    .map(|m| m.len())
            })
            .sum();
        let rate = expected as f64 / flood_elapsed.as_secs_f64();
        println!(
            "event history sqlite: path={path}, event_rows={rows}/{retained}, sample_rows={sample_rows}/{sample_retained}, total_events={expected}, capacity={history_capacity}, integrity={integrity}, recent_10s={recent_10s}, receive_span_ms={}, db_bytes={db_bytes}, flood_elapsed={flood_elapsed:?}, persist_rate={rate:.1} events/s",
            max_ns.saturating_sub(min_ns) / 1_000_000
        );
    }
}
