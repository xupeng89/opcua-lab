//! T17 异步栈压力与长期运行测试：按需生成点位配置，真实起停 opcua-server。
//!
//! 默认只跑 1,000 点的完整链路（启动/发现/批量读写/订阅初始值）。
//! 10,000 点与长时间运行标记为 `#[ignore]`，用 `--ignored` 手动触发：
//!
//! ```sh
//! cargo test -p opcua-server --test stress -- --nocapture
//! cargo test -p opcua-server --test stress stress_10000_points -- --ignored --nocapture --test-threads=1
//! STRESS_SOAK_SECS=3600 cargo test -p opcua-server --test stress soak_read_write -- --ignored --nocapture --test-threads=1
//! ```
//!
//! 测试使用临时端口与临时配置目录，不占用 8840/8841，也不影响本地运行中的 server。

mod common;

use anyhow::{Context, Result, ensure};
use comm_core::PointQuality;
use comm_opcua::client::{
    ClientHandle, NodeRef, SubscriptionOptions, SubscriptionSession, browse_objects, read_values,
    resolve_namespace, write_values,
};
use common::{
    NAMESPACE_URI, TempConfig, free_port, points_toml, server_toml, spawn_server, wait_connectable,
};
use opcua::types::{DataValue, Variant};
use std::{
    collections::HashSet,
    process::Child,
    time::{Duration, Instant},
};
use tokio::{sync::mpsc, time::timeout};

const READ_CHUNK: usize = 500;

/// 分块批量读取全部节点，返回成功读取的数量。
async fn read_all(client: &ClientHandle, node_ids: &[NodeRef]) -> Result<usize> {
    let mut good = 0;
    for chunk in node_ids.chunks(READ_CHUNK) {
        let reads = read_values(client, chunk).await?;
        ensure!(
            reads.len() == chunk.len(),
            "批量读返回数量不一致：期望 {}，实际 {}",
            chunk.len(),
            reads.len()
        );
        let chunk_good = reads.iter().filter(|item| item.status.is_good()).count();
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
async fn write_all(client: &ClientHandle, node_ids: &[NodeRef], value: f64) -> Result<usize> {
    let mut good = 0;
    for chunk in node_ids.chunks(READ_CHUNK) {
        let writes: Vec<_> = chunk
            .iter()
            .map(|node_id| (node_id.clone(), DataValue::new_now(Variant::Double(value))))
            .collect();
        let results = write_values(client, &writes).await?;
        ensure!(
            results.len() == writes.len(),
            "批量写返回数量不一致：期望 {}，实际 {}",
            writes.len(),
            results.len()
        );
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

struct ServerProcess(Option<Child>);

impl ServerProcess {
    fn new(child: Child) -> Self {
        Self(Some(child))
    }

    fn terminate(&mut self) {
        if let Some(mut child) = self.0.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

impl Drop for ServerProcess {
    fn drop(&mut self) {
        self.terminate();
    }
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
    let config = TempConfig::write(&server_toml(port), &points_toml(count, None))?;

    let started = Instant::now();
    let mut server = ServerProcess::new(spawn_server(config.dir())?);
    let client = wait_connectable(&endpoint).await?;
    let startup = started.elapsed();
    println!("[{count}] 启动 + 可连接: {startup:?}");

    let started = Instant::now();
    let ns = resolve_namespace(&client, NAMESPACE_URI).await?;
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
        sample.iter().all(|item| item.status.is_good()),
        "抽样回读失败"
    );

    let points: Vec<(String, NodeRef)> = names.into_iter().zip(node_ids.iter().cloned()).collect();
    let (tx, mut rx) = mpsc::channel(count + 64);
    let subscription_started = Instant::now();
    let subscription =
        SubscriptionSession::start(&client, &points, tx, SubscriptionOptions::default()).await?;
    let create_elapsed = subscription_started.elapsed();
    println!("[{count}] 创建订阅({count} 个监控项): {create_elapsed:?}");

    let notify_started = Instant::now();
    let mut seen = HashSet::with_capacity(count);
    while seen.len() < count {
        let update = timeout(notify_deadline, rx.recv())
            .await
            .context("等待订阅初始值超时")?
            .context("订阅事件通道已关闭")?;
        ensure!(
            update.quality == PointQuality::Good,
            "订阅初始值质量不是 Good：{}={:?}",
            update.point_id,
            update.quality
        );
        seen.insert(update.point_id);
    }
    println!("[{count}] 收到全部初始值: {:?}", notify_started.elapsed());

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
            create_elapsed < budget,
            "创建订阅耗时 {create_elapsed:?} 超过上限 {budget:?}"
        );
        println!("[{count}] 各阶段耗时均在宽松上限 {budget:?} 内");
    }

    let _ = subscription.shutdown().await;
    client.disconnect().await?;
    server.terminate();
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
/// `STRESS_SOAK_SECS` 默认 60，`STRESS_POINTS` 默认 1000；1 小时基线使用 3600。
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
    ensure!(seconds > 0, "STRESS_SOAK_SECS 必须大于 0");
    ensure!(count > 0, "STRESS_POINTS 必须大于 0");

    let port = free_port()?;
    let endpoint = format!("opc.tcp://127.0.0.1:{port}");
    let config = TempConfig::write(&server_toml(port), &points_toml(count, None))?;

    let mut server = ServerProcess::new(spawn_server(config.dir())?);
    let client = wait_connectable(&endpoint).await?;
    let ns = resolve_namespace(&client, NAMESPACE_URI).await?;
    let mut discovered = browse_objects(&client, ns).await?;
    discovered.remove("ClientSessionCount");
    ensure!(
        discovered.len() == count,
        "发现 {} 个点，配置为 {count} 个",
        discovered.len()
    );

    let mut node_ids: Vec<_> = discovered.values().cloned().collect();
    node_ids.sort_by_key(|left| left.as_string_id());
    let first = node_ids[0].clone();
    let started = Instant::now();
    let mut iterations = 0u64;

    while started.elapsed() < Duration::from_secs(seconds) {
        let reads = read_all(&client, &node_ids).await?;
        ensure!(reads == count, "长时间运行批量读失败");

        let expected = 42.0 + (iterations % 100) as f64;
        let writes = write_values(
            &client,
            &[(first.clone(), DataValue::new_now(Variant::Double(expected)))],
        )
        .await?;
        ensure!(
            writes.len() == 1 && writes[0].status.is_good(),
            "长时间运行写入失败：{:?}",
            writes.first().map(|item| item.status)
        );

        let readback = read_values(&client, std::slice::from_ref(&first)).await?;
        ensure!(
            readback.len() == 1 && readback[0].status.is_good(),
            "长时间运行回读失败：{:?}",
            readback.first().map(|item| item.status)
        );
        let actual = readback[0]
            .value
            .as_deref()
            .and_then(|text| text.trim().parse::<f64>().ok());
        ensure!(
            actual.is_some_and(|value| (value - expected).abs() < 1e-6),
            "长时间运行回读值不一致：期望 {expected}，实际 {:?}",
            readback[0].value
        );

        iterations += 1;
        if iterations.is_multiple_of(60) {
            println!(
                "[{count} 点] 已运行 {:?}，完成 {iterations} 轮读写",
                started.elapsed()
            );
        }
        tokio::time::sleep(Duration::from_secs(1)).await;
    }

    println!(
        "[{count} 点 / {seconds}s] 完成 {iterations} 轮读写，耗时 {:?}，服务端仍可响应",
        started.elapsed()
    );
    client.disconnect().await?;
    server.terminate();
    Ok(())
}
