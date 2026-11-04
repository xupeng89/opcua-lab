//! 压力与长期运行测试：按需生成点位配置，真实起停 opcua-server。
//!
//! 默认只跑 1,000 点的完整链路（启动/发现/批量读写/订阅）。
//! 10,000 点与长时间运行标记为 `#[ignore]`，用 `--ignored` 手动触发：
//!
//! ```sh
//! cargo test -p opcua-server --test stress -- --nocapture
//! cargo test -p opcua-server --test stress -- --ignored --nocapture --test-threads=1
//! STRESS_SOAK_SECS=3600 cargo test -p opcua-server --test stress soak -- --ignored --nocapture
//! ```
//!
//! 测试使用临时端口与临时配置目录，不占用 8840/8841，也不影响本地运行中的 server。

use anyhow::{Context, Result, ensure};
use comm_opcua::client_api::{
    SubscriptionOptions, SubscriptionSession, browse_objects, connect_checked, read_values,
    resolve_namespace, write_values,
};
use comm_opcua::security::SecuritySettings;
use open62541::{AsyncClient, ua};
use std::{
    collections::HashSet,
    net::TcpListener,
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    time::{Duration, Instant},
};
use tokio::{sync::mpsc, task::LocalSet, time::timeout};

const PROBE_TIMEOUT: Duration = Duration::from_secs(2);
const WAIT_TIMEOUT: Duration = Duration::from_secs(60);
const READ_CHUNK: usize = 500;

fn free_port() -> Result<u16> {
    let listener = TcpListener::bind("127.0.0.1:0").context("分配临时端口失败")?;
    let port = listener.local_addr()?.port();
    drop(listener);
    Ok(port)
}

fn temp_dir(port: u16) -> PathBuf {
    std::env::temp_dir().join(format!(
        "opcua-lab-stress-test-{}-{port}",
        std::process::id()
    ))
}

/// 临时配置目录，drop 时清理。
struct TempConfig(PathBuf);

impl TempConfig {
    fn write(port: u16, server_toml: &str, points_toml: &str) -> Result<Self> {
        let dir = temp_dir(port);
        let config_dir = dir.join("config");
        std::fs::create_dir_all(&config_dir).context("创建临时配置目录失败")?;
        std::fs::write(config_dir.join("server.toml"), server_toml)?;
        std::fs::write(config_dir.join("points.toml"), points_toml)?;
        Ok(Self(dir))
    }
}

impl Drop for TempConfig {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn server_toml(port: u16) -> String {
    format!(
        r#"[application]
name = "OPC UA stress server"
config_version = 1

[[connections]]
id = "opcua-main"
protocol = "opcua"
role = "server"
enabled = true

[connections.opcua]
endpoint = "opc.tcp://127.0.0.1:{port}"
application_uri = "urn:dtsp:opcua:server"
namespace_uri = "urn:dtsp:opcua:lab"
security_policy = "None"
security_mode = "None"
"#
    )
}

/// 生成 `count` 个扁平点位，挂在同一个 Process 对象下。
fn points_toml(count: usize) -> String {
    let mut toml = String::from(
        r#"[[objects]]
id = "Process"
browse_name = "Process"
display_name = "Stress Process"

"#,
    );

    for index in 0..count {
        toml.push_str(&format!(
            r#"[[points]]
id = "P{index}"
parent = "Process"
browse_name = "P{index}"
display_name = "Point {index}"
data_type = "double"
initial_value = 0.0
access = "read_write"

"#
        ));
    }

    toml
}

fn spawn_server(cwd: &Path) -> Result<Child> {
    Command::new(env!("CARGO_BIN_EXE_opcua-server"))
        .current_dir(cwd)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .context("启动 opcua-server 失败")
}

async fn wait_connectable(endpoint: &str) -> Result<AsyncClient> {
    let deadline = Instant::now() + WAIT_TIMEOUT;
    loop {
        match connect_checked(endpoint, PROBE_TIMEOUT, &SecuritySettings::default()).await {
            Ok(client) => return Ok(client),
            Err(_) if Instant::now() < deadline => {
                tokio::time::sleep(Duration::from_millis(300)).await;
            }
            Err(error) => {
                return Err(error).with_context(|| {
                    format!("server 在 {}s 内未变为可连接", WAIT_TIMEOUT.as_secs())
                });
            }
        }
    }
}

/// 分块批量读取全部节点，返回成功读取的数量。
async fn read_all(client: &AsyncClient, node_ids: &[ua::NodeId]) -> Result<usize> {
    let mut good = 0;
    for chunk in node_ids.chunks(READ_CHUNK) {
        let reads = read_values(client, chunk).await?;
        ensure!(reads.len() == chunk.len(), "批量读返回数量不一致");
        let chunk_good = reads
            .iter()
            .filter(|item| item.status.as_ref().is_none_or(|status| status.is_good()))
            .count();
        ensure!(
            chunk_good == chunk.len(),
            "批量读有 {} 个节点失败",
            chunk.len() - chunk_good
        );
        good += chunk_good;
    }
    Ok(good)
}

/// 分块批量写入固定值，所有节点都应成功。
async fn write_all(client: &AsyncClient, node_ids: &[ua::NodeId], value: f64) -> Result<usize> {
    let mut good = 0;
    for chunk in node_ids.chunks(READ_CHUNK) {
        let writes: Vec<_> = chunk
            .iter()
            .map(|node_id| {
                (
                    node_id.clone(),
                    ua::DataValue::new(ua::Variant::scalar(ua::Double::new(value))),
                )
            })
            .collect();
        let results = write_values(client, &writes).await?;
        let chunk_good = results.iter().filter(|item| item.status.is_good()).count();
        ensure!(
            chunk_good == writes.len(),
            "批量写有 {} 个节点失败",
            writes.len() - chunk_good
        );
        good += chunk_good;
    }
    Ok(good)
}

/// 完整链路：启动、发现、批量读写、订阅初始值。
///
/// `budget` 为 None 时只打印耗时（10,000 点手动测试用），否则对关键阶段做宽松上限断言。
async fn run_stress(
    count: usize,
    notify_deadline: Duration,
    budget: Option<Duration>,
) -> Result<()> {
    let port = free_port()?;
    let endpoint = format!("opc.tcp://127.0.0.1:{port}");
    let config = TempConfig::write(port, &server_toml(port), &points_toml(count))?;

    let started = Instant::now();
    let mut server = spawn_server(&config.0)?;
    let client = wait_connectable(&endpoint).await?;
    let startup = started.elapsed();
    println!("[{count}] 启动 + 可连接: {startup:?}");

    let started = Instant::now();
    let ns = resolve_namespace(&client, "urn:dtsp:opcua:lab").await?;
    println!("[{count}] 解析 namespace: {:?}", started.elapsed());

    let started = Instant::now();
    let mut discovered = browse_objects(&client, ns).await?;
    // 服务端自带的会话数诊断节点不属于压力点位。
    discovered.remove("ClientSessionCount");
    let discovery = started.elapsed();
    ensure!(
        discovered.len() == count,
        "发现 {} 个点，配置为 {count} 个",
        discovered.len()
    );
    println!("[{count}] 发现全部点位: {discovery:?}");

    let mut names: Vec<_> = discovered.keys().cloned().collect();
    names.sort();
    let node_ids: Vec<_> = names.iter().map(|name| discovered[name].clone()).collect();

    let started = Instant::now();
    let read_count = read_all(&client, &node_ids).await?;
    let batch_read = started.elapsed();
    ensure!(read_count == count, "批量读成功数量不一致");
    println!("[{count}] 批量读({count} 点): {batch_read:?}");

    let started = Instant::now();
    let write_count = write_all(&client, &node_ids, 42.0).await?;
    let batch_write = started.elapsed();
    ensure!(write_count == count, "批量写成功数量不一致");
    println!("[{count}] 批量写({count} 点): {batch_write:?}");

    let sample = read_values(&client, &node_ids[..5.min(node_ids.len())]).await?;
    ensure!(
        sample
            .iter()
            .all(|item| item.status.as_ref().is_none_or(|status| status.is_good())),
        "抽样回读失败"
    );

    // 订阅依赖 spawn_local，必须在 LocalSet 内创建。
    let points: Vec<(String, ua::NodeId)> =
        names.into_iter().zip(node_ids.iter().cloned()).collect();
    let local = LocalSet::new();
    let subscription_started = local
        .run_until(async {
            let (tx, mut rx) = mpsc::unbounded_channel();
            let started = Instant::now();
            let subscription =
                SubscriptionSession::start(&client, &points, tx, SubscriptionOptions::default())
                    .await?;
            let elapsed = started.elapsed();
            println!("[{count}] 创建订阅({count} 个监控项): {elapsed:?}");

            let started = Instant::now();
            let mut seen = HashSet::new();
            while seen.len() < count {
                let update = timeout(notify_deadline, rx.recv())
                    .await
                    .context("等待订阅初始值超时")?
                    .context("订阅事件通道已关闭")?;
                seen.insert(update.point_id);
            }
            println!("[{count}] 收到全部初始值: {:?}", started.elapsed());
            drop(subscription);
            Ok::<_, anyhow::Error>(elapsed)
        })
        .await?;

    if let Some(budget) = budget {
        ensure!(startup < budget, "启动耗时 {startup:?} 超过上限 {budget:?}");
        ensure!(
            discovery < budget,
            "发现耗时 {discovery:?} 超过上限 {budget:?}"
        );
        ensure!(
            batch_read < budget,
            "批量读耗时 {batch_read:?} 超过上限 {budget:?}"
        );
        ensure!(
            batch_write < budget,
            "批量写耗时 {batch_write:?} 超过上限 {budget:?}"
        );
        ensure!(
            subscription_started < budget,
            "创建订阅耗时 {subscription_started:?} 超过上限 {budget:?}"
        );
        println!("[{count}] 各阶段耗时均在宽松上限 {budget:?} 内");
    }
    client.disconnect().await;
    let _ = server.kill();
    let _ = server.wait();
    Ok(())
}

#[tokio::test]
async fn stress_1000_points() -> Result<()> {
    run_stress(
        1_000,
        Duration::from_secs(20),
        Some(Duration::from_secs(20)),
    )
    .await
}

#[tokio::test]
#[ignore = "手动执行：10,000 点压力测试"]
async fn stress_10000_points() -> Result<()> {
    run_stress(10_000, Duration::from_secs(60), None).await
}

/// 长时间运行：每秒批量读全部点位并写一个点、回读校验，直到达到时长。
#[tokio::test]
#[ignore = "手动执行：长时间运行稳定性测试"]
async fn soak_read_write() -> Result<()> {
    let seconds = std::env::var("STRESS_SOAK_SECS")
        .ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or(60);
    let count = std::env::var("STRESS_POINTS")
        .ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or(1_000);

    let port = free_port()?;
    let endpoint = format!("opc.tcp://127.0.0.1:{port}");
    let config = TempConfig::write(port, &server_toml(port), &points_toml(count))?;

    let mut server = spawn_server(&config.0)?;
    let client = wait_connectable(&endpoint).await?;
    let ns = resolve_namespace(&client, "urn:dtsp:opcua:lab").await?;
    let mut discovered = browse_objects(&client, ns).await?;
    discovered.remove("ClientSessionCount");
    ensure!(discovered.len() == count, "发现点位数量不一致");

    let node_ids: Vec<_> = discovered.values().cloned().collect();
    let first = node_ids[0].clone();
    let started = Instant::now();
    let mut iterations = 0u64;

    while started.elapsed() < Duration::from_secs(seconds) {
        let reads = read_all(&client, &node_ids).await?;
        ensure!(reads == count, "长时间运行批量读失败");

        let writes = write_values(
            &client,
            &[(
                first.clone(),
                ua::DataValue::new(ua::Variant::scalar(ua::Double::new(42.0))),
            )],
        )
        .await?;
        ensure!(writes[0].status.is_good(), "长时间运行写入失败");

        let readback = read_values(&client, std::slice::from_ref(&first)).await?;
        ensure!(
            readback[0]
                .status
                .as_ref()
                .is_none_or(|status| status.is_good()),
            "长时间运行回读失败"
        );

        iterations += 1;
        tokio::time::sleep(Duration::from_secs(1)).await;
    }

    println!("[{count} 点 / {seconds}s] 完成 {iterations} 轮读写，服务端仍可响应");
    client.disconnect().await;
    let _ = server.kill();
    let _ = server.wait();
    Ok(())
}
