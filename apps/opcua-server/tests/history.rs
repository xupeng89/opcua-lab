//! HistoryRead 端到端：外部写入进入历史，客户端 raw HistoryRead 能读回。
//!
//! 使用 SQLite 配置验证启动链路；不覆盖重启恢复和聚合读取。

mod common;

use anyhow::{Context, Result};
use comm_opcua::client_api::{
    connect_sync, read_raw_history, resolve_namespace, write_typed_value,
};
use common::{
    TestServer, disconnect, free_port, prepare_secure_config, wait_connectable,
    wait_connectable_with,
};
use open62541::{Client, ua};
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
