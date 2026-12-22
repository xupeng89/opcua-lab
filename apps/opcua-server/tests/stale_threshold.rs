//! T4.2 陈旧阈值：点位/数据源/全局优先级、热更新与非法阈值拒绝的进程级验证。

mod common;

use anyhow::{Context, Result};
use comm_core::PointQuality;
use comm_opcua::client::{
    SubscriptionOptions, SubscriptionSession, read_values, resolve_namespace, write_typed_value,
};
use common::{NOTIFICATION_TIMEOUT, TempConfig, free_port, wait_connectable};
use open62541::ua;
use std::{
    io::{BufRead, BufReader},
    path::Path,
    process::{Child, Command, Stdio},
    time::Duration,
};
use tokio::{sync::mpsc, task::LocalSet, time::timeout};

const NAMESPACE_URI: &str = "urn:dtsp:opcua:lab";

fn server_toml_with_global_stale(port: u16, stale_after_ms: u64) -> String {
    common::server_toml(port).replace(
        "security_mode = \"None\"",
        &format!(
            "security_mode = \"None\"\n\n[connections.opcua.reliability]\nstale_after_ms = {stale_after_ms}"
        ),
    )
}

/// 失败/panic 时也清理子进程，避免测试端口与进程泄漏。
struct ServerGuard(Child);

impl Drop for ServerGuard {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn spawn_server_capture(cwd: &Path) -> Result<(ServerGuard, mpsc::UnboundedReceiver<String>)> {
    let mut child = Command::new(env!("CARGO_BIN_EXE_opcua-server"))
        .current_dir(cwd)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .context("启动 opcua-server 失败")?;
    let stdout = child.stdout.take().context("读取 Server stdout 失败")?;
    let stderr = child.stderr.take().context("读取 Server stderr 失败")?;
    let (tx, rx) = mpsc::unbounded_channel();
    for reader in [
        Box::new(stdout) as Box<dyn std::io::Read + Send>,
        Box::new(stderr),
    ] {
        let tx = tx.clone();
        std::thread::spawn(move || {
            for line in BufReader::new(reader).lines() {
                let Ok(line) = line else { break };
                if tx.send(line).is_err() {
                    break;
                }
            }
        });
    }
    Ok((ServerGuard(child), rx))
}

async fn wait_for_line(
    logs: &mut mpsc::UnboundedReceiver<String>,
    tag: &str,
    expected: &str,
) -> Result<String> {
    let mut seen = Vec::new();
    let result = timeout(NOTIFICATION_TIMEOUT, async {
        while let Some(line) = logs.recv().await {
            seen.push(line.clone());
            if line.contains(tag) && line.contains(expected) {
                return Ok(line);
            }
        }
        anyhow::bail!("日志通道提前关闭")
    })
    .await;
    match result {
        Ok(Ok(line)) => Ok(line),
        Ok(Err(error)) => anyhow::bail!("{error}; 已见日志: {}", seen.join(" | ")),
        Err(_) => anyhow::bail!(
            "等待日志 {tag}/{expected} 超时; 已见日志: {}",
            seen.join(" | ")
        ),
    }
}

fn points_with_threshold(threshold_ms: u64) -> String {
    format!(
        r#"[[objects]]
id = "Process"
browse_name = "Process"
display_name = "Process"

[[points]]
id = "Temperature"
parent = "Process"
browse_name = "Temperature"
display_name = "Temperature"
data_type = "double"
initial_value = 25.0
access = "read_write"
stale_after_ms = {threshold_ms}
"#
    )
}

/// 点位阈值优先于数据源块，数据源块优先于全局 reliability，其他点位沿用全局阈值；
/// 陈旧只把 Good 降为 Uncertain 并保留最后有效值/源时间。
#[tokio::test]
async fn point_and_source_thresholds_prioritize_and_degrade_reads() -> Result<()> {
    let port = free_port()?;
    let endpoint = format!("opc.tcp://127.0.0.1:{port}");
    let points = r#"[[objects]]
id = "Process"
browse_name = "Process"
display_name = "Process"

[[points]]
id = "DefaultPoint"
parent = "Process"
browse_name = "DefaultPoint"
display_name = "DefaultPoint"
data_type = "double"
initial_value = 1.0
access = "read_only"

[[points]]
id = "PointOverride"
parent = "Process"
browse_name = "PointOverride"
display_name = "PointOverride"
data_type = "double"
initial_value = 2.0
access = "read_write"
stale_after_ms = 2000

[[points]]
id = "SourceOverride"
parent = "Process"
browse_name = "SourceOverride"
display_name = "SourceOverride"
data_type = "double"
initial_value = 3.0
access = "read_only"

[points.simulation]
enabled = false
interval_ms = 1000
mode = "increment"
step = 0.5
min = 0.0
max = 100.0
stale_after_ms = 2000

[[points]]
id = "PointBeatsSource"
parent = "Process"
browse_name = "PointBeatsSource"
display_name = "PointBeatsSource"
data_type = "double"
initial_value = 4.0
access = "read_only"
stale_after_ms = 60000

[points.simulation]
enabled = false
interval_ms = 1000
mode = "increment"
step = 0.5
min = 0.0
max = 100.0
stale_after_ms = 2000

[[points]]
id = "GlobalDefault"
parent = "Process"
browse_name = "GlobalDefault"
display_name = "GlobalDefault"
data_type = "double"
initial_value = 5.0
access = "read_only"
"#;
    let config = TempConfig::write(port, &server_toml_with_global_stale(port, 60_000), points)?;
    let (_server, _logs) = spawn_server_capture(config.dir())?;
    let client = wait_connectable(&endpoint).await?;
    let ns = resolve_namespace(&client, NAMESPACE_URI).await?;
    let default_point = ua::NodeId::string(ns, "DefaultPoint");
    let point_override = ua::NodeId::string(ns, "PointOverride");
    let source_override = ua::NodeId::string(ns, "SourceOverride");
    let point_beats_source = ua::NodeId::string(ns, "PointBeatsSource");
    let global_default = ua::NodeId::string(ns, "GlobalDefault");
    let nodes = [
        default_point.clone(),
        point_override.clone(),
        source_override.clone(),
        point_beats_source.clone(),
        global_default.clone(),
    ];

    let initial = read_values(&client, &nodes).await?;
    for item in &initial {
        assert_eq!(
            item.quality,
            PointQuality::Good,
            "初始值应全部为 Good: {:?}",
            item.node_id
        );
    }
    let initial_source_timestamp = client
        .read_value(&point_override)
        .await?
        .source_timestamp()
        .map(|time| time.as_unix_timestamp_nanos());

    tokio::time::sleep(Duration::from_millis(2_500)).await;
    let after = read_values(&client, &nodes).await?;
    let quality_of = |node: &ua::NodeId| {
        after
            .iter()
            .find(|item| &item.node_id == node)
            .map(|item| (item.quality, item.value.as_deref()))
            .context("读取结果缺少节点")
    };
    assert_eq!(
        quality_of(&point_override)?,
        (PointQuality::Uncertain, Some("2.000")),
        "点位级 2s 阈值应陈旧为 Uncertain 且保留最后有效值"
    );
    assert_eq!(
        quality_of(&source_override)?,
        (PointQuality::Uncertain, Some("3.000")),
        "数据源块 2s 阈值应陈旧为 Uncertain"
    );
    assert_eq!(
        quality_of(&default_point)?.0,
        PointQuality::Good,
        "未配置阈值的点位应沿用全局 60s 阈值"
    );
    assert_eq!(
        quality_of(&global_default)?.0,
        PointQuality::Good,
        "未配置阈值且使用全局 60s 阈值时应保持 Good"
    );
    assert_eq!(
        quality_of(&point_beats_source)?.0,
        PointQuality::Good,
        "点位 60s 阈值应覆盖数据源块 2s 阈值"
    );

    let stale_source_timestamp = client
        .read_value(&point_override)
        .await?
        .source_timestamp()
        .map(|time| time.as_unix_timestamp_nanos());
    assert_eq!(
        initial_source_timestamp, stale_source_timestamp,
        "陈旧降级不应篡改 SourceTimestamp"
    );

    // 新样本重置本地单调接收计时，质量恢复 Good。
    write_typed_value(&client, &point_override, "42").await?;
    let recovered = read_values(&client, std::slice::from_ref(&point_override)).await?;
    assert_eq!(recovered[0].quality, PointQuality::Good);
    assert_eq!(recovered[0].value.as_deref(), Some("42.000"));

    let _ = client.disconnect().await;
    Ok(())
}

/// 修改 points.toml 阈值增量热更新：不重启 Server、不断开会话/订阅；非法阈值被拒绝并保留旧配置。
#[tokio::test]
async fn stale_threshold_hot_reloads_without_restart_and_rejects_invalid() -> Result<()> {
    LocalSet::new()
        .run_until(Box::pin(stale_threshold_hot_reload_inner()))
        .await
}

async fn stale_threshold_hot_reload_inner() -> Result<()> {
    let port = free_port()?;
    let endpoint = format!("opc.tcp://127.0.0.1:{port}");
    let initial = points_with_threshold(60_000);
    let config = TempConfig::write(port, &server_toml_with_global_stale(port, 60_000), &initial)?;
    let points_file = config.dir().join("config").join("points.toml");
    let (mut server, mut logs) = spawn_server_capture(config.dir())?;

    let client = wait_connectable(&endpoint).await?;
    let ns = resolve_namespace(&client, NAMESPACE_URI).await?;
    let temperature = ua::NodeId::string(ns, "Temperature");

    let (sub_tx, mut sub_rx) = mpsc::unbounded_channel();
    let subscription = SubscriptionSession::start(
        &client,
        &[("Temperature".to_owned(), temperature.clone())],
        sub_tx,
        SubscriptionOptions {
            publishing_interval: Duration::from_millis(100),
            sampling_interval: Some(Duration::from_millis(100)),
            queue_size: 10,
            ..SubscriptionOptions::default()
        },
    )
    .await?;
    let first = timeout(NOTIFICATION_TIMEOUT, sub_rx.recv())
        .await
        .context("等待初始订阅通知超时")?
        .context("初始订阅通道关闭")?;
    assert_eq!(first.point_id, "Temperature");
    assert_eq!(first.quality, PointQuality::Good);
    assert_eq!(first.value.as_deref(), Some("25.000"));

    // 收紧阈值：旧样本按本地接收时间立即判定陈旧，不重置计时。
    std::fs::write(&points_file, points_with_threshold(600))?;
    let applied = wait_for_line(&mut logs, "[ConfigReload]", "点位配置已增量应用").await?;
    assert!(applied.contains("会话与订阅保持"), "{applied}");
    assert!(
        server.0.try_wait()?.is_none(),
        "热更新后 Server 进程不应退出"
    );

    let stale = timeout(Duration::from_secs(3), async {
        loop {
            let result = read_values(&client, std::slice::from_ref(&temperature)).await?;
            if result[0].quality == PointQuality::Uncertain {
                return Ok::<_, anyhow::Error>(result);
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    })
    .await
    .context("热更新后等待点位陈旧超时")??;
    assert_eq!(stale[0].value.as_deref(), Some("25.000"));

    // 同一订阅收到质量变为 Uncertain 的 DataChange 通知，证明确实是增量热更新而非重连。
    let stale_notification = timeout(Duration::from_secs(3), async {
        loop {
            let update = sub_rx.recv().await.context("订阅通道关闭")?;
            if update.quality == PointQuality::Uncertain {
                return Ok::<_, anyhow::Error>(update);
            }
        }
    })
    .await
    .context("等待陈旧订阅通知超时")??;
    assert_eq!(stale_notification.point_id, "Temperature");
    assert_eq!(stale_notification.value.as_deref(), Some("25.000"));

    // 非法阈值 0：在线拒绝，保留旧配置继续运行、旧阈值仍生效。
    std::fs::write(&points_file, points_with_threshold(0))?;
    let rejected = wait_for_line(&mut logs, "[ConfigReload]", "拒绝 points.toml 变更").await?;
    assert!(rejected.contains("stale_after_ms 必须大于 0"), "{rejected}");
    assert!(
        server.0.try_wait()?.is_none(),
        "非法配置不应导致 Server 退出"
    );
    let still = read_values(&client, std::slice::from_ref(&temperature)).await?;
    assert_eq!(
        still[0].quality,
        PointQuality::Uncertain,
        "被拒绝的配置不应改变旧阈值"
    );

    // 放宽阈值：仍不重建 Server，旧样本按新阈值复核回到 Good。
    std::fs::write(&points_file, points_with_threshold(60_000))?;
    let applied = wait_for_line(&mut logs, "[ConfigReload]", "点位配置已增量应用").await?;
    assert!(applied.contains("会话与订阅保持"), "{applied}");
    let relaxed = read_values(&client, std::slice::from_ref(&temperature)).await?;
    assert_eq!(relaxed[0].quality, PointQuality::Good);

    drop(subscription);
    let _ = client.disconnect().await;
    drop(server);
    Ok(())
}
