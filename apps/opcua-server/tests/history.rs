//! HistoryRead 端到端：外部写入进入历史，客户端 raw HistoryRead 能读回。
//!
//! 使用 SQLite 配置验证启动与优雅重启恢复链路；不覆盖聚合读取。

mod common;

use anyhow::{Context, Result};
use comm_opcua::client_api::{
    connect_sync, read_at_time_history, read_processed_average_history, read_processed_history,
    read_raw_history, resolve_namespace, write_typed_value,
};
use common::{
    TestServer, disconnect, free_port, prepare_secure_config, wait_connectable,
    wait_connectable_with,
};
use open62541::{Client, ua};
use open62541_sys::{
    UA_NS0ID_AGGREGATEFUNCTION_COUNT, UA_NS0ID_AGGREGATEFUNCTION_MAXIMUM,
    UA_NS0ID_AGGREGATEFUNCTION_MINIMUM, UA_NS0ID_AGGREGATEFUNCTION_TIMEAVERAGE,
};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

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

[history]
sqlite_path = "history.sqlite3"
"#;

const POINTS_WITH_DEADBAND: &str = r#"[[objects]]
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
deadband = 1.0
"#;

const POINTS_WITH_READ_ROLES: &str = r#"[[objects]]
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
read_roles = ["operator"]

[history]
sqlite_path = "history.sqlite3"
"#;

fn unix_nanos(offset: Duration) -> Result<i128> {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .context("系统时间早于 UNIX_EPOCH")?;
    Ok(now.as_nanos().cast_signed() + offset.as_nanos().cast_signed())
}

#[tokio::test]
async fn history_read_returns_written_values() -> Result<()> {
    let port = free_port()?;
    let (endpoint, _server) = TestServer::start(port, POINTS)?;
    let client = wait_connectable(&endpoint).await?;
    let ns = resolve_namespace(&client, NAMESPACE_URI).await?;
    let temperature = ua::NodeId::string(ns, "Temperature");

    for value in ["31", "32", "33"] {
        write_typed_value(&client, &temperature, value).await?;
    }
    disconnect(client).await;

    let mut history_client = Client::new(&endpoint)?;
    let now = unix_nanos(Duration::ZERO)?;
    let start = ua::DateTime::try_from_unix_timestamp_nanos(now - 60_000_000_000)
        .context("构造 HistoryRead 起始时间失败")?;
    let end = ua::DateTime::try_from_unix_timestamp_nanos(now + 60_000_000_000)
        .context("构造 HistoryRead 结束时间失败")?;

    let values = read_raw_history(&mut history_client, &temperature, &start, &end, 0)?;
    let limited = read_raw_history(&mut history_client, &temperature, &start, &end, 2)?;
    // 高层客户端会自动跟随 continuation point，所以最终仍拿到全部 3 条。
    assert_eq!(limited.len(), 3, "客户端应跟随 continuation point 读完");

    let future_start = ua::DateTime::try_from_unix_timestamp_nanos(now + 3_600_000_000_000)
        .context("构造未来时间失败")?;
    let future_end = ua::DateTime::try_from_unix_timestamp_nanos(now + 7_200_000_000_000)
        .context("构造未来时间失败")?;
    let empty = read_raw_history(
        &mut history_client,
        &temperature,
        &future_start,
        &future_end,
        0,
    )?;
    assert!(empty.is_empty(), "时间范围外不应返回样本");
    history_client.disconnect();

    assert!(
        values.len() >= 3,
        "应至少读回 3 条外部写入，实际 {} 条",
        values.len()
    );
    let doubles: Vec<f64> = values
        .iter()
        .filter_map(|value| value.value())
        .filter_map(|variant| variant.to_scalar::<ua::Double>())
        .map(|value| value.value())
        .collect();
    assert!(
        doubles.ends_with(&[31.0, 32.0, 33.0]),
        "历史值顺序或内容不符: {doubles:?}"
    );
    assert!(
        values
            .iter()
            .all(|value| value.source_timestamp().is_some()),
        "HistoryRead 应返回 SourceTimestamp"
    );

    Ok(())
}

#[tokio::test]
async fn history_read_requires_point_read_role() -> Result<()> {
    let port = free_port()?;
    let (config, settings) = prepare_secure_config(
        port,
        &[
            ("operator", "secret", "operator"),
            ("viewer", "secret", "viewer"),
        ],
        POINTS_WITH_READ_ROLES,
    )?;
    let (endpoint, _server) = TestServer::start_from_config(port, config)?;
    let operator = wait_connectable_with(&endpoint, &settings[0]).await?;
    let ns = resolve_namespace(&operator, NAMESPACE_URI).await?;
    let temperature = ua::NodeId::string(ns, "Temperature");

    for value in ["41", "42", "43"] {
        write_typed_value(&operator, &temperature, value).await?;
    }
    disconnect(operator).await;

    let now = unix_nanos(Duration::ZERO)?;
    let start = ua::DateTime::try_from_unix_timestamp_nanos(now - 60_000_000_000)
        .context("构造 HistoryRead 起始时间失败")?;
    let end = ua::DateTime::try_from_unix_timestamp_nanos(now + 60_000_000_000)
        .context("构造 HistoryRead 结束时间失败")?;

    let mut operator_history = connect_sync(&endpoint, &settings[0])?;
    let values = read_raw_history(&mut operator_history, &temperature, &start, &end, 0)?;
    assert!(
        values.len() >= 3,
        "operator 应能读取历史，实际 {} 条",
        values.len()
    );
    operator_history.disconnect();

    let mut viewer_history = connect_sync(&endpoint, &settings[1])?;
    let error = read_raw_history(&mut viewer_history, &temperature, &start, &end, 0)
        .expect_err("viewer 没有 read_roles，应被拒绝");
    assert!(
        error.to_string().contains("BadUserAccessDenied"),
        "应返回 BadUserAccessDenied，实际: {error}"
    );
    viewer_history.disconnect();

    Ok(())
}

#[tokio::test]
async fn history_read_processed_average() -> Result<()> {
    let port = free_port()?;
    let (endpoint, _server) = TestServer::start(port, POINTS)?;
    let client = wait_connectable(&endpoint).await?;
    let ns = resolve_namespace(&client, NAMESPACE_URI).await?;
    let temperature = ua::NodeId::string(ns, "Temperature");

    for value in ["1", "2", "3", "4"] {
        write_typed_value(&client, &temperature, value).await?;
    }
    disconnect(client).await;

    let mut history_client = Client::new(&endpoint)?;
    let now = unix_nanos(Duration::ZERO)?;
    let start = ua::DateTime::try_from_unix_timestamp_nanos(now - 60_000_000_000)
        .context("构造 HistoryRead 起始时间失败")?;
    let end = ua::DateTime::try_from_unix_timestamp_nanos(now + 60_000_000_000)
        .context("构造 HistoryRead 结束时间失败")?;
    let values =
        read_processed_average_history(&mut history_client, &temperature, &start, &end, 120_000.0)?;
    history_client.disconnect();

    assert_eq!(values.len(), 1, "整个时间范围应聚合为一个桶");
    let value = values[0]
        .value()
        .and_then(|variant| variant.to_scalar::<ua::Double>())
        .map(|value| value.value())
        .context("聚合结果不是 Double")?;
    assert!(
        (value - 2.5).abs() < f64::EPSILON,
        "平均值应为 2.5，实际 {value}"
    );

    Ok(())
}

#[tokio::test]
async fn history_read_processed_aggregates() -> Result<()> {
    let port = free_port()?;
    let (endpoint, _server) = TestServer::start(port, POINTS)?;
    let client = wait_connectable(&endpoint).await?;
    let ns = resolve_namespace(&client, NAMESPACE_URI).await?;
    let temperature = ua::NodeId::string(ns, "Temperature");

    for value in ["1", "2", "3", "4"] {
        write_typed_value(&client, &temperature, value).await?;
    }
    disconnect(client).await;

    let mut history_client = Client::new(&endpoint)?;
    let now = unix_nanos(Duration::ZERO)?;
    let start = ua::DateTime::try_from_unix_timestamp_nanos(now - 60_000_000_000)
        .context("构造 HistoryRead 起始时间失败")?;
    let end = ua::DateTime::try_from_unix_timestamp_nanos(now + 60_000_000_000)
        .context("构造 HistoryRead 结束时间失败")?;
    let minimum = read_processed_history(
        &mut history_client,
        &temperature,
        &start,
        &end,
        120_000.0,
        UA_NS0ID_AGGREGATEFUNCTION_MINIMUM,
    )?;
    let maximum = read_processed_history(
        &mut history_client,
        &temperature,
        &start,
        &end,
        120_000.0,
        UA_NS0ID_AGGREGATEFUNCTION_MAXIMUM,
    )?;
    let count = read_processed_history(
        &mut history_client,
        &temperature,
        &start,
        &end,
        120_000.0,
        UA_NS0ID_AGGREGATEFUNCTION_COUNT,
    )?;
    let time_average = read_processed_history(
        &mut history_client,
        &temperature,
        &start,
        &end,
        120_000.0,
        UA_NS0ID_AGGREGATEFUNCTION_TIMEAVERAGE,
    )?;
    history_client.disconnect();

    let scalar = |values: &[ua::DataValue]| -> Result<f64> {
        assert_eq!(values.len(), 1);
        values[0]
            .value()
            .and_then(|variant| variant.to_scalar::<ua::Double>())
            .map(|value| value.value())
            .context("聚合结果不是 Double")
    };
    assert!((scalar(&minimum)? - 1.0).abs() < f64::EPSILON);
    assert!((scalar(&maximum)? - 4.0).abs() < f64::EPSILON);
    assert!((scalar(&count)? - 4.0).abs() < f64::EPSILON);
    let average = scalar(&time_average)?;
    assert!(
        (3.9..=4.0).contains(&average),
        "TimeAverage 应接近最后保持值 4.0，实际 {average}"
    );

    Ok(())
}

#[tokio::test]
async fn history_read_at_time_returns_nearest_value() -> Result<()> {
    let port = free_port()?;
    let (endpoint, _server) = TestServer::start(port, POINTS)?;
    let client = wait_connectable(&endpoint).await?;
    let ns = resolve_namespace(&client, NAMESPACE_URI).await?;
    let temperature = ua::NodeId::string(ns, "Temperature");

    for value in ["61", "62", "63"] {
        write_typed_value(&client, &temperature, value).await?;
    }
    disconnect(client).await;

    let mut history_client = Client::new(&endpoint)?;
    let now = unix_nanos(Duration::ZERO)?;
    let after_writes = ua::DateTime::try_from_unix_timestamp_nanos(now + 1_000_000_000)
        .context("构造 readAtTime 时间失败")?;
    let before_writes = ua::DateTime::try_from_unix_timestamp_nanos(now - 60_000_000_000)
        .context("构造 readAtTime 时间失败")?;
    let values = read_at_time_history(
        &mut history_client,
        &temperature,
        &[after_writes, before_writes],
    )?;
    history_client.disconnect();

    assert_eq!(values.len(), 2, "每个请求时间都应有一个结果");
    let latest = values[0]
        .value()
        .and_then(|variant| variant.to_scalar::<ua::Double>())
        .map(|value| value.value())
        .context("readAtTime 结果不是 Double")?;
    assert!((latest - 63.0).abs() < f64::EPSILON, "应返回最近样本 63");
    assert!(
        values[1].status().is_some_and(|status| !status.is_good()),
        "早于首条样本的时间应返回 BadNoData"
    );

    Ok(())
}

#[tokio::test]
async fn history_survives_graceful_restart() -> Result<()> {
    let port = free_port()?;
    let (endpoint, mut server) = TestServer::start(port, POINTS)?;
    let client = wait_connectable(&endpoint).await?;
    let ns = resolve_namespace(&client, NAMESPACE_URI).await?;
    let temperature = ua::NodeId::string(ns, "Temperature");

    for value in ["51", "52", "53"] {
        write_typed_value(&client, &temperature, value).await?;
    }
    disconnect(client).await;

    // SIGTERM 走正常收尾：HistoryWriter 排空队列后退出；重启从 SQLite 恢复。
    server.stop_gracefully()?;
    server.restart()?;
    let probe = wait_connectable(&endpoint).await?;
    disconnect(probe).await;

    let mut history_client = Client::new(&endpoint)?;
    let now = unix_nanos(Duration::ZERO)?;
    let start = ua::DateTime::try_from_unix_timestamp_nanos(now - 60_000_000_000)
        .context("构造 HistoryRead 起始时间失败")?;
    let end = ua::DateTime::try_from_unix_timestamp_nanos(now + 60_000_000_000)
        .context("构造 HistoryRead 结束时间失败")?;
    let values = read_raw_history(&mut history_client, &temperature, &start, &end, 0)?;
    history_client.disconnect();

    let doubles: Vec<f64> = values
        .iter()
        .filter_map(|value| value.value())
        .filter_map(|variant| variant.to_scalar::<ua::Double>())
        .map(|value| value.value())
        .collect();
    assert!(
        doubles.ends_with(&[51.0, 52.0, 53.0]),
        "重启后应从 SQLite 恢复最后写入: {doubles:?}"
    );

    Ok(())
}

#[tokio::test]
async fn history_deadband_skips_small_changes() -> Result<()> {
    let port = free_port()?;
    let (endpoint, _server) = TestServer::start(port, POINTS_WITH_DEADBAND)?;
    let client = wait_connectable(&endpoint).await?;
    let ns = resolve_namespace(&client, NAMESPACE_URI).await?;
    let temperature = ua::NodeId::string(ns, "Temperature");

    // 10 -> 10.5 的变化小于 1.0，应被死区跳过；11 - 10 == 1.0，不被跳过。
    for value in ["10", "10.5", "11"] {
        write_typed_value(&client, &temperature, value).await?;
    }
    disconnect(client).await;

    let mut history_client = Client::new(&endpoint)?;
    let now = unix_nanos(Duration::ZERO)?;
    let start = ua::DateTime::try_from_unix_timestamp_nanos(now - 60_000_000_000)
        .context("构造 HistoryRead 起始时间失败")?;
    let end = ua::DateTime::try_from_unix_timestamp_nanos(now + 60_000_000_000)
        .context("构造 HistoryRead 结束时间失败")?;
    let values = read_raw_history(&mut history_client, &temperature, &start, &end, 0)?;
    history_client.disconnect();

    let doubles: Vec<f64> = values
        .iter()
        .filter_map(|value| value.value())
        .filter_map(|variant| variant.to_scalar::<ua::Double>())
        .map(|value| value.value())
        .collect();
    assert!(doubles.contains(&10.0), "第一个值应记录: {doubles:?}");
    assert!(doubles.contains(&11.0), "达到死区的值应记录: {doubles:?}");
    assert!(
        !doubles.contains(&10.5),
        "死区内的 10.5 不应记录: {doubles:?}"
    );

    Ok(())
}

#[tokio::test]
async fn history_read_follows_continuation_points() -> Result<()> {
    let port = free_port()?;
    let (endpoint, _server) = TestServer::start(port, POINTS)?;
    let client = wait_connectable(&endpoint).await?;
    let ns = resolve_namespace(&client, NAMESPACE_URI).await?;
    let temperature = ua::NodeId::string(ns, "Temperature");

    // 超过单页上限 1000，客户端必须跟随服务端返回的 continuation point 读取下一页。
    for value in 0..1005 {
        write_typed_value(&client, &temperature, &value.to_string()).await?;
    }
    disconnect(client).await;

    let mut history_client = Client::new(&endpoint)?;
    let now = unix_nanos(Duration::ZERO)?;
    let start = ua::DateTime::try_from_unix_timestamp_nanos(now - 60_000_000_000)
        .context("构造 HistoryRead 起始时间失败")?;
    let end = ua::DateTime::try_from_unix_timestamp_nanos(now + 60_000_000_000)
        .context("构造 HistoryRead 结束时间失败")?;
    let values = read_raw_history(&mut history_client, &temperature, &start, &end, 500)?;
    history_client.disconnect();

    assert_eq!(values.len(), 1005, "应跟随 continuation point 读回全部样本");
    let doubles: Vec<f64> = values
        .iter()
        .filter_map(|value| value.value())
        .filter_map(|variant| variant.to_scalar::<ua::Double>())
        .map(|value| value.value())
        .collect();
    assert_eq!(doubles.first().copied(), Some(0.0));
    assert_eq!(doubles.last().copied(), Some(1004.0));

    Ok(())
}
