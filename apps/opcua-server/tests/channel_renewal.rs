//! SecureChannel 续期：短寿命通道由 open62541 自动 renew，会话与读值不受影响。

mod common;

use anyhow::{Context, Result};
use comm_opcua::client::{ClientHandle, browse_objects, read_typed_value, resolve_namespace};
use common::{TestServer, free_port, wait_connectable};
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
    // TestServer 守卫保证断言失败时也会回收子进程，不会遗留仍在监听的 Server。
    let (endpoint, _server) = TestServer::start(port, POINTS)?;
    let _ = wait_connectable(&endpoint).await?;

    // 续期发生在通道寿命的 75%（约 4.5s），寿命到期前留 1.5s 余量；
    // 之前用 2s 寿命只有 0.5s 余量，CI 繁忙时会因续期延迟而“偶发”失败。
    // 等 9s 跨过完整寿命后读值仍成功，说明续期没有把会话/订阅链路弄丢。
    let lifetime = Duration::from_secs(6);
    let client = ClientHandle::from_async(
        ClientBuilder::default()
            .secure_channel_life_time(lifetime)
            .connect(&endpoint)?
            .into_async(),
    );
    let ns = resolve_namespace(&client, "urn:dtsp:opcua:lab").await?;
    let points = browse_objects(&client, ns).await?;
    let temperature = points
        .get("Process.Temperature")
        .context("未发现 Temperature")?;

    assert_eq!(
        read_typed_value(&client, temperature)
            .await
            .context("续期前读值失败")?,
        "25.000"
    );
    tokio::time::sleep(lifetime + Duration::from_secs(3)).await;
    assert_eq!(
        client.state().connect_status.name(),
        "Good",
        "续期后连接状态应保持 Good"
    );
    assert_eq!(
        read_typed_value(&client, temperature)
            .await
            .context("续期后读值失败")?,
        "25.000",
        "续期后会话应仍可用"
    );

    Ok(())
}
