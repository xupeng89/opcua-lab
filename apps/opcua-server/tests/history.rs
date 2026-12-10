//! HistoryRead 端到端：外部写入进入历史，客户端 raw HistoryRead 能读回。
//!
//! 使用 SQLite 配置验证启动与优雅重启恢复链路；不覆盖聚合读取。

mod common;

use anyhow::{Context, Result};
use comm_opcua::client::{
    AggregateOptions, HistoryUpdateMode, ModifiedHistoryUpdateType, connect_sync,
    delete_raw_modified_history, read_at_time_history, read_at_time_history_with_bounds,
    read_modified_history, read_modified_history_entries, read_processed_average_history,
    read_processed_history, read_processed_history_with_options, read_raw_history,
    resolve_namespace, resolve_namespaces, update_history_data, write_typed_value,
};
use common::{
    TestServer, disconnect, free_port, prepare_secure_config, wait_connectable,
    wait_connectable_with,
};
use open62541::{Client, ua};
use open62541_sys::{
    UA_NS0ID_AGGREGATEFUNCTION_AVERAGE, UA_NS0ID_AGGREGATEFUNCTION_COUNT,
    UA_NS0ID_AGGREGATEFUNCTION_MAXIMUM, UA_NS0ID_AGGREGATEFUNCTION_MINIMUM,
    UA_NS0ID_AGGREGATEFUNCTION_TIMEAVERAGE,
};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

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

const MULTI_POINTS_WITH_HISTORY: &str = r#"[[objects]]
id = "LabProcess"
namespace = "urn:dtsp:opcua:lab"
browse_name = "Process"
display_name = "Lab Process"

[[objects]]
id = "DemoProcess"
namespace = "urn:dtsp:opcua:demo"
browse_name = "Process"
display_name = "Demo Process"

[[points]]
id = "LabTemperature"
namespace = "urn:dtsp:opcua:lab"
parent = "LabProcess"
browse_name = "Temperature"
display_name = "Lab Temperature"
data_type = "double"
initial_value = 11.0
access = "read_write"

[[points]]
id = "DemoTemperature"
namespace = "urn:dtsp:opcua:demo"
parent = "DemoProcess"
browse_name = "Temperature"
display_name = "Demo Temperature"
data_type = "double"
initial_value = 22.0
access = "read_write"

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
    assert!(
        values.iter().all(|value| {
            value
                .status()
                .is_some_and(|status| status.raw_code() & 0x0000_0403 == 0x0000_0400)
        }),
        "raw HistoryRead 应设置 DataValue/Raw 信息位"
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

/// T11：两个 ns 的点位写入后，历史库仍按全局 point_id 分别记录、分别读回。
#[tokio::test]
async fn multi_namespace_history_read_returns_values_from_both_namespaces() -> Result<()> {
    let port = free_port()?;
    let uris = ["urn:dtsp:opcua:lab", "urn:dtsp:opcua:demo"];
    let (endpoint, _server) =
        TestServer::start_with_namespaces(port, MULTI_POINTS_WITH_HISTORY, &uris)?;
    let client = wait_connectable(&endpoint).await?;
    let uri_owned: Vec<String> = uris.iter().map(|uri| (*uri).to_owned()).collect();
    let indices = resolve_namespaces(&client, &uri_owned).await?;
    let lab = ua::NodeId::string(indices[0], "LabTemperature");
    let demo = ua::NodeId::string(indices[1], "DemoTemperature");

    for value in ["31", "32"] {
        write_typed_value(&client, &lab, value).await?;
        write_typed_value(&client, &demo, &(value.parse::<i32>()? + 10).to_string()).await?;
    }
    disconnect(client).await;

    let mut history_client = Client::new(&endpoint)?;
    let now = unix_nanos(Duration::ZERO)?;
    let start = ua::DateTime::try_from_unix_timestamp_nanos(now - 60_000_000_000)
        .context("构造 HistoryRead 起始时间失败")?;
    let end = ua::DateTime::try_from_unix_timestamp_nanos(now + 60_000_000_000)
        .context("构造 HistoryRead 结束时间失败")?;
    let lab_values = read_raw_history(&mut history_client, &lab, &start, &end, 0)?;
    let demo_values = read_raw_history(&mut history_client, &demo, &start, &end, 0)?;
    history_client.disconnect();

    let doubles = |values: &[ua::DataValue]| -> Vec<f64> {
        values
            .iter()
            .filter_map(|value| value.value())
            .filter_map(|variant| variant.to_scalar::<ua::Double>())
            .map(|value| value.value())
            .collect()
    };
    assert!(
        doubles(&lab_values).ends_with(&[31.0, 32.0]),
        "lab ns 历史值不符: {:?}",
        doubles(&lab_values)
    );
    assert!(
        doubles(&demo_values).ends_with(&[41.0, 42.0]),
        "demo ns 历史值不符: {:?}",
        doubles(&demo_values)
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

    let inserted = ua::DataValue::new(ua::Variant::scalar(ua::Double::new(77.0)))
        .with_source_timestamp(&ua::DateTime::try_from_unix_timestamp_nanos(now)?);
    let statuses = update_history_data(
        &mut operator_history,
        &temperature,
        &[inserted],
        HistoryUpdateMode::Insert,
    )?;
    assert!(statuses[0].is_good(), "operator 应能写入历史");
    let entries =
        read_modified_history_entries(&mut operator_history, &temperature, &start, &end, 0)?;
    let inserted = entries
        .iter()
        .find(|entry| {
            entry
                .value
                .value()
                .and_then(|variant| variant.to_scalar::<ua::Double>())
                .is_some_and(|value| (value.value() - 77.0).abs() < f64::EPSILON)
        })
        .context("未找到 operator 插入的历史样本")?;
    assert_eq!(inserted.user_name, "operator");
    assert_eq!(inserted.update_type, ModifiedHistoryUpdateType::Insert);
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
    assert_eq!(
        minimum[0]
            .status()
            .map(|status| status.raw_code() & 0x0000_0403),
        Some(0x0000_0401),
        "聚合结果应设置 Calculated 信息位"
    );
    assert_eq!(count.len(), 1);
    let count = count[0]
        .value()
        .and_then(|variant| variant.to_scalar::<ua::UInt32>())
        .map(|value| value.value())
        .context("Count 聚合结果不是 UInt32")?;
    assert_eq!(count, 4);
    let average = scalar(&time_average)?;
    assert!(
        (3.9..=4.0).contains(&average),
        "TimeAverage 应接近最后保持值 4.0，实际 {average}"
    );

    Ok(())
}

#[tokio::test]
async fn history_read_processed_honors_aggregate_config() -> Result<()> {
    let port = free_port()?;
    let (endpoint, _server) = TestServer::start(port, POINTS)?;
    let client = wait_connectable(&endpoint).await?;
    let ns = resolve_namespace(&client, NAMESPACE_URI).await?;
    let temperature = ua::NodeId::string(ns, "Temperature");
    disconnect(client).await;
    let mut history_client = Client::new(&endpoint)?;

    let now = unix_nanos(Duration::ZERO)?;
    let at = |offset_secs: i128| {
        ua::DateTime::try_from_unix_timestamp_nanos(now + offset_secs * 1_000_000_000)
            .context("构造聚合配置样本时间失败")
    };
    let good_one = ua::DataValue::new(ua::Variant::scalar(ua::Double::new(1.0)))
        .with_source_timestamp(&at(-3)?);
    let bad = ua::DataValue::new(ua::Variant::scalar(ua::Double::new(10.0)))
        .with_source_timestamp(&at(-2)?)
        .with_status(&ua::StatusCode::BAD);
    let good_three = ua::DataValue::new(ua::Variant::scalar(ua::Double::new(3.0)))
        .with_source_timestamp(&at(-1)?);
    let statuses = update_history_data(
        &mut history_client,
        &temperature,
        &[good_one, bad, good_three],
        HistoryUpdateMode::Insert,
    )?;
    assert!(
        statuses.iter().all(|status| status.is_good()),
        "插入聚合配置样本失败: {statuses:?}"
    );

    let start = at(-4)?;
    let end = at(1)?;
    let mut read = |options| {
        read_processed_history_with_options(
            &mut history_client,
            &temperature,
            &start,
            &end,
            10_000.0,
            UA_NS0ID_AGGREGATEFUNCTION_AVERAGE,
            options,
        )
    };
    let default = read(AggregateOptions::default())?;
    let bad = read(AggregateOptions {
        percent_data_bad: 20,
        ..AggregateOptions::default()
    })?;
    let not_bad = read(AggregateOptions {
        percent_data_bad: 30,
        percent_data_good: 50,
        ..AggregateOptions::default()
    })?;
    let good = read(AggregateOptions {
        percent_data_good: 50,
        ..AggregateOptions::default()
    })?;
    history_client.disconnect();

    let value = |values: &[ua::DataValue]| -> Result<f64> {
        assert_eq!(values.len(), 1, "应返回一个聚合桶");
        values[0]
            .value()
            .and_then(|variant| variant.to_scalar::<ua::Double>())
            .map(|value| value.value())
            .context("聚合配置结果不是 Double")
    };
    assert_eq!(value(&default)?, 2.0, "Bad 样本不应参与 Average");
    assert!(
        default[0]
            .status()
            .is_some_and(|status| status.is_uncertain()),
        "默认阈值下 2/3 Good 应为 Uncertain"
    );
    assert!(
        bad[0].status().is_some_and(|status| status.is_bad()),
        "Bad 时长占 1s/4s=25%，PercentDataBad=20 时应为 Bad"
    );
    assert!(
        not_bad[0].status().is_some_and(|status| status.is_good()),
        "Bad 样本数为 1/3，但时长仅 25%；PercentDataBad=30 时应按时间判为 Good"
    );
    assert!(
        good[0].status().is_some_and(|status| status.is_good()),
        "PercentDataGood=50 时应为 Good"
    );

    Ok(())
}

#[tokio::test]
async fn history_read_processed_honors_sloped_extrapolation() -> Result<()> {
    let port = free_port()?;
    let (endpoint, _server) = TestServer::start(port, POINTS)?;
    let client = wait_connectable(&endpoint).await?;
    let ns = resolve_namespace(&client, NAMESPACE_URI).await?;
    let temperature = ua::NodeId::string(ns, "Temperature");
    disconnect(client).await;
    let mut history_client = Client::new(&endpoint)?;

    let now = unix_nanos(Duration::ZERO)?;
    let at = |offset_secs: i128| {
        ua::DateTime::try_from_unix_timestamp_nanos(now + offset_secs * 1_000_000_000)
            .context("构造斜率外推样本时间失败")
    };
    let statuses = update_history_data(
        &mut history_client,
        &temperature,
        &[
            ua::DataValue::new(ua::Variant::scalar(ua::Double::new(1.0)))
                .with_source_timestamp(&at(-3)?),
            ua::DataValue::new(ua::Variant::scalar(ua::Double::new(2.0)))
                .with_source_timestamp(&at(-2)?),
        ],
        HistoryUpdateMode::Insert,
    )?;
    assert!(
        statuses.iter().all(|status| status.is_good()),
        "插入斜率外推样本失败: {statuses:?}"
    );

    let start = at(-4)?;
    let end = at(0)?;
    let mut read = |options| {
        read_processed_history_with_options(
            &mut history_client,
            &temperature,
            &start,
            &end,
            10_000.0,
            UA_NS0ID_AGGREGATEFUNCTION_TIMEAVERAGE,
            options,
        )
    };
    let stepped = read(AggregateOptions::default())?;
    let sloped = read(AggregateOptions {
        use_sloped_extrapolation: true,
        ..AggregateOptions::default()
    })?;
    history_client.disconnect();

    let value = |values: &[ua::DataValue]| -> Result<f64> {
        assert_eq!(values.len(), 1, "应返回一个 TimeAverage 桶");
        values[0]
            .value()
            .and_then(|variant| variant.to_scalar::<ua::Double>())
            .map(|value| value.value())
            .context("TimeAverage 结果不是 Double")
    };
    assert!(
        (value(&stepped)? - 5.0 / 3.0).abs() < 1e-9,
        "stepped 外推结果不正确"
    );
    assert!(
        (value(&sloped)? - 7.0 / 3.0).abs() < 1e-9,
        "sloped 外推结果不正确"
    );

    Ok(())
}

#[tokio::test]
async fn history_read_processed_follows_continuation_points() -> Result<()> {
    let port = free_port()?;
    let (endpoint, _server) = TestServer::start(port, POINTS)?;
    let client = wait_connectable(&endpoint).await?;
    let ns = resolve_namespace(&client, NAMESPACE_URI).await?;
    let temperature = ua::NodeId::string(ns, "Temperature");

    write_typed_value(&client, &temperature, "25").await?;
    disconnect(client).await;

    let mut history_client = Client::new(&endpoint)?;
    let now = unix_nanos(Duration::ZERO)?;
    let start = ua::DateTime::try_from_unix_timestamp_nanos(now - 500_000_000)
        .context("构造聚合分页起始时间失败")?;
    let end = ua::DateTime::try_from_unix_timestamp_nanos(now + 2_000_000_000)
        .context("构造聚合分页结束时间失败")?;
    // 1 ms 桶从样本时刻一直保持到结束，足以触发两页以上 continuation point。
    let values = read_processed_history(
        &mut history_client,
        &temperature,
        &start,
        &end,
        1.0,
        UA_NS0ID_AGGREGATEFUNCTION_TIMEAVERAGE,
    )?;
    history_client.disconnect();

    assert!(
        values.len() > 1000,
        "聚合读取应跟随 continuation point，实际只有 {} 个桶",
        values.len()
    );
    for value in &values {
        let value = value
            .value()
            .and_then(|variant| variant.to_scalar::<ua::Double>())
            .map(|value| value.value())
            .context("聚合分页结果不是 Double")?;
        assert!((value - 25.0).abs() < f64::EPSILON);
    }

    Ok(())
}

#[tokio::test]
async fn history_read_at_time_follows_continuation_points() -> Result<()> {
    let port = free_port()?;
    let (endpoint, _server) = TestServer::start(port, POINTS)?;
    let client = wait_connectable(&endpoint).await?;
    let ns = resolve_namespace(&client, NAMESPACE_URI).await?;
    let temperature = ua::NodeId::string(ns, "Temperature");

    write_typed_value(&client, &temperature, "77").await?;
    disconnect(client).await;

    let now = unix_nanos(Duration::ZERO)?;
    let times = (0..1005)
        .map(|index| {
            ua::DateTime::try_from_unix_timestamp_nanos(now + i128::from(index as i64) * 1_000_000)
                .context("构造 readAtTime 请求时间失败")
        })
        .collect::<Result<Vec<_>>>()?;

    let mut history_client = Client::new(&endpoint)?;
    let values = read_at_time_history(&mut history_client, &temperature, &times)?;
    history_client.disconnect();

    assert_eq!(
        values.len(),
        times.len(),
        "readAtTime 应跟随分页返回全部时间点"
    );
    for value in &values {
        let value = value
            .value()
            .and_then(|variant| variant.to_scalar::<ua::Double>())
            .map(|value| value.value())
            .context("readAtTime 分页结果不是 Double")?;
        assert!((value - 77.0).abs() < f64::EPSILON);
    }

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
    assert_eq!(
        values[0]
            .status()
            .map(|status| status.raw_code() & 0x0000_0403),
        Some(0x0000_0402),
        "非精确时刻应设置 Interpolated 信息位"
    );
    assert!(
        values[1].status().is_some_and(|status| !status.is_good()),
        "早于首条样本的时间应返回 BadNoData"
    );

    Ok(())
}

#[tokio::test]
async fn history_read_at_time_interpolates_and_honors_simple_bounds() -> Result<()> {
    let port = free_port()?;
    let (endpoint, _server) = TestServer::start(port, POINTS)?;
    let client = wait_connectable(&endpoint).await?;
    let ns = resolve_namespace(&client, NAMESPACE_URI).await?;
    let temperature = ua::NodeId::string(ns, "Temperature");
    disconnect(client).await;
    let mut history_client = Client::new(&endpoint)?;

    let now = unix_nanos(Duration::ZERO)?;
    let first_ns = now - 10_000_000_000;
    let first_time = ua::DateTime::try_from_unix_timestamp_nanos(first_ns)
        .context("构造 readAtTime 首样本时间失败")?;
    let second_time = ua::DateTime::try_from_unix_timestamp_nanos(now)
        .context("构造 readAtTime 次样本时间失败")?;
    let first = ua::DataValue::new(ua::Variant::scalar(ua::Double::new(10.0)))
        .with_source_timestamp(&first_time);
    let second = ua::DataValue::new(ua::Variant::scalar(ua::Double::new(20.0)))
        .with_source_timestamp(&second_time);
    let statuses = update_history_data(
        &mut history_client,
        &temperature,
        &[first, second],
        HistoryUpdateMode::Insert,
    )?;
    assert!(
        statuses.iter().all(|status| status.is_good()),
        "插入 readAtTime 样本失败: {statuses:?}"
    );

    let middle = ua::DateTime::try_from_unix_timestamp_nanos(first_ns + 5_000_000_000)
        .context("构造 readAtTime 中间时间失败")?;
    let interpolated = read_at_time_history_with_bounds(
        &mut history_client,
        &temperature,
        std::slice::from_ref(&middle),
        false,
    )?;
    let simple =
        read_at_time_history_with_bounds(&mut history_client, &temperature, &[middle], true)?;
    let exact = read_at_time_history(
        &mut history_client,
        &temperature,
        std::slice::from_ref(&second_time),
    )?;
    history_client.disconnect();

    let scalar = |value: &ua::DataValue| -> Result<f64> {
        value
            .value()
            .and_then(|variant| variant.to_scalar::<ua::Double>())
            .map(|value| value.value())
            .context("readAtTime 结果不是 Double")
    };
    assert_eq!(interpolated.len(), 1);
    assert_eq!(simple.len(), 1);
    assert_eq!(exact.len(), 1);
    assert!((scalar(&interpolated[0])? - 15.0).abs() < f64::EPSILON);
    assert!((scalar(&simple[0])? - 10.0).abs() < f64::EPSILON);
    assert!((scalar(&exact[0])? - 20.0).abs() < f64::EPSILON);
    assert_eq!(
        interpolated[0]
            .status()
            .map(|status| status.raw_code() & 0x0000_0403),
        Some(0x0000_0402)
    );
    assert_eq!(
        simple[0]
            .status()
            .map(|status| status.raw_code() & 0x0000_0403),
        Some(0x0000_0402)
    );
    assert_eq!(
        exact[0]
            .status()
            .map(|status| status.raw_code() & 0x0000_0403),
        Some(0x0000_0400)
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
async fn history_update_survives_restart() -> Result<()> {
    let port = free_port()?;
    let (endpoint, mut server) = TestServer::start(port, POINTS)?;
    let client = wait_connectable(&endpoint).await?;
    let ns = resolve_namespace(&client, NAMESPACE_URI).await?;
    let temperature = ua::NodeId::string(ns, "Temperature");

    for value in ["71", "72", "73"] {
        write_typed_value(&client, &temperature, value).await?;
    }
    disconnect(client).await;

    let now = unix_nanos(Duration::ZERO)?;
    let start = ua::DateTime::try_from_unix_timestamp_nanos(now - 60_000_000_000)
        .context("构造 HistoryUpdate 起始时间失败")?;
    let end = ua::DateTime::try_from_unix_timestamp_nanos(now + 60_000_000_000)
        .context("构造 HistoryUpdate 结束时间失败")?;

    let mut history_client = Client::new(&endpoint)?;
    let before = read_raw_history(&mut history_client, &temperature, &start, &end, 0)?;
    let last_timestamp = before
        .last()
        .and_then(|value| value.source_timestamp())
        .cloned()
        .context("读取待替换样本的源时间失败")?;
    let replacement = ua::DataValue::new(ua::Variant::scalar(ua::Double::new(88.0)))
        .with_source_timestamp(&last_timestamp);
    let statuses = update_history_data(
        &mut history_client,
        &temperature,
        &[replacement],
        HistoryUpdateMode::Replace,
    )?;
    assert!(statuses.iter().all(ua::StatusCode::is_good));

    let inserted_at = ua::DateTime::try_from_unix_timestamp_nanos(now + 1_000_000_000)
        .context("构造 HistoryUpdate 插入时间失败")?;
    let inserted = ua::DataValue::new(ua::Variant::scalar(ua::Double::new(99.0)))
        .with_source_timestamp(&inserted_at);
    let statuses = update_history_data(
        &mut history_client,
        &temperature,
        &[inserted],
        HistoryUpdateMode::Insert,
    )?;
    assert!(statuses.iter().all(ua::StatusCode::is_good));
    history_client.disconnect();

    server.stop_gracefully()?;
    server.restart()?;
    let probe = wait_connectable(&endpoint).await?;
    disconnect(probe).await;

    let mut history_client = Client::new(&endpoint)?;
    let entries =
        read_modified_history_entries(&mut history_client, &temperature, &start, &end, 0)?;
    let replaced = entries
        .iter()
        .find(|entry| {
            entry
                .value
                .value()
                .and_then(|variant| variant.to_scalar::<ua::Double>())
                .is_some_and(|value| (value.value() - 88.0).abs() < f64::EPSILON)
        })
        .context("重启后未找到 Replace 样本")?;
    assert_eq!(replaced.update_type, ModifiedHistoryUpdateType::Replace);
    assert!(replaced.modification_time_ns > 0);

    let values = read_raw_history(&mut history_client, &temperature, &start, &end, 0)?;
    let doubles: Vec<f64> = values
        .iter()
        .filter_map(|value| value.value())
        .filter_map(|variant| variant.to_scalar::<ua::Double>())
        .map(|value| value.value())
        .collect();
    assert_eq!(doubles, vec![71.0, 72.0, 88.0, 99.0]);

    let status =
        delete_raw_modified_history(&mut history_client, &temperature, &start, &end, true)?;
    assert!(status.is_good(), "删除 modified 历史应成功: {status:?}");
    let modified = read_modified_history(&mut history_client, &temperature, &start, &end, 0)?;
    assert!(modified.is_empty(), "删除 modified 后不应再读到修改记录");
    history_client.disconnect();

    server.stop_gracefully()?;
    server.restart()?;
    let probe = wait_connectable(&endpoint).await?;
    disconnect(probe).await;

    let mut history_client = Client::new(&endpoint)?;
    let values = read_raw_history(&mut history_client, &temperature, &start, &end, 0)?;
    assert_eq!(values.len(), 4, "删除 modified 后 raw 样本应保留");
    let modified = read_modified_history(&mut history_client, &temperature, &start, &end, 0)?;
    assert!(modified.is_empty(), "删除 modified 后重启不应恢复修改记录");

    let status =
        delete_raw_modified_history(&mut history_client, &temperature, &start, &end, false)?;
    assert!(status.is_good());
    history_client.disconnect();

    server.stop_gracefully()?;
    server.restart()?;
    let probe = wait_connectable(&endpoint).await?;
    disconnect(probe).await;

    let mut history_client = Client::new(&endpoint)?;
    let values = read_raw_history(&mut history_client, &temperature, &start, &end, 0)?;
    assert!(values.is_empty(), "删除后的历史不应在重启后恢复");
    history_client.disconnect();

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
async fn history_update_insert_and_delete_round_trip() -> Result<()> {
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
    let start = ua::DateTime::try_from_unix_timestamp_nanos(now - 60_000_000_000)
        .context("构造 HistoryUpdate 起始时间失败")?;
    let end = ua::DateTime::try_from_unix_timestamp_nanos(now + 60_000_000_000)
        .context("构造 HistoryUpdate 结束时间失败")?;
    let before = read_raw_history(&mut history_client, &temperature, &start, &end, 0)?;
    assert_eq!(before.len(), 3);
    let last_timestamp = before
        .last()
        .and_then(|value| value.source_timestamp())
        .cloned()
        .context("读取待替换样本的源时间失败")?;
    let replacement = ua::DataValue::new(ua::Variant::scalar(ua::Double::new(88.0)))
        .with_source_timestamp(&last_timestamp);
    let statuses = update_history_data(
        &mut history_client,
        &temperature,
        &[replacement],
        HistoryUpdateMode::Replace,
    )?;
    assert_eq!(statuses.len(), 1);
    assert!(
        statuses[0].is_good(),
        "HistoryUpdate Replace 应成功: {:?}",
        statuses[0]
    );
    let replaced = read_raw_history(&mut history_client, &temperature, &start, &end, 0)?;
    assert_eq!(replaced.len(), 3, "Replace 不应增加样本数");
    let replaced_value = replaced
        .last()
        .and_then(|value| value.value())
        .and_then(|variant| variant.to_scalar::<ua::Double>())
        .map(|value| value.value());
    assert_eq!(replaced_value, Some(88.0));

    let inserted_at = ua::DateTime::try_from_unix_timestamp_nanos(now + 1_000_000_000)
        .context("构造 HistoryUpdate 插入时间失败")?;
    let inserted = ua::DataValue::new(ua::Variant::scalar(ua::Double::new(99.0)))
        .with_source_timestamp(&inserted_at);
    let statuses = update_history_data(
        &mut history_client,
        &temperature,
        &[inserted],
        HistoryUpdateMode::Insert,
    )?;
    assert_eq!(statuses.len(), 1);
    assert!(
        statuses[0].is_good(),
        "HistoryUpdate Insert 应成功: {:?}",
        statuses[0]
    );

    let values = read_raw_history(&mut history_client, &temperature, &start, &end, 0)?;
    assert_eq!(values.len(), 4, "HistoryUpdate 插入后应有 4 条历史");

    let status =
        delete_raw_modified_history(&mut history_client, &temperature, &start, &end, true)?;
    assert!(status.is_good(), "删除 modified 历史应成功: {status:?}");
    let values = read_raw_history(&mut history_client, &temperature, &start, &end, 0)?;
    assert_eq!(values.len(), 4, "删除 modified 不应误删 raw 样本");
    let modified = read_modified_history(&mut history_client, &temperature, &start, &end, 0)?;
    assert!(modified.is_empty(), "删除 modified 后不应再读到修改记录");

    let status =
        delete_raw_modified_history(&mut history_client, &temperature, &start, &end, false)?;
    assert!(status.is_good(), "HistoryUpdate 删除应成功: {status:?}");
    let values = read_raw_history(&mut history_client, &temperature, &start, &end, 0)?;
    assert!(values.is_empty(), "删除历史后不应再读到样本");
    history_client.disconnect();

    Ok(())
}

#[tokio::test]
async fn history_read_modified_returns_inserted_samples() -> Result<()> {
    let port = free_port()?;
    let (endpoint, _server) = TestServer::start(port, POINTS)?;
    let client = wait_connectable(&endpoint).await?;
    let ns = resolve_namespace(&client, NAMESPACE_URI).await?;
    let temperature = ua::NodeId::string(ns, "Temperature");

    for value in ["41", "42", "43"] {
        write_typed_value(&client, &temperature, value).await?;
    }
    disconnect(client).await;

    let mut history_client = Client::new(&endpoint)?;
    let now = unix_nanos(Duration::ZERO)?;
    let start = ua::DateTime::try_from_unix_timestamp_nanos(now - 60_000_000_000)
        .context("构造修改历史起始时间失败")?;
    let end = ua::DateTime::try_from_unix_timestamp_nanos(now + 60_000_000_000)
        .context("构造修改历史结束时间失败")?;

    let values = read_modified_history(&mut history_client, &temperature, &start, &end, 2)?;
    assert_eq!(values.len(), 3, "readModified 应跟随分页返回全部插入样本");
    let doubles: Vec<f64> = values
        .iter()
        .filter_map(|value| value.value())
        .filter_map(|variant| variant.to_scalar::<ua::Double>())
        .map(|value| value.value())
        .collect();
    assert_eq!(doubles, vec![41.0, 42.0, 43.0]);
    history_client.disconnect();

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

/// 并发 HistoryRead 与外部写入：验证服务线程回调只做短锁查询，读写不互相饿死。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn history_concurrent_reads_and_writes() -> Result<()> {
    let port = free_port()?;
    let (endpoint, _server) = TestServer::start(port, POINTS)?;
    let client = wait_connectable(&endpoint).await?;
    let ns = resolve_namespace(&client, NAMESPACE_URI).await?;
    let temperature = ua::NodeId::string(ns, "Temperature");

    for value in 0..50 {
        write_typed_value(&client, &temperature, &value.to_string()).await?;
    }

    let now = unix_nanos(Duration::ZERO)?;
    let start_ns = now - 300_000_000_000;
    let end_ns = now + 60_000_000_000;
    let (sender, receiver) = std::sync::mpsc::channel();

    for reader in 0..3 {
        let endpoint = endpoint.clone();
        let sender = sender.clone();
        std::thread::spawn(move || {
            let result = (|| -> Result<Vec<Duration>> {
                let mut client = Client::new(&endpoint)?;
                let node = ua::NodeId::string(ns, "Temperature");
                let start = ua::DateTime::try_from_unix_timestamp_nanos(start_ns)
                    .context("构造并发读取起始时间失败")?;
                let end = ua::DateTime::try_from_unix_timestamp_nanos(end_ns)
                    .context("构造并发读取结束时间失败")?;
                let mut durations = Vec::with_capacity(25);
                for _ in 0..25 {
                    let begin = Instant::now();
                    let values = read_raw_history(&mut client, &node, &start, &end, 0)?;
                    durations.push(begin.elapsed());
                    anyhow::ensure!(!values.is_empty(), "并发读取返回空结果");
                }
                client.disconnect();
                Ok(durations)
            })();
            let _ = sender.send((reader, result));
        });
    }

    // 读取线程运行期间持续写入，覆盖服务线程回调与数据源写入的锁竞争。
    for value in 50..150 {
        write_typed_value(&client, &temperature, &value.to_string()).await?;
        tokio::time::sleep(Duration::from_millis(2)).await;
    }
    disconnect(client).await;

    let mut durations = Vec::new();
    for _ in 0..3 {
        let (reader, result) = receiver
            .recv_timeout(Duration::from_secs(30))
            .context("并发读取线程超时")?;
        let mut values = result.with_context(|| format!("读取线程 {reader} 失败"))?;
        durations.append(&mut values);
    }
    assert_eq!(durations.len(), 75);
    durations.sort();
    let p99 = durations[durations.len() * 99 / 100];
    let max = durations[durations.len() - 1];
    assert!(
        p99 < Duration::from_secs(2),
        "并发 HistoryRead p99 过高: {p99:?}"
    );
    assert!(
        max < Duration::from_secs(5),
        "并发 HistoryRead 最大值过高: {max:?}"
    );

    Ok(())
}

/// 停服时仍有 HistoryRead 在途：验证 `clear` 不会被回调持锁拖住。
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn history_graceful_stop_during_reads() -> Result<()> {
    let port = free_port()?;
    let (endpoint, mut server) = TestServer::start(port, POINTS)?;
    let client = wait_connectable(&endpoint).await?;
    let ns = resolve_namespace(&client, NAMESPACE_URI).await?;
    let temperature = ua::NodeId::string(ns, "Temperature");

    for value in 0..100 {
        write_typed_value(&client, &temperature, &value.to_string()).await?;
    }
    disconnect(client).await;

    let now = unix_nanos(Duration::ZERO)?;
    let (started_sender, started_receiver) = std::sync::mpsc::channel();
    let (sender, receiver) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let result = (|| -> Result<usize> {
            let mut client = Client::new(&endpoint)?;
            let node = ua::NodeId::string(ns, "Temperature");
            let start = ua::DateTime::try_from_unix_timestamp_nanos(now - 300_000_000_000)
                .context("构造停服读取起始时间失败")?;
            let end = ua::DateTime::try_from_unix_timestamp_nanos(now + 60_000_000_000)
                .context("构造停服读取结束时间失败")?;
            let _ = started_sender.send(());
            let mut reads = 0usize;
            for _ in 0..500 {
                match read_raw_history(&mut client, &node, &start, &end, 0) {
                    Ok(_) => reads += 1,
                    Err(_) => break,
                }
            }
            client.disconnect();
            Ok(reads)
        })();
        let _ = sender.send(result);
    });

    started_receiver
        .recv_timeout(Duration::from_secs(10))
        .context("读取线程未能启动")?;
    // 留出在途读取的窗口，再走 SIGTERM 正常收尾。
    tokio::time::sleep(Duration::from_millis(100)).await;
    server.stop_gracefully()?;

    let reads = receiver
        .recv_timeout(Duration::from_secs(10))
        .context("停服后读取线程未退出")??;
    assert!(reads > 0, "停服前没有完成任何读取");

    Ok(())
}
