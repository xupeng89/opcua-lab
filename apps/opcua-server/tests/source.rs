//! 数据源注入端到端：`--source static` 时点位保持初始值，只随外部写入变化。

mod common;

use anyhow::Result;
use comm_opcua::{
    SIMULATION_UPDATES_NODE_ID,
    client_api::{browse_objects, read_typed_value, resolve_namespace, write_typed_value},
};
use common::{TempConfig, free_port, server_toml, spawn_server_with_args, wait_connectable};
use open62541::ua;
use std::time::Duration;

/// 模拟已开启的点位：默认数据源会自动递增，静态数据源必须保持初始值。
const SIM_ENABLED_POINTS: &str = r#"[[objects]]
id = "Process"
browse_name = "Process"
display_name = "Source Process"

[[points]]
id = "Pressure"
parent = "Process"
browse_name = "Pressure"
display_name = "Pressure"
data_type = "double"
initial_value = 1.2
access = "read_write"

[points.simulation]
enabled = true
interval_ms = 100
mode = "increment"
step = 0.1
min = 1.2
max = 2.0
"#;

#[tokio::test]
async fn static_source_keeps_initial_values_and_accepts_writes() -> Result<()> {
    let port = free_port()?;
    let endpoint = format!("opc.tcp://127.0.0.1:{port}");
    let config = TempConfig::write(port, &server_toml(port), SIM_ENABLED_POINTS)?;
    let mut server = spawn_server_with_args(config.dir(), &["--source", "static"])?;
    let client = wait_connectable(&endpoint).await?;
    let ns = resolve_namespace(&client, "urn:dtsp:opcua:lab").await?;

    let discovered = browse_objects(&client, ns).await?;
    let pressure = discovered
        .get("Process.Pressure")
        .expect("应发现 Pressure 点位");

    // 模拟 interval 100ms；等 1.5s 后仍应是初始值，证明数据源没有推送。
    tokio::time::sleep(Duration::from_millis(1500)).await;
    assert_eq!(read_typed_value(&client, pressure).await?, "1.200");

    let updates = ua::NodeId::string(ns, SIMULATION_UPDATES_NODE_ID);
    assert_eq!(read_typed_value(&client, &updates).await?, "0");

    // 外部写入不受影响：值只随写入变化。
    write_typed_value(&client, pressure, "1.75").await?;
    assert_eq!(read_typed_value(&client, pressure).await?, "1.750");
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(read_typed_value(&client, pressure).await?, "1.750");

    let _ = server.kill();
    let _ = server.wait();
    Ok(())
}

#[tokio::test]
async fn default_source_still_simulates() -> Result<()> {
    let port = free_port()?;
    let endpoint = format!("opc.tcp://127.0.0.1:{port}");
    let config = TempConfig::write(port, &server_toml(port), SIM_ENABLED_POINTS)?;
    let mut server = spawn_server_with_args(config.dir(), &[])?;
    let client = wait_connectable(&endpoint).await?;
    let ns = resolve_namespace(&client, "urn:dtsp:opcua:lab").await?;

    let updates = ua::NodeId::string(ns, SIMULATION_UPDATES_NODE_ID);
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    loop {
        let count: u64 = read_typed_value(&client, &updates).await?.parse()?;
        if count > 0 {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "默认数据源应在 5s 内产生模拟更新"
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }

    let _ = server.kill();
    let _ = server.wait();
    Ok(())
}
