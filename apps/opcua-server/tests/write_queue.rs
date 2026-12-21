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
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::{
    Arc,
    atomic::{AtomicBool, AtomicUsize, Ordering},
};
use std::time::{Duration, SystemTime};

const LAB_URI: &str = "urn:dtsp:opcua:lab";
const DEMO_URI: &str = "urn:dtsp:opcua:demo";
const APPLICATION_URI: &str = "urn:dtsp:opcua:server";
/// UA WriteRequest 的二进制编码 NodeId（ns=0, i=673）。
const WRITE_REQUEST_ENCODING_ID: u16 = 673;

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

/// 只停顿 WriteRequest 的 TCP 代理：其余报文原样转发，用于在真实 Server 上触发“写请求超时”。
struct WriteStallProxy {
    port: u16,
    observed_writes: Arc<AtomicUsize>,
    stall: Arc<AtomicBool>,
}

impl WriteStallProxy {
    fn start(target_port: u16) -> Result<Self> {
        let listener = TcpListener::bind(("127.0.0.1", 0)).context("绑定写停顿代理失败")?;
        let port = listener.local_addr()?.port();
        let observed_writes = Arc::new(AtomicUsize::new(0));
        let stall = Arc::new(AtomicBool::new(true));
        let proxy_writes = Arc::clone(&observed_writes);
        let proxy_stall = Arc::clone(&stall);

        std::thread::spawn(move || {
            for client in listener.incoming() {
                let Ok(client) = client else {
                    continue;
                };
                let Ok(server) = TcpStream::connect(("127.0.0.1", target_port)) else {
                    continue;
                };
                let (
                    Ok(mut client_read),
                    Ok(mut client_write),
                    Ok(mut server_read),
                    Ok(mut server_write),
                ) = (
                    client.try_clone(),
                    client.try_clone(),
                    server.try_clone(),
                    server.try_clone(),
                )
                else {
                    continue;
                };
                let writes = Arc::clone(&proxy_writes);
                let stall_flag = Arc::clone(&proxy_stall);
                std::thread::spawn(move || {
                    forward_client_frames(
                        &mut client_read,
                        &mut server_write,
                        &stall_flag,
                        &writes,
                    );
                });
                std::thread::spawn(move || {
                    let _ = std::io::copy(&mut server_read, &mut client_write);
                });
            }
        });

        Ok(Self {
            port,
            observed_writes,
            stall,
        })
    }

    fn endpoint(&self) -> String {
        format!("opc.tcp://127.0.0.1:{}", self.port)
    }

    fn observed_writes(&self) -> usize {
        self.observed_writes.load(Ordering::SeqCst)
    }

    fn resume_forwarding(&self) {
        self.stall.store(false, Ordering::SeqCst);
    }
}

fn forward_client_frames(
    reader: &mut TcpStream,
    writer: &mut TcpStream,
    stall: &AtomicBool,
    observed_writes: &AtomicUsize,
) {
    let mut header = [0u8; 8];
    loop {
        if reader.read_exact(&mut header).is_err() {
            return;
        }
        let size = u32::from_le_bytes([header[4], header[5], header[6], header[7]]) as usize;
        if size < header.len() {
            return;
        }
        let mut body = vec![0u8; size - header.len()];
        if reader.read_exact(&mut body).is_err() {
            return;
        }
        if is_write_request_frame(&header, &body) && stall.load(Ordering::SeqCst) {
            observed_writes.fetch_add(1, Ordering::SeqCst);
            // 保持连接打开但不转发请求、不发送响应，让客户端 write_prepared 超时。
            loop {
                std::thread::sleep(Duration::from_secs(1));
            }
        }
        if writer.write_all(&header).is_err() || writer.write_all(&body).is_err() {
            return;
        }
    }
}

fn is_write_request_frame(header: &[u8], body: &[u8]) -> bool {
    if header.len() < 8 || &header[..3] != b"MSG" || !matches!(header[3], b'F' | b'C') {
        return false;
    }
    // MSG body 前 16 字节为 secureChannelId / tokenId / sequenceNumber / requestId。
    body.get(16..).and_then(parse_service_encoding_id) == Some(WRITE_REQUEST_ENCODING_ID)
}

fn parse_service_encoding_id(bytes: &[u8]) -> Option<u16> {
    match *bytes.first()? {
        0x00 => bytes.get(1).map(|id| u16::from(*id)),
        0x01 => Some(u16::from_le_bytes([*bytes.get(2)?, *bytes.get(3)?])),
        0x02 => {
            let id = u32::from_le_bytes([
                *bytes.get(3)?,
                *bytes.get(4)?,
                *bytes.get(5)?,
                *bytes.get(6)?,
            ]);
            u16::try_from(id).ok()
        }
        _ => None,
    }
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
async fn queued_write_for_other_endpoint_is_not_sent() -> Result<()> {
    let first_port = free_port()?;
    let first_endpoint = format!("opc.tcp://127.0.0.1:{first_port}");
    let first_config = TempConfig::write(first_port, &server_toml(first_port), POINTS)?;
    let mut first_server = spawn_server(first_config.dir())?;
    let first_client = wait_connectable(&first_endpoint).await?;
    let first_scope = scope_for(&first_client, &[LAB_URI]).await?;
    let discovered = browse_objects(&first_client, first_scope.primary_index()).await?;
    let temperature = discovered
        .get("Process.Temperature")
        .context("未发现 Temperature")?;
    let prepared = prepare_typed_write(&first_client, temperature, "99").await?;
    let target =
        WriteTarget::from_node_id(temperature, LAB_URI, Some("Process.Temperature".into()))?;
    let first_server_identity = ServerIdentity::new(first_endpoint.clone(), None);

    let second_port = free_port()?;
    let second_endpoint = format!("opc.tcp://127.0.0.1:{second_port}");
    let second_config = TempConfig::write(second_port, &server_toml(second_port), POINTS)?;
    let mut second_server = spawn_server(second_config.dir())?;
    let second_client = wait_connectable(&second_endpoint).await?;
    let second_scope = scope_for(&second_client, &[LAB_URI]).await?;
    let second_server_identity = ServerIdentity::new(second_endpoint.clone(), None);
    assert!(!first_server_identity.matches(&second_server_identity));

    let mut queue = WriteQueue::new(4);
    queue_write(
        &mut queue,
        "Temperature = 99",
        prepared,
        target,
        &first_server_identity,
    );
    let outcome = flush_one(
        &second_client,
        &mut queue,
        &second_server_identity,
        &second_scope,
        Duration::from_secs(2),
    )
    .await
    .context("队列非空时应返回丢弃结果")?;
    match outcome {
        WriteQueueOutcome::Dropped { state, reason, .. } => {
            assert_eq!(state, WriteQueueState::TargetChanged);
            assert!(
                reason.contains(&first_endpoint) && reason.contains(&second_endpoint),
                "丢弃原因应说明端点切换: {reason}"
            );
        }
        other => panic!("切换到不同 endpoint 后应丢弃，实际: {other:?}"),
    }
    assert!(queue.is_empty(), "目标 Server 变化的条目应出队");

    let second_temperature = ua::NodeId::string(second_scope.primary_index(), "Temperature");
    let second_value: f64 = read_typed_value(&second_client, &second_temperature)
        .await?
        .parse()?;
    assert_eq!(
        second_value, 25.0,
        "旧 endpoint 的队列写入不得发送到新 endpoint"
    );

    stop_server(&mut first_server).await;
    stop_server(&mut second_server).await;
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

#[tokio::test]
async fn queued_write_is_replayed_after_same_server_reconnect() -> Result<()> {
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
    let prepared = prepare_typed_write(&client, temperature, "47").await?;
    let target =
        WriteTarget::from_node_id(temperature, LAB_URI, Some("Process.Temperature".into()))?;
    let server_identity = ServerIdentity::new(endpoint.clone(), None);

    let mut queue = WriteQueue::new(4);
    queue_write(
        &mut queue,
        "Temperature = 47",
        prepared,
        target,
        &server_identity,
    );
    stop_server(&mut server).await;
    tokio::time::sleep(Duration::from_millis(300)).await;

    let blocked = flush_one(
        &client,
        &mut queue,
        &server_identity,
        &scope,
        Duration::from_secs(2),
    )
    .await
    .context("断线后队列非空时应返回阻塞结果")?;
    assert!(matches!(blocked, WriteQueueOutcome::Blocked { .. }));
    assert_eq!(queue.len(), 1, "连接类失败应保留在队列中");

    let restarted_config = TempConfig::write(port, &server_toml(port), POINTS)?;
    let mut restarted_server = spawn_server(restarted_config.dir())?;
    let reconnected_client = wait_connectable(&endpoint).await?;
    let reconnected_scope = scope_for(&reconnected_client, &[LAB_URI]).await?;

    let outcome = flush_one(
        &reconnected_client,
        &mut queue,
        &server_identity,
        &reconnected_scope,
        Duration::from_secs(3),
    )
    .await
    .context("重连后队列非空时应返回补发结果")?;
    match outcome {
        WriteQueueOutcome::Wrote { label } => assert_eq!(label, "Temperature = 47"),
        other => panic!("同一 Server 重连后应补发成功，实际: {other:?}"),
    }
    assert!(queue.is_empty(), "补发成功后应出队");

    let temperature = ua::NodeId::string(reconnected_scope.primary_index(), "Temperature");
    let value: f64 = read_typed_value(&reconnected_client, &temperature)
        .await?
        .parse()?;
    assert_eq!(value, 47.0, "重连补发后目标值应更新");

    stop_server(&mut restarted_server).await;
    Ok(())
}

#[tokio::test]
async fn write_timeout_is_unknown_and_not_replayed() -> Result<()> {
    let port = free_port()?;
    let server_endpoint = format!("opc.tcp://127.0.0.1:{port}");
    let config = TempConfig::write(port, &server_toml(port), POINTS)?;
    let mut server = spawn_server(config.dir())?;
    let direct_client = wait_connectable(&server_endpoint).await?;
    let direct_scope = scope_for(&direct_client, &[LAB_URI]).await?;

    let proxy = WriteStallProxy::start(port)?;
    let proxy_endpoint = proxy.endpoint();
    let client = wait_connectable(&proxy_endpoint).await?;
    let scope = scope_for(&client, &[LAB_URI]).await?;
    let discovered = browse_objects(&client, scope.primary_index()).await?;
    let temperature = discovered
        .get("Process.Temperature")
        .context("未发现 Temperature")?;
    let prepared = prepare_typed_write(&client, temperature, "48").await?;
    let target =
        WriteTarget::from_node_id(temperature, LAB_URI, Some("Process.Temperature".into()))?;
    let server_identity = ServerIdentity::new(proxy_endpoint.clone(), None);

    let mut queue = WriteQueue::new(4);
    queue_write(
        &mut queue,
        "Temperature = 48",
        prepared,
        target,
        &server_identity,
    );
    let outcome = flush_one(
        &client,
        &mut queue,
        &server_identity,
        &scope,
        Duration::from_millis(500),
    )
    .await
    .context("写请求超时后应返回丢弃结果")?;
    match outcome {
        WriteQueueOutcome::Dropped { state, reason, .. } => {
            assert_eq!(state, WriteQueueState::Unknown);
            assert!(
                reason.contains("结果未知") || reason.contains("未重放"),
                "丢弃原因应说明结果未知且未重放: {reason}"
            );
        }
        other => panic!("写请求超时应返回 Unknown，实际: {other:?}"),
    }
    assert!(queue.is_empty(), "Unknown 条目必须出队且不能重放");
    assert_eq!(
        proxy.observed_writes(),
        1,
        "客户端只应发出一次 WriteRequest"
    );

    proxy.resume_forwarding();
    let replay = flush_one(
        &client,
        &mut queue,
        &server_identity,
        &scope,
        Duration::from_millis(500),
    )
    .await;
    assert!(replay.is_none(), "已丢弃的 Unknown 条目不得再次补发");
    assert_eq!(proxy.observed_writes(), 1, "不得产生第二次 WriteRequest");

    let direct_temperature = ua::NodeId::string(direct_scope.primary_index(), "Temperature");
    let value: f64 = read_typed_value(&direct_client, &direct_temperature)
        .await?
        .parse()?;
    assert_eq!(value, 25.0, "超时写未到达 Server，且自动重放不得改变目标值");

    stop_server(&mut server).await;
    Ok(())
}

#[tokio::test]
async fn queue_capacity_exhaustion_and_expiration_preserve_target_value() -> Result<()> {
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
    let target =
        WriteTarget::from_node_id(temperature, LAB_URI, Some("Process.Temperature".into()))?;
    let server_identity = ServerIdentity::new(endpoint.clone(), None);

    let mut queue = WriteQueue::with_max_age(1, Duration::from_secs(60));
    queue_write(
        &mut queue,
        "Temperature = 51",
        prepare_typed_write(&client, temperature, "51").await?,
        target.clone(),
        &server_identity,
    );
    let overflow = QueuedWrite::new(
        "Temperature = 52",
        prepare_typed_write(&client, temperature, "52").await?,
        target.clone(),
        server_identity.clone(),
        "disconnected",
        SystemTime::now(),
    )
    .with_replay_policy(ReplayPolicy::Idempotent);
    assert!(!queue.push(overflow), "容量为 1 时第二条写入必须被拒绝");
    assert_eq!(queue.len(), 1, "溢出条目不得挤掉队首写入");

    let outcome = flush_one(
        &client,
        &mut queue,
        &server_identity,
        &scope,
        Duration::from_secs(2),
    )
    .await
    .context("容量测试队列非空时应返回补发结果")?;
    match outcome {
        WriteQueueOutcome::Wrote { label } => assert_eq!(label, "Temperature = 51"),
        other => panic!("队首写入应成功补发，实际: {other:?}"),
    }
    let after_capacity: f64 = read_typed_value(&client, temperature).await?.parse()?;
    assert_eq!(after_capacity, 51.0, "队列满时溢出的写入不得覆盖目标值");

    let stale = QueuedWrite::new(
        "Temperature = 53",
        prepare_typed_write(&client, temperature, "53").await?,
        target,
        server_identity.clone(),
        "disconnected",
        SystemTime::now() - Duration::from_secs(120),
    )
    .with_replay_policy(ReplayPolicy::Idempotent);
    assert!(queue.push(stale), "过期测试条目应能入队");
    let outcome = flush_one(
        &client,
        &mut queue,
        &server_identity,
        &scope,
        Duration::from_secs(2),
    )
    .await
    .context("过期条目应返回丢弃结果")?;
    match outcome {
        WriteQueueOutcome::Dropped { state, reason, .. } => {
            assert_eq!(state, WriteQueueState::Expired);
            assert!(reason.contains("有效期"), "丢弃原因应说明过期: {reason}");
        }
        other => panic!("过期条目应以 Expired 丢弃，实际: {other:?}"),
    }
    assert!(queue.is_empty(), "过期条目应出队");
    let after_expiry: f64 = read_typed_value(&client, temperature).await?.parse()?;
    assert_eq!(after_expiry, 51.0, "过期写入不得补发覆盖目标值");

    stop_server(&mut server).await;
    Ok(())
}
