//! 服务端内部诊断指标：节点可读、不混入业务发现、计数随仿真/写入变化。

mod common;

use anyhow::{Context, Result, ensure};
use comm_opcua::{
    EVENT_TRIGGERS_NODE_ID, EXTERNAL_WRITES_NODE_ID, METHOD_CALLS_NODE_ID, METHOD_REJECTS_NODE_ID,
    POINT_COUNT_NODE_ID, SIMULATION_UPDATES_NODE_ID, UPTIME_NODE_ID, WRITE_REJECTS_NODE_ID,
    client::{
        ClientHandle, browse_objects, read_server_metrics, read_typed_value, resolve_namespace,
        write_typed_value,
    },
};
use common::{TempConfig, free_port, server_toml, spawn_server, wait_connectable};
use open62541::ua;
use std::time::{Duration, Instant};

const SIMULATED_POINTS: &str = r#"[[objects]]
id = "Process"
browse_name = "Process"
display_name = "Metrics Process"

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
interval_ms = 200
mode = "increment"
step = 0.5
min = 0.0
max = 100.0
"#;

async fn read_u64(client: &ClientHandle, node: &ua::NodeId) -> Result<u64> {
    Ok(read_typed_value(client, node).await?.parse()?)
}

async fn wait_until(
    client: &ClientHandle,
    node: &ua::NodeId,
    predicate: impl Fn(u64) -> bool,
) -> Result<u64> {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let value = read_u64(client, node).await?;
        if predicate(value) {
            return Ok(value);
        }
        ensure!(Instant::now() < deadline, "诊断节点未在 5s 内达到预期值");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

#[tokio::test]
async fn diagnostics_expose_internal_metrics_without_polluting_points() -> Result<()> {
    let port = free_port()?;
    let endpoint = format!("opc.tcp://127.0.0.1:{port}");
    let config = TempConfig::write(port, &server_toml(port), SIMULATED_POINTS)?;
    let mut server = spawn_server(config.dir())?;
    let client = wait_connectable(&endpoint).await?;
    let ns = resolve_namespace(&client, "urn:dtsp:opcua:lab").await?;

    // 诊断子树不参与业务点位发现。
    let discovered = browse_objects(&client, ns).await?;
    assert_eq!(discovered.len(), 1);
    assert!(discovered.contains_key("Process.Temperature"));

    let point_count = ua::NodeId::string(ns, POINT_COUNT_NODE_ID);
    assert_eq!(read_u64(&client, &point_count).await?, 1);

    let uptime = ua::NodeId::string(ns, UPTIME_NODE_ID);
    let simulation_updates = ua::NodeId::string(ns, SIMULATION_UPDATES_NODE_ID);
    wait_until(&client, &uptime, |value| value >= 1).await?;
    wait_until(&client, &simulation_updates, |value| value > 0).await?;

    let temperature = discovered
        .get("Process.Temperature")
        .context("未发现 Temperature")?;
    write_typed_value(&client, temperature, "42").await?;
    // 超出仿真 min/max 写入应被拒绝。
    ensure!(
        write_typed_value(&client, temperature, "200")
            .await
            .is_err()
    );

    let writes = ua::NodeId::string(ns, EXTERNAL_WRITES_NODE_ID);
    let rejects = ua::NodeId::string(ns, WRITE_REJECTS_NODE_ID);
    wait_until(&client, &writes, |value| value >= 1).await?;
    wait_until(&client, &rejects, |value| value >= 1).await?;

    // 统一口径一次读全五项：外部调用方不再自己拼 NodeId 与解析。
    let metrics = read_server_metrics(&client, ns, Duration::from_secs(2))
        .await
        .context("诊断指标聚合读取失败")?;
    ensure!(
        metrics.points == 1,
        "点位数量应为 1，实际 {}",
        metrics.points
    );
    ensure!(metrics.uptime_seconds >= 1, "uptime 应至少 1s");
    ensure!(metrics.simulation_updates > 0, "仿真更新数应大于 0");
    ensure!(metrics.external_writes >= 1, "外部写入数应至少 1");
    ensure!(metrics.write_rejects >= 1, "写入拒绝数应至少 1");
    // 新增的方法/事件指标节点在诊断对象下可读（本测试配置未启用法/事件，初值为 0）。
    for id in [
        METHOD_CALLS_NODE_ID,
        METHOD_REJECTS_NODE_ID,
        EVENT_TRIGGERS_NODE_ID,
    ] {
        let node = ua::NodeId::string(ns, id);
        ensure!(
            read_u64(&client, &node).await? == 0,
            "新指标 {id} 初值应为 0"
        );
    }

    let _ = server.kill();
    Ok(())
}
