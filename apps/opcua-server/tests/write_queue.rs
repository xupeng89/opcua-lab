//! 客户端写入队列：预解析后的写入能通过队列补发到真实 Server。

mod common;

use anyhow::{Context, Result};
use comm_opcua::client::{
    NamespaceScope, QueuedWrite, ReplayPolicy, ServerIdentity, WriteFailureKind, WriteQueue,
    WriteQueueOutcome, WriteQueueState, WriteTarget, browse_objects, browse_objects_scoped,
    classify_write_error, flush_one, prepare_typed_write, read_typed_value, resolve_namespaces,
    write_prepared,
};
use common::{
    TempConfig, free_port, server_toml, server_toml_with_namespaces, spawn_server, wait_connectable,
};
use open62541::{AsyncClient, ua};
use std::time::{Duration, SystemTime};

const LAB_URI: &str = "urn:dtsp:opcua:lab";
const DEMO_URI: &str = "urn:dtsp:opcua:demo";
const APPLICATION_URI: &str = "urn:dtsp:opcua:server";

const POINTS: &str = r#"[[objects]]
id = "Process"
browse_name = "Process"
display_name = "Queue Process"

[[points]]
id = "Temperature"
parent = "Process"
browse_name = "Temperature"
display_name = "Temperature"
data_type = "double"
initial_value = 25.0
access = "read_write"
"#;

const MULTI_NAMESPACE_POINTS: &str = r#"[[objects]]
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
"#;

const POINTS_WITHOUT_TEMPERATURE: &str = r#"[[objects]]
id = "Process"
browse_name = "Process"
display_name = "Queue Process"

[[points]]
id = "Pressure"
parent = "Process"
browse_name = "Pressure"
display_name = "Pressure"
data_type = "double"
initial_value = 10.0
access = "read_write"
"#;

const POINTS_STRING_TEMPERATURE: &str = r#"[[objects]]
id = "Process"
browse_name = "Process"
display_name = "Queue Process"

[[points]]
id = "Temperature"
parent = "Process"
browse_name = "Temperature"
display_name = "Temperature"
data_type = "string"
initial_value = "initial"
access = "read_write"
"#;

const POINTS_READ_ONLY_TEMPERATURE: &str = r#"[[objects]]
id = "Process"
browse_name = "Process"
display_name = "Queue Process"

[[points]]
id = "Temperature"
parent = "Process"
browse_name = "Temperature"
display_name = "Temperature"
data_type = "double"
initial_value = 25.0
access = "read_only"
"#;

async fn scope_for(client: &AsyncClient, uris: &[&str]) -> Result<NamespaceScope> {
    let uris = uris.iter().map(|uri| (*uri).to_owned()).collect::<Vec<_>>();
    let indices = resolve_namespaces(client, &uris).await?;
    NamespaceScope::new(&uris, &indices, &Default::default())
}

fn queue_write(
    queue: &mut WriteQueue,
    label: &str,
    prepared: comm_opcua::client::PreparedWrite,
    target: WriteTarget,
    server: &ServerIdentity,
) {
    assert!(
        queue.push(
            QueuedWrite::new(
                label,
                prepared,
                target,
                server.clone(),
                "disconnected",
                SystemTime::now(),
            )
            .with_replay_policy(ReplayPolicy::Idempotent)
        ),
        "队列未满时应入队"
    );
}

async fn stop_server(server: &mut std::process::Child) {
    let _ = server.kill();
    let _ = server.wait();
}

#[tokio::test]
async fn queued_write_is_replayed_through_real_server() -> Result<()> {
    let port = free_port()?;
    let endpoint = format!("opc.tcp://127.0.0.1:{port}");
    let config = TempConfig::write(port, &server_toml(port), POINTS)?;
    let mut server = spawn_server(config.dir())?;
    let client = wait_connectable(&endpoint).await?;
    let scope = scope_for(&client, &[LAB_URI]).await?;
    let ns = scope.primary_index();

    let discovered = browse_objects(&client, ns).await?;
    let temperature = discovered
        .get("Process.Temperature")
        .context("未发现 Temperature")?;
    let prepared = prepare_typed_write(&client, temperature, "42").await?;
    let target =
        WriteTarget::from_node_id(temperature, LAB_URI, Some("Process.Temperature".into()))?;
    let server_identity = ServerIdentity::new(endpoint.clone(), None);

    let mut queue = WriteQueue::new(4);
    queue_write(
        &mut queue,
        "Temperature = 42",
        prepared,
        target,
        &server_identity,
    );
    assert!(!queue.is_empty());

    let outcome = flush_one(
        &client,
        &mut queue,
        &server_identity,
        &scope,
        Duration::from_secs(2),
    )
    .await
    .context("队列非空时应返回补发结果")?;
    assert!(matches!(outcome, WriteQueueOutcome::Wrote { .. }));
    assert!(queue.is_empty(), "成功后应出队");
    let value: f64 = read_typed_value(&client, temperature).await?.parse()?;
    assert_eq!(value, 42.0);

    stop_server(&mut server).await;
    Ok(())
}

#[tokio::test]
async fn disconnected_write_is_retryable_and_stays_queued() -> Result<()> {
    let port = free_port()?;
    let endpoint = format!("opc.tcp://127.0.0.1:{port}");
    let config = TempConfig::write(port, &server_toml(port), POINTS)?;
    let mut server = spawn_server(config.dir())?;
    let client = wait_connectable(&endpoint).await?;
    let scope = scope_for(&client, &[LAB_URI]).await?;
    let ns = scope.primary_index();

    let discovered = browse_objects(&client, ns).await?;
    let temperature = discovered
        .get("Process.Temperature")
        .context("未发现 Temperature")?;
    let prepared = prepare_typed_write(&client, temperature, "43").await?;

    let target =
        WriteTarget::from_node_id(temperature, LAB_URI, Some("Process.Temperature".into()))?;
    let server_identity = ServerIdentity::new(endpoint.clone(), None);

    stop_server(&mut server).await;
    tokio::time::sleep(Duration::from_millis(500)).await;

    let error = write_prepared(&client, &prepared)
        .await
        .expect_err("服务端已停止，写入应失败");
    assert_eq!(
        classify_write_error(&error),
        WriteFailureKind::Retryable,
        "断线后的 BadServerNotConnected 必须可安全重放"
    );

    let mut queue = WriteQueue::new(4);
    queue_write(
        &mut queue,
        "Temperature = 43",
        prepared,
        target,
        &server_identity,
    );
    let outcome = flush_one(
        &client,
        &mut queue,
        &server_identity,
        &scope,
        Duration::from_secs(2),
    )
    .await
    .context("队列非空时应返回补发结果")?;
    assert!(matches!(outcome, WriteQueueOutcome::Blocked { .. }));
    assert_eq!(queue.len(), 1, "可重放的失败应保留在队列中");
    Ok(())
}

#[tokio::test]
async fn queued_write_for_other_server_is_not_sent() -> Result<()> {
    let port = free_port()?;
    let endpoint = format!("opc.tcp://127.0.0.1:{port}");
    let config = TempConfig::write(port, &server_toml(port), POINTS)?;
    let mut server = spawn_server(config.dir())?;
    let client = wait_connectable(&endpoint).await?;
    let scope = scope_for(&client, &[LAB_URI]).await?;
    let ns = scope.primary_index();

    let discovered = browse_objects(&client, ns).await?;
    let temperature = discovered
        .get("Process.Temperature")
        .context("未发现 Temperature")?;
    let prepared = prepare_typed_write(&client, temperature, "99").await?;
    let target =
        WriteTarget::from_node_id(temperature, LAB_URI, Some("Process.Temperature".into()))?;
    let old_server = ServerIdentity::new("opc.tcp://127.0.0.1:1", Some("urn:other-server".into()));
    let current_server = ServerIdentity::new(endpoint.clone(), None);

    let mut queue = WriteQueue::new(4);
    queue_write(
        &mut queue,
        "Temperature = 99",
        prepared,
        target,
        &old_server,
    );
    let outcome = flush_one(
        &client,
        &mut queue,
        &current_server,
        &scope,
        Duration::from_secs(2),
    )
    .await
    .context("队列非空时应返回丢弃结果")?;
    assert!(matches!(
        outcome,
        WriteQueueOutcome::Dropped {
            state: WriteQueueState::TargetChanged,
            ..
        }
    ));
    assert!(queue.is_empty(), "目标 Server 变化的条目应出队");
    let value: f64 = read_typed_value(&client, temperature).await?.parse()?;
    assert_eq!(value, 25.0, "旧 Server 的队列写入不得发送到当前 Server");

    stop_server(&mut server).await;
    Ok(())
}

#[tokio::test]
async fn queued_writes_are_replayed_in_fifo_order_after_namespace_reorder() -> Result<()> {
    let port = free_port()?;
    let endpoint = format!("opc.tcp://127.0.0.1:{port}");
    let config = TempConfig::write(
        port,
        &server_toml_with_namespaces(port, &[LAB_URI, DEMO_URI]),
        MULTI_NAMESPACE_POINTS,
    )?;
    let mut first_server = spawn_server(config.dir())?;
    let client = wait_connectable(&endpoint).await?;
    let first_scope = scope_for(&client, &[LAB_URI, DEMO_URI]).await?;
    let first_lab_index = first_scope.index_of(LAB_URI).context("缺少 lab 索引")?;
    let first_demo_index = first_scope.index_of(DEMO_URI).context("缺少 demo 索引")?;
    assert!(
        first_lab_index < first_demo_index,
        "首次启动时 lab 应在 demo 前"
    );

    let discovered = browse_objects_scoped(&client, &first_scope).await?;
    let lab_temperature = discovered
        .get("lab#Process.Temperature")
        .context("未发现 lab Process.Temperature")?
        .clone();
    let demo_temperature = discovered
        .get("demo#Process.Temperature")
        .context("未发现 demo Process.Temperature")?
        .clone();

    let server_identity = ServerIdentity::new(endpoint.clone(), Some(APPLICATION_URI.into()));
    let mut queue = WriteQueue::new(8);
    queue_write(
        &mut queue,
        "lab Temperature = 31",
        prepare_typed_write(&client, &lab_temperature, "31").await?,
        WriteTarget::from_node_id(
            &lab_temperature,
            LAB_URI,
            Some("Process.Temperature".into()),
        )?,
        &server_identity,
    );
    queue_write(
        &mut queue,
        "demo Temperature = 41",
        prepare_typed_write(&client, &demo_temperature, "41").await?,
        WriteTarget::from_node_id(
            &demo_temperature,
            DEMO_URI,
            Some("Process.Temperature".into()),
        )?,
        &server_identity,
    );
    queue_write(
        &mut queue,
        "lab Temperature = 32",
        prepare_typed_write(&client, &lab_temperature, "32").await?,
        WriteTarget::from_node_id(
            &lab_temperature,
            LAB_URI,
            Some("Process.Temperature".into()),
        )?,
        &server_identity,
    );

    stop_server(&mut first_server).await;

    // 同一端口重启并调换命名空间顺序：原 lab 索引现在属于 demo。
    let second_config = TempConfig::write(
        port,
        &server_toml_with_namespaces(port, &[DEMO_URI, LAB_URI]),
        MULTI_NAMESPACE_POINTS,
    )?;
    let mut second_server = spawn_server(second_config.dir())?;
    let second_client = wait_connectable(&endpoint).await?;
    let second_scope = scope_for(&second_client, &[LAB_URI, DEMO_URI]).await?;
    let second_lab_index = second_scope.index_of(LAB_URI).context("缺少新 lab 索引")?;
    let second_demo_index = second_scope
        .index_of(DEMO_URI)
        .context("缺少新 demo 索引")?;
    assert!(
        second_lab_index > second_demo_index,
        "重启后 lab 索引应大于 demo"
    );
    assert_ne!(first_lab_index, second_lab_index);

    for expected in [
        "lab Temperature = 31",
        "demo Temperature = 41",
        "lab Temperature = 32",
    ] {
        let outcome = flush_one(
            &second_client,
            &mut queue,
            &server_identity,
            &second_scope,
            Duration::from_secs(3),
        )
        .await
        .context("队列非空时应返回补发结果")?;
        match outcome {
            WriteQueueOutcome::Wrote { label } => assert_eq!(label, expected),
            other => panic!("期望按 FIFO 补发 {expected}，实际: {other:?}"),
        }
    }
    assert!(queue.is_empty());

    let lab_value: f64 = read_typed_value(
        &second_client,
        &ua::NodeId::string(second_lab_index, "LabTemperature"),
    )
    .await?
    .parse()?;
    let demo_value: f64 = read_typed_value(
        &second_client,
        &ua::NodeId::string(second_demo_index, "DemoTemperature"),
    )
    .await?
    .parse()?;
    assert_eq!(lab_value, 32.0, "FIFO 最后一条写入应生效且落在正确命名空间");
    assert_eq!(demo_value, 41.0, "demo 命名空间写入应落到正确点位");

    stop_server(&mut second_server).await;
    Ok(())
}

#[tokio::test]
async fn deleted_target_is_dropped_without_writing_other_points() -> Result<()> {
    let port = free_port()?;
    let endpoint = format!("opc.tcp://127.0.0.1:{port}");
    let config = TempConfig::write(port, &server_toml(port), POINTS)?;
    let mut first_server = spawn_server(config.dir())?;
    let client = wait_connectable(&endpoint).await?;
    let scope = scope_for(&client, &[LAB_URI]).await?;
    let discovered = browse_objects(&client, scope.primary_index()).await?;
    let temperature = discovered
        .get("Process.Temperature")
        .context("未发现 Temperature")?;
    let prepared = prepare_typed_write(&client, temperature, "44").await?;
    let target =
        WriteTarget::from_node_id(temperature, LAB_URI, Some("Process.Temperature".into()))?;
    let server_identity = ServerIdentity::new(endpoint.clone(), Some(APPLICATION_URI.into()));
    let mut queue = WriteQueue::new(4);
    queue_write(
        &mut queue,
        "Temperature = 44",
        prepared,
        target,
        &server_identity,
    );
    stop_server(&mut first_server).await;

    let second_config = TempConfig::write(port, &server_toml(port), POINTS_WITHOUT_TEMPERATURE)?;
    let mut second_server = spawn_server(second_config.dir())?;
    let second_client = wait_connectable(&endpoint).await?;
    let second_scope = scope_for(&second_client, &[LAB_URI]).await?;

    let outcome = flush_one(
        &second_client,
        &mut queue,
        &server_identity,
        &second_scope,
        Duration::from_secs(3),
    )
    .await
    .context("队列非空时应返回丢弃结果")?;
    match outcome {
        WriteQueueOutcome::Dropped { state, reason, .. } => {
            assert_eq!(state, WriteQueueState::TargetChanged);
            assert!(
                reason.contains("Process.Temperature") || reason.contains("无法唯一解析"),
                "丢弃原因应指出目标路径无法解析: {reason}"
            );
        }
        other => panic!("删除目标点位后应丢弃，实际: {other:?}"),
    }
    assert!(queue.is_empty());

    let pressure = ua::NodeId::string(second_scope.primary_index(), "Pressure");
    let pressure_value: f64 = read_typed_value(&second_client, &pressure).await?.parse()?;
    assert_eq!(pressure_value, 10.0, "不得误写同命名空间的其他点位");

    stop_server(&mut second_server).await;
    Ok(())
}

#[tokio::test]
async fn changed_target_data_type_is_dropped_without_writing() -> Result<()> {
    let port = free_port()?;
    let endpoint = format!("opc.tcp://127.0.0.1:{port}");
    let config = TempConfig::write(port, &server_toml(port), POINTS)?;
    let mut first_server = spawn_server(config.dir())?;
    let client = wait_connectable(&endpoint).await?;
    let scope = scope_for(&client, &[LAB_URI]).await?;
    let discovered = browse_objects(&client, scope.primary_index()).await?;
    let temperature = discovered
        .get("Process.Temperature")
        .context("未发现 Temperature")?;
    let prepared = prepare_typed_write(&client, temperature, "45").await?;
    let target =
        WriteTarget::from_node_id(temperature, LAB_URI, Some("Process.Temperature".into()))?;
    let server_identity = ServerIdentity::new(endpoint.clone(), Some(APPLICATION_URI.into()));
    let mut queue = WriteQueue::new(4);
    queue_write(
        &mut queue,
        "Temperature = 45",
        prepared,
        target,
        &server_identity,
    );
    stop_server(&mut first_server).await;

    let second_config = TempConfig::write(port, &server_toml(port), POINTS_STRING_TEMPERATURE)?;
    let mut second_server = spawn_server(second_config.dir())?;
    let second_client = wait_connectable(&endpoint).await?;
    let second_scope = scope_for(&second_client, &[LAB_URI]).await?;

    let outcome = flush_one(
        &second_client,
        &mut queue,
        &server_identity,
        &second_scope,
        Duration::from_secs(3),
    )
    .await
    .context("队列非空时应返回丢弃结果")?;
    match outcome {
        WriteQueueOutcome::Dropped { state, reason, .. } => {
            assert_eq!(state, WriteQueueState::TargetChanged);
            assert!(
                reason.contains("数据类型"),
                "丢弃原因应指出数据类型变化: {reason}"
            );
        }
        other => panic!("目标类型变化后应丢弃，实际: {other:?}"),
    }
    assert!(queue.is_empty());

    let temperature = ua::NodeId::string(second_scope.primary_index(), "Temperature");
    let value = read_typed_value(&second_client, &temperature).await?;
    assert_eq!(value, "initial", "类型变化后不得写入旧值");

    stop_server(&mut second_server).await;
    Ok(())
}

#[tokio::test]
async fn target_without_write_permission_is_dropped() -> Result<()> {
    let port = free_port()?;
    let endpoint = format!("opc.tcp://127.0.0.1:{port}");
    let config = TempConfig::write(port, &server_toml(port), POINTS)?;
    let mut first_server = spawn_server(config.dir())?;
    let client = wait_connectable(&endpoint).await?;
    let scope = scope_for(&client, &[LAB_URI]).await?;
    let discovered = browse_objects(&client, scope.primary_index()).await?;
    let temperature = discovered
        .get("Process.Temperature")
        .context("未发现 Temperature")?;
    let prepared = prepare_typed_write(&client, temperature, "46").await?;
    let target =
        WriteTarget::from_node_id(temperature, LAB_URI, Some("Process.Temperature".into()))?;
    let server_identity = ServerIdentity::new(endpoint.clone(), Some(APPLICATION_URI.into()));
    let mut queue = WriteQueue::new(4);
    queue_write(
        &mut queue,
        "Temperature = 46",
        prepared,
        target,
        &server_identity,
    );
    stop_server(&mut first_server).await;

    let second_config = TempConfig::write(port, &server_toml(port), POINTS_READ_ONLY_TEMPERATURE)?;
    let mut second_server = spawn_server(second_config.dir())?;
    let second_client = wait_connectable(&endpoint).await?;
    let second_scope = scope_for(&second_client, &[LAB_URI]).await?;

    let outcome = flush_one(
        &second_client,
        &mut queue,
        &server_identity,
        &second_scope,
        Duration::from_secs(3),
    )
    .await
    .context("队列非空时应返回丢弃结果")?;
    match outcome {
        WriteQueueOutcome::Dropped { state, reason, .. } => {
            assert_eq!(state, WriteQueueState::TargetChanged);
            assert!(
                reason.contains("写权限"),
                "丢弃原因应指出权限不足: {reason}"
            );
        }
        other => panic!("权限不足后应丢弃，实际: {other:?}"),
    }
    assert!(queue.is_empty());

    let temperature = ua::NodeId::string(second_scope.primary_index(), "Temperature");
    let value: f64 = read_typed_value(&second_client, &temperature)
        .await?
        .parse()?;
    assert_eq!(value, 25.0, "权限不足时值必须保持不变");

    stop_server(&mut second_server).await;
    Ok(())
}

#[tokio::test]
async fn non_idempotent_entry_is_not_replayed_to_server() -> Result<()> {
    let port = free_port()?;
    let endpoint = format!("opc.tcp://127.0.0.1:{port}");
    let config = TempConfig::write(port, &server_toml(port), POINTS)?;
    let mut server = spawn_server(config.dir())?;
    let client = wait_connectable(&endpoint).await?;
    let scope = scope_for(&client, &[LAB_URI]).await?;
    let discovered = browse_objects(&client, scope.primary_index()).await?;
    let temperature = discovered
        .get("Process.Temperature")
        .context("未发现 Temperature")?;
    let prepared = prepare_typed_write(&client, temperature, "77").await?;
    let target =
        WriteTarget::from_node_id(temperature, LAB_URI, Some("Process.Temperature".into()))?;
    let server_identity = ServerIdentity::new(endpoint.clone(), None);

    let mut queue = WriteQueue::new(4);
    assert!(queue.push(QueuedWrite::new(
        "Temperature = 77",
        prepared,
        target,
        server_identity.clone(),
        "disconnected",
        SystemTime::now(),
    )));

    let outcome = flush_one(
        &client,
        &mut queue,
        &server_identity,
        &scope,
        Duration::from_secs(2),
    )
    .await
    .context("队列非空时应返回丢弃结果")?;
    match outcome {
        WriteQueueOutcome::Dropped { state, reason, .. } => {
            assert_eq!(state, WriteQueueState::NonIdempotent);
            assert!(reason.contains("非幂等") || reason.contains("默认不自动重放"));
        }
        other => panic!("未声明幂等的条目应被丢弃，实际: {other:?}"),
    }
    assert!(queue.is_empty());
    let value: f64 = read_typed_value(&client, temperature).await?.parse()?;
    assert_eq!(value, 25.0, "非幂等写入不得自动补发");

    stop_server(&mut server).await;
    Ok(())
}
