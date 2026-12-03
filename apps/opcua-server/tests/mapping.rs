//! 映射驱动订阅的集成测试：真实起 opcua-server，验证 `start_mapped` 的反查行为。
//!
//! 关注两件事：
//! 1. 只给 NodeId 时，`PointUpdate.point_id` 来自映射表里的本地点位 ID，而不是浏览路径；
//! 2. 未映射的外部节点在建立订阅前就报错，不会静默退回 NodeId 字符串。

mod common;

use anyhow::{Context, Result, ensure};
use comm_core::PointRegistry;
use comm_opcua::{
    client::{SubscriptionOptions, SubscriptionSession, browse_objects, resolve_namespace},
    node_mapping::NodeMapper,
};
use common::{TempConfig, free_port, server_toml, spawn_server, wait_connectable};
use std::time::Duration;
use tokio::{sync::mpsc, task::LocalSet, time::timeout};

const NAMESPACE_URI: &str = "urn:dtsp:opcua:lab";

const POINTS: &str = r#"[[objects]]
id = "Process"
browse_name = "Process"
display_name = "Mapping Process"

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
async fn subscription_resolves_local_id_from_mapping() -> Result<()> {
    let port = free_port()?;
    let config = TempConfig::write(port, &server_toml(port), POINTS)?;
    let mut server = spawn_server(config.dir())?;
    let endpoint = format!("opc.tcp://127.0.0.1:{port}");
    let client = wait_connectable(&endpoint).await?;

    let ns = resolve_namespace(&client, NAMESPACE_URI).await?;
    let discovered = browse_objects(&client, ns).await?;
    let node_id = discovered
        .get("Process.Temperature")
        .context("未发现 Process.Temperature")?
        .clone();

    // local_id 故意与浏览路径不同，确保断言只可能来自映射表。
    let mapper = NodeMapper::new(&endpoint, NAMESPACE_URI, ns);
    let mut mapping = PointRegistry::new();
    mapping.insert(mapper.mapping("temperature_alias", &node_id)?)?;

    let local = LocalSet::new();
    let updates = local
        .run_until(async {
            let (tx, mut rx) = mpsc::unbounded_channel();
            let session = SubscriptionSession::start_mapped(
                &client,
                &[node_id],
                &mapper,
                &mapping,
                tx,
                SubscriptionOptions::default(),
            )
            .await?;

            let update = timeout(Duration::from_secs(10), rx.recv())
                .await
                .context("等待订阅通知超时")?
                .context("订阅通道已关闭")?;

            drop(session);
            Ok::<_, anyhow::Error>(update)
        })
        .await?;

    ensure!(
        updates.point_id == "temperature_alias",
        "point_id 应来自映射表，实际 {}",
        updates.point_id
    );
    ensure!(updates.value.is_some(), "订阅通知缺少值");

    let _ = timeout(Duration::from_secs(5), client.disconnect()).await;
    let _ = server.kill();
    Ok(())
}

#[tokio::test]
async fn unmapped_node_is_rejected_before_subscribing() -> Result<()> {
    let port = free_port()?;
    let config = TempConfig::write(port, &server_toml(port), POINTS)?;
    let mut server = spawn_server(config.dir())?;
    let endpoint = format!("opc.tcp://127.0.0.1:{port}");
    let client = wait_connectable(&endpoint).await?;

    let ns = resolve_namespace(&client, NAMESPACE_URI).await?;
    let mapper = NodeMapper::new(&endpoint, NAMESPACE_URI, ns);
    let mapping = PointRegistry::new();

    // 诊断对象在命名空间内，但没有任何本地点位映射到它。
    let unmapped = open62541::ua::NodeId::string(ns, comm_opcua::DIAGNOSTICS_OBJECT_ID);

    let local = LocalSet::new();
    let outcome = local
        .run_until(async {
            let (tx, _rx) = mpsc::unbounded_channel();
            let result = SubscriptionSession::start_mapped(
                &client,
                &[unmapped],
                &mapper,
                &mapping,
                tx,
                SubscriptionOptions::default(),
            )
            .await;
            ensure!(result.is_err(), "未映射节点不应建立订阅");
            Ok::<_, anyhow::Error>(())
        })
        .await;
    outcome?;

    let _ = timeout(Duration::from_secs(5), client.disconnect()).await;
    let _ = server.kill();
    Ok(())
}
