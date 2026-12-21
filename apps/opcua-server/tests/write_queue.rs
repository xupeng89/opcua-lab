//! 客户端写入队列：预解析后的写入能通过队列补发到真实 Server。

mod common;

use anyhow::{Context, Result};
use comm_opcua::client::{
    QueuedWrite, ServerIdentity, WriteFailureKind, WriteQueue, WriteQueueOutcome, WriteQueueState,
    WriteTarget, browse_objects, classify_write_error, flush_one, prepare_typed_write,
    read_typed_value, resolve_namespace, write_prepared,
};
use common::{TempConfig, free_port, server_toml, spawn_server, wait_connectable};
use std::time::{Duration, SystemTime};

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

#[tokio::test]
async fn queued_write_is_replayed_through_real_server() -> Result<()> {
    let port = free_port()?;
    let endpoint = format!("opc.tcp://127.0.0.1:{port}");
    let config = TempConfig::write(port, &server_toml(port), POINTS)?;
    let mut server = spawn_server(config.dir())?;
    let client = wait_connectable(&endpoint).await?;
    let ns = resolve_namespace(&client, "urn:dtsp:opcua:lab").await?;

    let discovered = browse_objects(&client, ns).await?;
    let temperature = discovered
        .get("Process.Temperature")
        .context("未发现 Temperature")?;
    let prepared = prepare_typed_write(&client, temperature, "42").await?;
    let target = WriteTarget::from_node_id(
        temperature,
        "urn:dtsp:opcua:lab",
        Some("Process.Temperature".into()),
    )?;
    let server_identity = ServerIdentity::new(endpoint.clone(), None);

    let mut queue = WriteQueue::new(4);
    assert!(
        queue.push(QueuedWrite::new(
            "Temperature = 42",
            prepared,
            target,
            server_identity.clone(),
            "disconnected",
            SystemTime::now(),
        )),
        "队列未满时应入队"
    );
    assert!(!queue.is_empty());

    let outcome = flush_one(
        &client,
        &mut queue,
        &server_identity,
        Duration::from_secs(2),
    )
    .await
    .context("队列非空时应返回补发结果")?;
    assert!(matches!(outcome, WriteQueueOutcome::Wrote { .. }));
    assert!(queue.is_empty(), "成功后应出队");
    let value: f64 = read_typed_value(&client, temperature).await?.parse()?;
    assert_eq!(value, 42.0);

    let _ = server.kill();
    let _ = server.wait();
    Ok(())
}

#[tokio::test]
async fn disconnected_write_is_retryable_and_stays_queued() -> Result<()> {
    let port = free_port()?;
    let endpoint = format!("opc.tcp://127.0.0.1:{port}");
    let config = TempConfig::write(port, &server_toml(port), POINTS)?;
    let mut server = spawn_server(config.dir())?;
    let client = wait_connectable(&endpoint).await?;
    let ns = resolve_namespace(&client, "urn:dtsp:opcua:lab").await?;

    let discovered = browse_objects(&client, ns).await?;
    let temperature = discovered
        .get("Process.Temperature")
        .context("未发现 Temperature")?;
    let prepared = prepare_typed_write(&client, temperature, "43").await?;

    let target = WriteTarget::from_node_id(
        temperature,
        "urn:dtsp:opcua:lab",
        Some("Process.Temperature".into()),
    )?;
    let server_identity = ServerIdentity::new(endpoint.clone(), None);

    let _ = server.kill();
    let _ = server.wait();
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
    assert!(queue.push(QueuedWrite::new(
        "Temperature = 43",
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
    let ns = resolve_namespace(&client, "urn:dtsp:opcua:lab").await?;

    let discovered = browse_objects(&client, ns).await?;
    let temperature = discovered
        .get("Process.Temperature")
        .context("未发现 Temperature")?;
    let prepared = prepare_typed_write(&client, temperature, "99").await?;
    let target = WriteTarget::from_node_id(
        temperature,
        "urn:dtsp:opcua:lab",
        Some("Process.Temperature".into()),
    )?;
    let old_server = ServerIdentity::new("opc.tcp://127.0.0.1:1", Some("urn:other-server".into()));
    let current_server = ServerIdentity::new(endpoint.clone(), None);

    let mut queue = WriteQueue::new(4);
    assert!(queue.push(QueuedWrite::new(
        "Temperature = 99",
        prepared,
        target,
        old_server,
        "disconnected",
        SystemTime::now(),
    )));
    let outcome = flush_one(&client, &mut queue, &current_server, Duration::from_secs(2))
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

    let _ = server.kill();
    let _ = server.wait();
    Ok(())
}
