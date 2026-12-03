//! SecureChannel 续期：短寿命通道由 open62541 自动 renew，会话与读值不受影响。

mod common;

use anyhow::{Context, Result};
use comm_opcua::client::{browse_objects, read_typed_value, resolve_namespace};
use common::{TempConfig, free_port, server_toml, spawn_server, wait_connectable};
use open62541::ClientBuilder;
use std::time::Duration;

const POINTS: &str = r#"[[objects]]
id = "Process"
browse_name = "Process"
display_name = "Renewal Process"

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
async fn short_lived_secure_channel_renews_without_losing_session() -> Result<()> {
    let port = free_port()?;
    let endpoint = format!("opc.tcp://127.0.0.1:{port}");
    let config = TempConfig::write(port, &server_toml(port), POINTS)?;
    let mut server = spawn_server(config.dir())?;
    let _ = wait_connectable(&endpoint).await?;

    // 2s 寿命意味着 open62541 在约 1.5s 时发送 OPN 续期；等 6s 后读值仍成功，
    // 说明续期没有把会话/订阅链路弄丢。
    let client = ClientBuilder::default()
        .secure_channel_life_time(Duration::from_secs(2))
        .connect(&endpoint)?
        .into_async();
    let ns = resolve_namespace(&client, "urn:dtsp:opcua:lab").await?;
    let points = browse_objects(&client, ns).await?;
    let temperature = points
        .get("Process.Temperature")
        .context("未发现 Temperature")?;

    assert_eq!(read_typed_value(&client, temperature).await?, "25.000");
    tokio::time::sleep(Duration::from_secs(6)).await;
    assert_eq!(
        client.state().connect_status.name(),
        "Good",
        "续期后连接状态应保持 Good"
    );
    assert_eq!(read_typed_value(&client, temperature).await?, "25.000");

    let _ = server.kill();
    let _ = server.wait();
    Ok(())
}
