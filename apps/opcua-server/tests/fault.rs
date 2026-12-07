//! 故障注入测试：晚启动、运行中崩溃重启、连接超时、半开连接、写冲突、长时断线。
//!
//! 全部使用临时端口与临时配置，不影响本地 8840/8841。

mod common;

use anyhow::{Context, Result};
use comm_opcua::{
    client::{read_typed_value, resolve_namespace, write_typed_value},
    managed::{ConnectionEvent, ManagedConnection, run_managed_connection},
    reliability::ReliabilitySettings,
    security::SecuritySettings,
};
use common::{TempConfig, WAIT_TIMEOUT, free_port, server_toml, spawn_server, wait_connectable};
use open62541::ua;
use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt},
    sync::mpsc,
    task::{LocalSet, spawn_local},
    time::{sleep, timeout},
};

const NAMESPACE_URI: &str = "urn:dtsp:opcua:lab";

/// 持续模拟变化的点位，用于验证订阅在故障前后是否仍在推送。
const SIMULATED_POINTS: &str = r#"[[objects]]
id = "Process"
browse_name = "Process"
display_name = "Fault Process"

[[points]]
id = "Temperature"
parent = "Process"
browse_name = "Temperature"
display_name = "Temperature"
data_type = "double"
initial_value = 25.0
access = "read_write"

[points.simulation]
enabled = true
interval_ms = 100
mode = "increment"
step = 0.5
min = 0.0
max = 100.0
"#;

/// 两个可写点位，供并发写入使用。
const CONCURRENT_POINTS: &str = r#"[[objects]]
id = "Process"
browse_name = "Process"
display_name = "Fault Process"

[[points]]
id = "Temperature"
parent = "Process"
browse_name = "Temperature"
display_name = "Temperature"
data_type = "double"
initial_value = 25.0
access = "read_write"

[[points]]
id = "Pressure"
parent = "Process"
browse_name = "Pressure"
display_name = "Pressure"
data_type = "double"
initial_value = 1.2
access = "read_write"
"#;

fn managed_connection(endpoint: &str, id: &str) -> ManagedConnection {
    ManagedConnection {
        id: id.into(),
        endpoint: endpoint.into(),
        namespace_uris: vec![NAMESPACE_URI.into()],
        namespace_aliases: Default::default(),
        subscription: Default::default(),
        reliability: ReliabilitySettings::default(),
        security: SecuritySettings::default(),
        discovery: None,
    }
}

/// 快速故障检测参数：心跳 200ms、单次超时 100ms、连续 2 次失败即断开。
const FAST_RELIABILITY: ReliabilitySettings = ReliabilitySettings {
    connect_timeout: Duration::from_secs(1),
    probe_timeout: Duration::from_secs(1),
    heartbeat_interval: Duration::from_millis(200),
    heartbeat_timeout: Duration::from_millis(100),
    max_heartbeat_failures: 2,
    stale_after: comm_core::FreshnessPolicy::DEFAULT,
    session_recovery: std::time::Duration::from_secs(5),
};

/// 只监听不回应：TCP 能连上，但 OPC UA 请求永远等不到响应。
fn blackhole_listener() -> Result<(u16, std::net::TcpListener)> {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").context("绑定黑洞端口失败")?;
    let port = listener.local_addr()?.port();
    Ok((port, listener))
}

/// 可冻结的 TCP 转发代理：冻结时 socket 保持打开但停止转发，用于模拟半开连接。
fn bind_freeze_proxy() -> Result<(u16, std::net::TcpListener, Arc<AtomicBool>)> {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").context("绑定代理端口失败")?;
    listener.set_nonblocking(true)?;
    let port = listener.local_addr()?.port();
    Ok((port, listener, Arc::new(AtomicBool::new(false))))
}

/// 半开连接测试里代理必须独立于测试线程：open62541 的同步 connect 会阻塞
/// LocalSet 线程，代理若也在同一线程就永远转发不了握手报文。
fn spawn_freeze_proxy(listener: std::net::TcpListener, target_port: u16, frozen: Arc<AtomicBool>) {
    std::thread::spawn(move || {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("创建代理 runtime 失败");

        if let Err(error) = runtime.block_on(run_freeze_proxy(listener, target_port, frozen)) {
            eprintln!("[proxy] 退出: {error:#}");
        }
    });
}

async fn run_freeze_proxy(
    listener: std::net::TcpListener,
    target_port: u16,
    frozen: Arc<AtomicBool>,
) -> Result<()> {
    let listener = tokio::net::TcpListener::from_std(listener).context("创建代理监听失败")?;

    loop {
        let (client, _) = listener.accept().await.context("代理 accept 失败")?;
        let Ok(server) = tokio::net::TcpStream::connect(("127.0.0.1", target_port)).await else {
            continue;
        };

        let (client_read, client_write) = client.into_split();
        let (server_read, server_write) = server.into_split();
        tokio::spawn(pump(client_read, server_write, Arc::clone(&frozen)));
        tokio::spawn(pump(server_read, client_write, frozen.clone()));
    }
}

async fn pump<R, W>(mut src: R, mut dst: W, frozen: Arc<AtomicBool>)
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    let mut buffer = vec![0u8; 8192];

    loop {
        wait_unfrozen(&frozen).await;
        match src.read(&mut buffer).await {
            Ok(0) | Err(_) => break,
            Ok(n) => {
                wait_unfrozen(&frozen).await;
                if dst.write_all(&buffer[..n]).await.is_err() {
                    break;
                }
            }
        }
    }

    let _ = dst.shutdown().await;
}

async fn wait_unfrozen(frozen: &AtomicBool) {
    while frozen.load(Ordering::Relaxed) {
        sleep(Duration::from_millis(20)).await;
    }
}

async fn wait_event(
    rx: &mut mpsc::UnboundedReceiver<ConnectionEvent>,
    mut matches: impl FnMut(&ConnectionEvent) -> bool,
    what: impl AsRef<str>,
) -> Result<ConnectionEvent> {
    let what = what.as_ref();
    timeout(WAIT_TIMEOUT, async {
        while let Some(event) = rx.recv().await {
            if matches(&event) {
                return Some(event);
            }
        }
        None
    })
    .await
    .with_context(|| format!("等待 {what} 超时"))?
    .with_context(|| format!("等待 {what} 时事件通道关闭"))
}

/// 服务端晚于客户端启动：连接应持续重试，而不是放弃。
#[tokio::test]
async fn client_connects_after_server_starts_late() -> Result<()> {
    let port = free_port()?;
    let endpoint = format!("opc.tcp://127.0.0.1:{port}");
    let config = TempConfig::write(port, &server_toml(port), SIMULATED_POINTS)?;

    let local = LocalSet::new();
    local
        .run_until(async {
            let (tx, mut rx) = mpsc::unbounded_channel();
            spawn_local(run_managed_connection(
                managed_connection(&endpoint, "late-server"),
                tx,
            ));

            // 前 2s 服务端不存在：只应产生断线/重试，不应出现 Connected。
            let early = timeout(
                Duration::from_secs(2),
                wait_event(
                    &mut rx,
                    |event| matches!(event, ConnectionEvent::Connected { .. }),
                    "提前 Connected",
                ),
            )
            .await;
            assert!(early.is_err(), "服务端未启动时不应建立连接");

            let mut server = spawn_server(config.dir())?;
            wait_event(
                &mut rx,
                |event| matches!(event, ConnectionEvent::Connected { .. }),
                "服务端启动后的 Connected",
            )
            .await?;
            wait_event(
                &mut rx,
                |event| matches!(event, ConnectionEvent::Sessions { .. }),
                "会话数",
            )
            .await?;
            wait_event(
                &mut rx,
                |event| matches!(event, ConnectionEvent::PointUpdate { .. }),
                "订阅数据",
            )
            .await?;

            let _ = server.kill();
            let _ = server.wait();
            Ok::<_, anyhow::Error>(())
        })
        .await
}

/// 运行中杀掉服务端：先断线，重启后自动重连并重建订阅。
#[tokio::test]
async fn subscription_recovers_after_server_restart() -> Result<()> {
    let port = free_port()?;
    let endpoint = format!("opc.tcp://127.0.0.1:{port}");
    let config = TempConfig::write(port, &server_toml(port), SIMULATED_POINTS)?;

    let mut first = spawn_server(config.dir())?;

    let local = LocalSet::new();
    local
        .run_until(async {
            let (tx, mut rx) = mpsc::unbounded_channel();
            spawn_local(run_managed_connection(
                managed_connection(&endpoint, "restart"),
                tx,
            ));

            wait_event(
                &mut rx,
                |event| matches!(event, ConnectionEvent::Connected { .. }),
                "首次 Connected",
            )
            .await?;
            wait_event(
                &mut rx,
                |event| matches!(event, ConnectionEvent::PointUpdate { .. }),
                "首次订阅数据",
            )
            .await?;

            first.kill().context("停止 opcua-server 失败")?;
            first.wait().context("等待 opcua-server 退出失败")?;
            wait_event(
                &mut rx,
                |event| matches!(event, ConnectionEvent::Disconnected { .. }),
                "服务端消失后的 Disconnected",
            )
            .await?;

            let mut second = spawn_server(config.dir())?;
            wait_event(
                &mut rx,
                |event| matches!(event, ConnectionEvent::Connected { .. }),
                "重启后的 Connected",
            )
            .await?;
            wait_event(
                &mut rx,
                |event| matches!(event, ConnectionEvent::PointUpdate { .. }),
                "重启后的订阅数据",
            )
            .await?;

            let _ = second.kill();
            let _ = second.wait();
            Ok::<_, anyhow::Error>(())
        })
        .await
}

/// 两个客户端并发写不同点位，共享 PointStore 不应丢数据或报错。
#[tokio::test]
async fn concurrent_clients_share_point_store() -> Result<()> {
    let port = free_port()?;
    let endpoint = format!("opc.tcp://127.0.0.1:{port}");
    let config = TempConfig::write(port, &server_toml(port), CONCURRENT_POINTS)?;
    let mut server = spawn_server(config.dir())?;

    let client_a = wait_connectable(&endpoint).await?;
    let client_b = wait_connectable(&endpoint).await?;
    let ns_a = resolve_namespace(&client_a, NAMESPACE_URI).await?;
    let ns_b = resolve_namespace(&client_b, NAMESPACE_URI).await?;

    let temperature_a = ua::NodeId::string(ns_a, "Temperature");
    let temperature_b = ua::NodeId::string(ns_b, "Temperature");
    let pressure_a = ua::NodeId::string(ns_a, "Pressure");
    let pressure_b = ua::NodeId::string(ns_b, "Pressure");

    let write_a = async {
        for _ in 0..200 {
            write_typed_value(&client_a, &temperature_a, "1.0").await?;
        }
        Ok::<_, anyhow::Error>(())
    };
    let write_b = async {
        for _ in 0..200 {
            write_typed_value(&client_b, &pressure_b, "2.0").await?;
        }
        Ok::<_, anyhow::Error>(())
    };
    tokio::try_join!(write_a, write_b)?;

    // 并发结束后写入确定值，两个客户端都应读到同一份最新数据。
    write_typed_value(&client_a, &temperature_a, "11.5").await?;
    write_typed_value(&client_b, &pressure_b, "22.5").await?;
    assert_eq!(
        comm_opcua::client::read_typed_value(&client_a, &temperature_a).await?,
        "11.500"
    );
    assert_eq!(
        comm_opcua::client::read_typed_value(&client_a, &pressure_a).await?,
        "22.500"
    );
    assert_eq!(
        comm_opcua::client::read_typed_value(&client_b, &temperature_b).await?,
        "11.500"
    );
    assert_eq!(
        comm_opcua::client::read_typed_value(&client_b, &pressure_b).await?,
        "22.500"
    );

    let _ = timeout(Duration::from_secs(5), client_a.disconnect()).await;
    let _ = timeout(Duration::from_secs(5), client_b.disconnect()).await;
    let _ = server.kill();
    let _ = server.wait();
    Ok(())
}

/// 等待窗口内是否出现 Connected（窗口结束返回 false）。
async fn connected_within(
    rx: &mut mpsc::UnboundedReceiver<ConnectionEvent>,
    window: Duration,
) -> bool {
    timeout(window, async {
        while let Some(event) = rx.recv().await {
            if matches!(event, ConnectionEvent::Connected { .. }) {
                return true;
            }
        }
        false
    })
    .await
    .unwrap_or(false)
}

/// 端口只 accept 不完成 OPC UA 握手：连接应超时并报告断线，然后继续退避重试。
///
/// open62541 的 `UA_Client_connect` 是同步调用，内部超时固定为 5s 且无法被 tokio
/// 取消，因此这里把 connect_timeout 设得比它大，验证的是底层超时后的重试行为。
#[tokio::test]
async fn unresponsive_endpoint_times_out_and_retries() -> Result<()> {
    let (port, blackhole) = blackhole_listener()?;
    let endpoint = format!("opc.tcp://127.0.0.1:{port}");

    let local = LocalSet::new();
    local
        .run_until(async move {
            // 保持监听器存活，端口才一直处于“可连接但不回包”状态。
            let _blackhole = blackhole;

            let mut connection = managed_connection(&endpoint, "unresponsive");
            connection.reliability = ReliabilitySettings {
                connect_timeout: Duration::from_secs(8),
                ..FAST_RELIABILITY
            };

            let (tx, mut rx) = mpsc::unbounded_channel();
            spawn_local(run_managed_connection(connection, tx));

            let first = wait_event(
                &mut rx,
                |event| matches!(event, ConnectionEvent::Disconnected { .. }),
                "第一次连接超时",
            )
            .await?;
            let ConnectionEvent::Disconnected {
                reason, retry_in, ..
            } = first
            else {
                unreachable!()
            };
            assert!(
                reason.contains("BadTimeout") || reason.contains("connect timeout"),
                "reason={reason}"
            );
            assert!(retry_in > Duration::ZERO);

            let second = wait_event(
                &mut rx,
                |event| matches!(event, ConnectionEvent::Disconnected { .. }),
                "第二次连接超时",
            )
            .await?;
            let ConnectionEvent::Disconnected {
                reason,
                retry_in: second_retry,
                ..
            } = second
            else {
                unreachable!()
            };
            assert!(
                reason.contains("BadTimeout") || reason.contains("connect timeout"),
                "reason={reason}"
            );
            assert!(
                second_retry > retry_in,
                "退避应递增: {retry_in:?} -> {second_retry:?}"
            );

            Ok::<_, anyhow::Error>(())
        })
        .await
}

/// 通过可冻结代理模拟半开连接：应靠心跳发现，解冻后自动重连并恢复订阅。
#[tokio::test]
async fn half_open_connection_is_detected_and_recovers() -> Result<()> {
    let server_port = free_port()?;
    let config = TempConfig::write(server_port, &server_toml(server_port), SIMULATED_POINTS)?;
    let mut server = spawn_server(config.dir())?;

    let (proxy_port, listener, frozen) = bind_freeze_proxy()?;
    let endpoint = format!("opc.tcp://127.0.0.1:{proxy_port}");
    spawn_freeze_proxy(listener, server_port, Arc::clone(&frozen));

    let local = LocalSet::new();
    local
        .run_until(async move {
            let mut connection = managed_connection(&endpoint, "half-open");
            connection.reliability = FAST_RELIABILITY;
            let (tx, mut rx) = mpsc::unbounded_channel();
            spawn_local(run_managed_connection(connection, tx));

            wait_event(
                &mut rx,
                |event| matches!(event, ConnectionEvent::Connected { .. }),
                "首次 Connected",
            )
            .await?;
            wait_event(
                &mut rx,
                |event| matches!(event, ConnectionEvent::PointUpdate { .. }),
                "首次订阅数据",
            )
            .await?;

            frozen.store(true, Ordering::Relaxed);
            let event = wait_event(
                &mut rx,
                |event| matches!(event, ConnectionEvent::Disconnected { .. }),
                "半开连接断线",
            )
            .await?;
            let ConnectionEvent::Disconnected {
                reason, retry_in, ..
            } = event
            else {
                unreachable!()
            };
            assert!(reason.contains("心跳"), "应因心跳超时断开，实际: {reason}");
            assert!(retry_in > Duration::ZERO);

            assert!(
                !connected_within(&mut rx, Duration::from_secs(3)).await,
                "冻结期间不应恢复连接"
            );

            frozen.store(false, Ordering::Relaxed);
            wait_event(
                &mut rx,
                |event| matches!(event, ConnectionEvent::Connected { .. }),
                "解冻后 Connected",
            )
            .await?;
            wait_event(
                &mut rx,
                |event| matches!(event, ConnectionEvent::PointUpdate { .. }),
                "解冻后订阅数据",
            )
            .await?;

            let _ = server.kill();
            let _ = server.wait();
            Ok::<_, anyhow::Error>(())
        })
        .await
}

/// 两个客户端并发写同一可写点位：所有写应成功，最终值以最后一次写入为准。
#[tokio::test]
async fn concurrent_writes_to_same_point_keep_store_consistent() -> Result<()> {
    let port = free_port()?;
    let endpoint = format!("opc.tcp://127.0.0.1:{port}");
    let config = TempConfig::write(port, &server_toml(port), CONCURRENT_POINTS)?;
    let mut server = spawn_server(config.dir())?;

    let client_a = wait_connectable(&endpoint).await?;
    let client_b = wait_connectable(&endpoint).await?;
    let ns_a = resolve_namespace(&client_a, NAMESPACE_URI).await?;
    let ns_b = resolve_namespace(&client_b, NAMESPACE_URI).await?;

    let temperature_a = ua::NodeId::string(ns_a, "Temperature");
    let temperature_b = ua::NodeId::string(ns_b, "Temperature");

    let write_a = async {
        for i in 0..200u32 {
            write_typed_value(&client_a, &temperature_a, &format!("{}.0", i % 2)).await?;
        }
        Ok::<_, anyhow::Error>(())
    };
    let write_b = async {
        for i in 0..200u32 {
            write_typed_value(&client_b, &temperature_b, &format!("{}.5", (i + 1) % 3)).await?;
        }
        Ok::<_, anyhow::Error>(())
    };
    tokio::try_join!(write_a, write_b)?;

    // 冲突结束后做确定性写入，两端都必须读到同一份结果。
    write_typed_value(&client_a, &temperature_a, "11.5").await?;
    assert_eq!(read_typed_value(&client_a, &temperature_a).await?, "11.500");
    assert_eq!(read_typed_value(&client_b, &temperature_b).await?, "11.500");

    let _ = timeout(Duration::from_secs(5), client_a.disconnect()).await;
    let _ = timeout(Duration::from_secs(5), client_b.disconnect()).await;
    let _ = server.kill();
    let _ = server.wait();
    Ok(())
}

/// 长时间断线（约 6s）：退避间隔应逐次增大，重启后仍能恢复订阅。
#[tokio::test]
async fn long_disconnection_backs_off_then_recovers() -> Result<()> {
    let port = free_port()?;
    let endpoint = format!("opc.tcp://127.0.0.1:{port}");
    let config = TempConfig::write(port, &server_toml(port), SIMULATED_POINTS)?;

    let mut first = spawn_server(config.dir())?;

    let local = LocalSet::new();
    local
        .run_until(async move {
            let (tx, mut rx) = mpsc::unbounded_channel();
            spawn_local(run_managed_connection(
                managed_connection(&endpoint, "long-disconnection"),
                tx,
            ));

            wait_event(
                &mut rx,
                |event| matches!(event, ConnectionEvent::Connected { .. }),
                "首次 Connected",
            )
            .await?;
            wait_event(
                &mut rx,
                |event| matches!(event, ConnectionEvent::PointUpdate { .. }),
                "首次订阅数据",
            )
            .await?;

            first.kill().context("停止 opcua-server 失败")?;
            first.wait().context("等待 opcua-server 退出失败")?;

            // 心跳判死后先进入原地恢复窗口（Recovering），窗口失败才走退避重连。
            wait_event(
                &mut rx,
                |event| matches!(event, ConnectionEvent::Recovering { .. }),
                "进入恢复窗口",
            )
            .await?;

            let mut delays = Vec::new();
            for attempt in 1..=3 {
                let event = wait_event(
                    &mut rx,
                    |event| matches!(event, ConnectionEvent::Disconnected { .. }),
                    format!("第 {attempt} 次 Disconnected"),
                )
                .await?;
                let ConnectionEvent::Disconnected { retry_in, .. } = event else {
                    unreachable!()
                };
                delays.push(retry_in);
            }
            assert!(
                delays.windows(2).all(|pair| pair[1] > pair[0]),
                "退避间隔应递增: {delays:?}"
            );

            // 保持停机，跨过更多重试周期后再恢复服务。
            sleep(Duration::from_secs(3)).await;
            let mut second = spawn_server(config.dir())?;

            wait_event(
                &mut rx,
                |event| matches!(event, ConnectionEvent::Connected { .. }),
                "长时间断线后的 Connected",
            )
            .await?;
            wait_event(
                &mut rx,
                |event| matches!(event, ConnectionEvent::PointUpdate { .. }),
                "长时间断线后的订阅数据",
            )
            .await?;

            let _ = second.kill();
            let _ = second.wait();
            Ok::<_, anyhow::Error>(())
        })
        .await
}
