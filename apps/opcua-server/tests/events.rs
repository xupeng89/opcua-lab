//! Events 端到端：真实服务端按阈值越限触发 BaseEventType，客户端按标准字段订阅。

mod common;

use anyhow::{Context, Result};
use comm_opcua::{
    client_api::{
        EventOptions, EventSession, connect_sync, delete_event_history, discover_event_sources,
        event_history_filter, read_event_history, read_event_history_with_filter,
        resolve_namespace, write_typed_value,
    },
    security::SecuritySettings,
};
use common::{TestServer, disconnect, free_port, wait_connectable};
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
    rx: &mut mpsc::UnboundedReceiver<comm_opcua::client_api::EventNotification>,
) -> Result<comm_opcua::client_api::EventNotification> {
    timeout(Duration::from_secs(5), rx.recv())
        .await
        .context("等待事件超时")?
        .context("事件通道关闭")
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
    let ns = resolve_namespace(&wait_connectable(&endpoint).await?, NAMESPACE_URI).await?;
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
