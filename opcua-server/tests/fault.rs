//! 故障注入测试：晚启动、运行中崩溃重启、多客户端并发写入。
//!
//! 全部使用临时端口与临时配置，不影响本地 8840/8841。

mod common;

use anyhow::{Context, Result};
use comm_opcua::{
    client_api::{resolve_namespace, write_typed_value},
    managed::{ConnectionEvent, ManagedConnection, run_managed_connection},
    reliability::ReliabilitySettings,
    security::SecuritySettings,
};
use common::{TempConfig, WAIT_TIMEOUT, free_port, server_toml, spawn_server, wait_connectable};
use open62541::ua;
use std::time::Duration;
use tokio::{
    sync::mpsc,
    task::{LocalSet, spawn_local},
    time::timeout,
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
        namespace_uri: NAMESPACE_URI.into(),
        subscription: Default::default(),
        reliability: ReliabilitySettings::default(),
        security: SecuritySettings::default(),
    }
}

async fn wait_event(
    rx: &mut mpsc::UnboundedReceiver<ConnectionEvent>,
    mut matches: impl FnMut(&ConnectionEvent) -> bool,
    what: &str,
) -> Result<ConnectionEvent> {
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
        comm_opcua::client_api::read_typed_value(&client_a, &temperature_a).await?,
        "11.500"
    );
    assert_eq!(
        comm_opcua::client_api::read_typed_value(&client_a, &pressure_a).await?,
        "22.500"
    );
    assert_eq!(
        comm_opcua::client_api::read_typed_value(&client_b, &temperature_b).await?,
        "11.500"
    );
    assert_eq!(
        comm_opcua::client_api::read_typed_value(&client_b, &pressure_b).await?,
        "22.500"
    );

    let _ = timeout(Duration::from_secs(5), client_a.disconnect()).await;
    let _ = timeout(Duration::from_secs(5), client_b.disconnect()).await;
    let _ = server.kill();
    let _ = server.wait();
    Ok(())
}
