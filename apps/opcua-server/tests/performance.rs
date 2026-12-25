//! T17 端到端性能指标采集（async-opcua 迁移后）：真实起停 opcua-server，统一输出 JSON/CSV。
//!
//! 覆盖启动到可连接、Browse 发现、单点/批量 Read/Write 延迟、订阅首次/变更通知延迟，
//! 以及多客户端并发负载下的吞吐与错误率。测试使用临时端口与临时配置目录，不改动本地
//! 运行中的 server。静态点位显式放宽陈旧阈值，避免按默认 10s 降级干扰性能采样。
//!
//! ```sh
//! # 默认非 ignored 冒烟（输出 schema 校验）
//! cargo test -p opcua-server --test performance -- --nocapture
//!
//! # 1k/10k 端到端基线，写出 performance.json / performance.csv
//! PERF_ARTIFACT_DIR=docs/T17-迁移后性能基线 \
//!   cargo test -p opcua-server --test performance performance_baseline \
//!   -- --ignored --nocapture --test-threads=1
//! ```

use anyhow::{Context, Result, ensure};
use comm_core::PointQuality;
use comm_opcua::{
    client::{
        ClientHandle, NodeRef, SubscriptionOptions, SubscriptionSession, browse_objects,
        connect_checked, read_values, resolve_namespace, write_values,
    },
    security::SecuritySettings,
};
use opcua::types::{DataValue, Variant};
use serde::Serialize;
use std::{
    cell::Cell,
    collections::HashSet,
    fmt::Write as _,
    fs,
    net::TcpListener,
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    rc::Rc,
    sync::atomic::{AtomicU64, Ordering},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
use tokio::{
    sync::mpsc,
    task::LocalSet,
    time::{sleep, timeout},
};

const PERF_SCHEMA_VERSION: u32 = 1;
const WARMUP_SAMPLES: usize = 5;
const DEFAULT_READ_CHUNK: usize = 500;
const DEFAULT_LOAD_READ_BATCH_POINTS: usize = 100;
const SUBSCRIPTION_PUBLISHING_INTERVAL_MS: u64 = 100;
const SUBSCRIPTION_QUEUE_SIZE: u32 = 1;
/// 与 T6.1/T6.2/T6.3 一致：静态点位显式放宽到配置上限 7 天，避免正常陈旧判定
/// 把读结果降级为 Uncertain，干扰性能测量。
const STALE_AFTER_MS: u64 = 7 * 24 * 60 * 60 * 1000;
const INITIAL_NOTIFY_TIMEOUT: Duration = Duration::from_secs(120);
const CHANGE_NOTIFY_TIMEOUT: Duration = Duration::from_secs(10);

/// 性能采集参数；点位与客户端数由场景决定，其余项在一次运行内保持一致。
#[derive(Debug, Clone, Copy)]
struct PerfSettings {
    single_samples: usize,
    batch_rounds: usize,
    notify_rounds: usize,
    load_duration: Duration,
    read_chunk: usize,
    load_read_batch_points: usize,
}

#[derive(Debug, Clone, Copy)]
struct PerfParams {
    points: usize,
    clients: usize,
    settings: PerfSettings,
}

impl PerfParams {
    fn validate(self) -> Result<()> {
        ensure!(self.points > 0, "points 必须大于 0");
        ensure!(self.clients > 0, "clients 必须大于 0");
        ensure!(
            self.settings.single_samples > 0,
            "single_samples 必须大于 0"
        );
        ensure!(self.settings.batch_rounds > 0, "batch_rounds 必须大于 0");
        ensure!(self.settings.notify_rounds > 0, "notify_rounds 必须大于 0");
        ensure!(
            !self.settings.load_duration.is_zero(),
            "load_duration 必须大于 0"
        );
        ensure!(self.settings.read_chunk > 0, "read_chunk 必须大于 0");
        ensure!(
            self.settings.load_read_batch_points > 0,
            "load_read_batch_points 必须大于 0"
        );
        Ok(())
    }

    fn load_batch_points(self) -> usize {
        self.settings.load_read_batch_points.min(self.points)
    }
}

/// DTO：与 commit 无关的稳定采集参数，写入 JSON 的 `config`。
#[derive(Debug, Serialize)]
struct RunConfigDoc {
    single_samples: usize,
    batch_rounds: usize,
    notify_rounds: usize,
    load_duration_ms: u64,
    read_chunk_points: usize,
    load_read_batch_points_requested: usize,
    subscription_publishing_interval_ms: u64,
    subscription_sampling_interval_ms: Option<u64>,
    subscription_queue_size: u32,
    stale_after_ms: u64,
}

impl RunConfigDoc {
    fn from_settings(settings: PerfSettings) -> Self {
        Self {
            single_samples: settings.single_samples,
            batch_rounds: settings.batch_rounds,
            notify_rounds: settings.notify_rounds,
            load_duration_ms: settings.load_duration.as_millis() as u64,
            read_chunk_points: settings.read_chunk,
            load_read_batch_points_requested: settings.load_read_batch_points,
            subscription_publishing_interval_ms: SUBSCRIPTION_PUBLISHING_INTERVAL_MS,
            subscription_sampling_interval_ms: None,
            subscription_queue_size: SUBSCRIPTION_QUEUE_SIZE,
            stale_after_ms: STALE_AFTER_MS,
        }
    }
}

#[derive(Debug, Clone, Serialize)]
struct LatencyStats {
    samples: usize,
    avg_ms: f64,
    p50_ms: f64,
    p95_ms: f64,
    max_ms: f64,
}

impl LatencyStats {
    /// 输入为毫秒样本；百分位使用 nearest-rank（p95 = 第 ceil(0.95*n) 个样本）。
    fn from_millis(samples: &[f64]) -> Self {
        if samples.is_empty() {
            return Self {
                samples: 0,
                avg_ms: 0.0,
                p50_ms: 0.0,
                p95_ms: 0.0,
                max_ms: 0.0,
            };
        }
        let mut sorted = samples.to_vec();
        sorted.sort_by(f64::total_cmp);
        let avg = sorted.iter().sum::<f64>() / sorted.len() as f64;
        Self {
            samples: sorted.len(),
            avg_ms: round3(avg),
            p50_ms: round3(percentile(&sorted, 0.50)),
            p95_ms: round3(percentile(&sorted, 0.95)),
            max_ms: round3(round3(sorted[sorted.len() - 1])),
        }
    }
}

#[derive(Debug, Clone, Serialize)]
struct BatchStats {
    latency: LatencyStats,
    points_per_sec: f64,
}

impl BatchStats {
    fn from_rounds(rounds_ms: &[f64], points_per_round: usize) -> Self {
        let total_ms: f64 = rounds_ms.iter().sum();
        let points_per_sec = if total_ms > 0.0 {
            (points_per_round * rounds_ms.len()) as f64 / (total_ms / 1000.0)
        } else {
            0.0
        };
        Self {
            latency: LatencyStats::from_millis(rounds_ms),
            points_per_sec: round2(points_per_sec),
        }
    }
}

#[derive(Debug, Default)]
struct LoadClientResult {
    read_attempts: u64,
    read_errors: u64,
    write_attempts: u64,
    write_errors: u64,
    points_read: u64,
    points_written: u64,
    read_latencies_ms: Vec<f64>,
    write_latencies_ms: Vec<f64>,
}

impl LoadClientResult {
    fn merge(&mut self, other: Self) {
        self.read_attempts += other.read_attempts;
        self.read_errors += other.read_errors;
        self.write_attempts += other.write_attempts;
        self.write_errors += other.write_errors;
        self.points_read += other.points_read;
        self.points_written += other.points_written;
        self.read_latencies_ms.extend(other.read_latencies_ms);
        self.write_latencies_ms.extend(other.write_latencies_ms);
    }
}

#[derive(Debug, Serialize)]
struct LoadStats {
    clients: usize,
    duration_ms: f64,
    read_batch_points: usize,
    read_attempts: u64,
    read_errors: u64,
    write_attempts: u64,
    write_errors: u64,
    points_read: u64,
    points_written: u64,
    errors: u64,
    error_rate: f64,
    read_ops_per_sec: f64,
    write_ops_per_sec: f64,
    read_points_per_sec: f64,
    write_points_per_sec: f64,
    read_latency: LatencyStats,
    write_latency: LatencyStats,
}

impl LoadStats {
    fn from_merged(
        merged: LoadClientResult,
        clients: usize,
        duration_ms: f64,
        read_batch_points: usize,
    ) -> Self {
        let errors = merged.read_errors + merged.write_errors;
        let total_attempts = merged.read_attempts + merged.write_attempts;
        let error_rate = if total_attempts > 0 {
            errors as f64 / total_attempts as f64
        } else {
            0.0
        };
        let seconds = duration_ms / 1000.0;
        let read_ok_ops = merged.read_attempts.saturating_sub(merged.read_errors);
        let write_ok_ops = merged.write_attempts.saturating_sub(merged.write_errors);
        let (read_ops_per_sec, write_ops_per_sec, read_points_per_sec, write_points_per_sec) =
            if seconds > 0.0 {
                (
                    read_ok_ops as f64 / seconds,
                    write_ok_ops as f64 / seconds,
                    merged.points_read as f64 / seconds,
                    merged.points_written as f64 / seconds,
                )
            } else {
                (0.0, 0.0, 0.0, 0.0)
            };
        Self {
            clients,
            duration_ms: round3(duration_ms),
            read_batch_points,
            read_attempts: merged.read_attempts,
            read_errors: merged.read_errors,
            write_attempts: merged.write_attempts,
            write_errors: merged.write_errors,
            points_read: merged.points_read,
            points_written: merged.points_written,
            errors,
            error_rate: round6(error_rate),
            read_ops_per_sec: round2(read_ops_per_sec),
            write_ops_per_sec: round2(write_ops_per_sec),
            read_points_per_sec: round2(read_points_per_sec),
            write_points_per_sec: round2(write_points_per_sec),
            read_latency: LatencyStats::from_millis(&merged.read_latencies_ms),
            write_latency: LatencyStats::from_millis(&merged.write_latencies_ms),
        }
    }
}

#[derive(Debug, Serialize)]
struct PerfMetadata {
    generated_at_unix_s: u64,
    commit: String,
    dirty: Option<bool>,
    os: &'static str,
    arch: &'static str,
    profile: &'static str,
    rustc: Option<String>,
}

#[derive(Debug, Serialize)]
struct PerfScenario {
    points: usize,
    clients: usize,
    startup_to_connect_ms: f64,
    namespace_resolve_ms: f64,
    browse_only_ms: f64,
    browse_discovery_ms: f64,
    single_read: LatencyStats,
    single_write: LatencyStats,
    batch_read: BatchStats,
    batch_write: BatchStats,
    subscription_create_ms: f64,
    subscription_first_notify_ms: f64,
    subscription_change_notify: LatencyStats,
    multi_client_load: LoadStats,
}

#[derive(Debug, Serialize)]
struct PerfReport {
    schema_version: u32,
    metadata: PerfMetadata,
    config: RunConfigDoc,
    scenarios: Vec<PerfScenario>,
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

fn round3(value: f64) -> f64 {
    (value * 1000.0).round() / 1000.0
}

fn round2(value: f64) -> f64 {
    (value * 100.0).round() / 100.0
}

fn round6(value: f64) -> f64 {
    (value * 1_000_000.0).round() / 1_000_000.0
}

fn percentile(sorted: &[f64], probability: f64) -> f64 {
    let index = ((probability * sorted.len() as f64).ceil() as usize)
        .saturating_sub(1)
        .min(sorted.len() - 1);
    sorted[index]
}

fn elapsed_ms(started: Instant) -> f64 {
    started.elapsed().as_secs_f64() * 1000.0
}

/// 每个临时目录带进程内单调序号，失败时可保留排查（环境变量 OPCUA_TEST_KEEP_CONFIG）。
fn temp_dir(label: &str) -> PathBuf {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let unique = NEXT.fetch_add(1, Ordering::Relaxed);
    std::env::temp_dir().join(format!(
        "opcua-lab-perf-{label}-{}-{unique}",
        std::process::id()
    ))
}

struct TempConfig(PathBuf);

impl TempConfig {
    fn write(server_toml: &str, points_toml: &str) -> Result<Self> {
        let dir = temp_dir("server");
        let config_dir = dir.join("config");
        fs::create_dir_all(&config_dir).context("创建临时配置目录失败")?;
        fs::write(config_dir.join("server.toml"), server_toml)?;
        fs::write(config_dir.join("points.toml"), points_toml)?;
        Ok(Self(dir))
    }

    fn dir(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempConfig {
    fn drop(&mut self) {
        if std::env::var_os("OPCUA_TEST_KEEP_CONFIG").is_some() {
            return;
        }
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn free_port() -> Result<u16> {
    let listener = TcpListener::bind("127.0.0.1:0").context("绑定临时端口失败")?;
    let port = listener.local_addr()?.port();
    drop(listener);
    Ok(port)
}

fn server_toml(port: u16) -> String {
    format!(
        r#"[application]
name = "OPC UA performance test server"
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

fn spawn_server(cwd: &Path) -> Result<Child> {
    let log_path = cwd.join("server.log");
    let log = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&log_path)
        .with_context(|| format!("创建服务端日志文件失败: {}", log_path.display()))?;
    let log_err = log.try_clone().context("复制服务端日志文件句柄失败")?;
    Command::new(env!("CARGO_BIN_EXE_opcua-server"))
        .current_dir(cwd)
        .args([
            "--config",
            "config/server.toml",
            "--points",
            "config/points.toml",
            "--source",
            "static",
        ])
        .stdout(Stdio::from(log))
        .stderr(Stdio::from(log_err))
        .spawn()
        .context("启动 opcua-server 失败")
}

async fn wait_connectable(endpoint: &str) -> Result<ClientHandle> {
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        match connect_checked(
            endpoint,
            Duration::from_secs(2),
            &SecuritySettings::default(),
        )
        .await
        {
            Ok(client) => return Ok(client),
            Err(_) if Instant::now() < deadline => {
                sleep(Duration::from_millis(300)).await;
            }
            Err(error) => {
                return Err(error)
                    .with_context(|| format!("Server 在 60s 内未变为可连接: {endpoint}"));
            }
        }
    }
}

/// 生成 `count` 个扁平点位，挂在同一个 Process 对象下。
fn points_toml(count: usize) -> String {
    let mut toml = String::from(
        r#"[[objects]]
id = "Process"
browse_name = "Process"
display_name = "Performance Process"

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

fn server_config(port: u16) -> String {
    let mut config = server_toml(port);
    config.push_str(&format!(
        "\n[connections.opcua.reliability]\nstale_after_ms = {STALE_AFTER_MS}\n"
    ));
    config
}

fn read_item_is_good(item: &comm_opcua::client::BatchReadItem) -> bool {
    item.status.is_good()
}

fn all_reads_good(items: &[comm_opcua::client::BatchReadItem], expected: usize) -> bool {
    items.len() == expected && items.iter().all(read_item_is_good)
}

async fn read_all(client: &ClientHandle, node_ids: &[NodeRef], chunk_size: usize) -> Result<usize> {
    let mut good = 0;
    for chunk in node_ids.chunks(chunk_size) {
        let reads = read_values(client, chunk).await?;
        ensure!(
            all_reads_good(&reads, chunk.len()),
            "批量读失败：期望 {} 个 Good，实际 {} 个",
            chunk.len(),
            reads.iter().filter(|item| read_item_is_good(item)).count()
        );
        good += chunk.len();
    }
    Ok(good)
}

async fn write_all(
    client: &ClientHandle,
    node_ids: &[NodeRef],
    value: f64,
    chunk_size: usize,
) -> Result<usize> {
    let mut good = 0;
    for chunk in node_ids.chunks(chunk_size) {
        let writes: Vec<_> = chunk
            .iter()
            .map(|node_id| (node_id.clone(), DataValue::new_now(Variant::Double(value))))
            .collect();
        let results = write_values(client, &writes).await?;
        ensure!(results.len() == writes.len(), "批量写返回数量不一致");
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

async fn read_single_good(client: &ClientHandle, node_id: &NodeRef) -> Result<()> {
    let reads = read_values(client, std::slice::from_ref(node_id)).await?;
    ensure!(
        all_reads_good(&reads, 1),
        "单点读取失败：{:?}",
        reads.first().map(|item| item.status)
    );
    Ok(())
}

async fn write_single(client: &ClientHandle, node_id: &NodeRef, value: f64) -> Result<()> {
    let writes = [(node_id.clone(), DataValue::new_now(Variant::Double(value)))];
    let results = write_values(client, &writes).await?;
    ensure!(
        results.len() == 1 && results[0].status.is_good(),
        "单点写入失败：{:?}",
        results.first().map(|item| item.status)
    );
    Ok(())
}

fn git_output(args: &[&str]) -> Option<String> {
    let output = Command::new("git")
        .args(args)
        .current_dir(env!("CARGO_MANIFEST_DIR"))
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    Some(String::from_utf8_lossy(&output.stdout).trim().to_string())
}

fn collect_metadata() -> PerfMetadata {
    let commit = std::env::var("GITHUB_SHA")
        .ok()
        .filter(|value| !value.trim().is_empty())
        .unwrap_or_else(|| {
            git_output(&["rev-parse", "HEAD"]).unwrap_or_else(|| "unknown".to_string())
        });
    // 只统计已跟踪文件的修改；新生成但尚未 add 的证据文件不计入 dirty。
    let dirty = git_output(&["status", "--porcelain", "--untracked-files=no"])
        .map(|output| !output.trim().is_empty());
    let rustc = Command::new("rustc")
        .arg("--version")
        .output()
        .ok()
        .filter(|output| output.status.success())
        .map(|output| String::from_utf8_lossy(&output.stdout).trim().to_string());
    let generated_at_unix_s = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .unwrap_or(0);
    PerfMetadata {
        generated_at_unix_s,
        commit,
        dirty,
        os: std::env::consts::OS,
        arch: std::env::consts::ARCH,
        profile: if cfg!(debug_assertions) {
            "debug"
        } else {
            "release"
        },
        rustc,
    }
}

async fn collect_subscription_metrics(
    client: &ClientHandle,
    points: &[(String, NodeRef)],
    first_name: &str,
    first_node: &NodeRef,
    count: usize,
    notify_rounds: usize,
) -> Result<(f64, f64, LatencyStats)> {
    let (tx, mut rx) = mpsc::channel(count + 64);
    let options = SubscriptionOptions {
        publishing_interval: Duration::from_millis(SUBSCRIPTION_PUBLISHING_INTERVAL_MS),
        queue_size: SUBSCRIPTION_QUEUE_SIZE,
        ..SubscriptionOptions::default()
    };
    let create_started = Instant::now();
    let subscription = SubscriptionSession::start(client, points, tx, options).await?;
    let create_ms_raw = elapsed_ms(create_started);

    let mut seen = HashSet::with_capacity(count);
    let initial_deadline = Instant::now() + INITIAL_NOTIFY_TIMEOUT;
    while seen.len() < count {
        let remaining = initial_deadline.saturating_duration_since(Instant::now());
        ensure!(
            !remaining.is_zero(),
            "等待订阅初始值超时：{}/{}",
            seen.len(),
            count
        );
        let update = timeout(remaining, rx.recv())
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
    let first_notify_ms_raw = elapsed_ms(create_started);

    let mut change_ms = Vec::with_capacity(notify_rounds);
    for round in 0..notify_rounds {
        while rx.try_recv().is_ok() {}
        let expected = 900.0 + round as f64;
        let expected_text = format!("{expected:.3}");
        let started = Instant::now();
        write_single(client, first_node, expected).await?;
        let deadline = Instant::now() + CHANGE_NOTIFY_TIMEOUT;
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            ensure!(
                !remaining.is_zero(),
                "等待订阅变更通知超时（round={round}，期望 {first_name}={expected_text}）"
            );
            let update = timeout(remaining, rx.recv())
                .await
                .context("等待订阅变更通知超时")?
                .context("订阅事件通道已关闭")?;
            let value_matches = update
                .value
                .as_deref()
                .and_then(|text| text.trim().parse::<f64>().ok())
                .is_some_and(|value| (value - expected).abs() < 1e-6);
            if update.point_id == first_name
                && value_matches
                && update.quality == PointQuality::Good
            {
                break;
            }
        }
        change_ms.push(elapsed_ms(started));
    }

    let _ = subscription.shutdown().await;
    Ok((
        round3(create_ms_raw),
        round3(first_notify_ms_raw),
        LatencyStats::from_millis(&change_ms),
    ))
}

async fn collect_load_metrics(
    endpoint: &str,
    node_ids: &[NodeRef],
    params: PerfParams,
) -> Result<LoadStats> {
    let clients = {
        let mut clients = Vec::with_capacity(params.clients);
        for _ in 0..params.clients {
            clients.push(wait_connectable(endpoint).await?);
        }
        clients
    };
    let read_batch_points = params.load_batch_points();
    let nodes = Rc::new(node_ids.to_vec());
    let stop = Rc::new(Cell::new(false));
    let duration = params.settings.load_duration;
    let client_count = params.clients;

    let local = LocalSet::new();
    local
        .run_until(async {
            let mut handles = Vec::with_capacity(client_count);
            for (client_index, client) in clients.into_iter().enumerate() {
                let nodes = Rc::clone(&nodes);
                let stop = Rc::clone(&stop);
                handles.push(tokio::task::spawn_local(async move {
                    let mut result = LoadClientResult::default();
                    let batch_len = read_batch_points;
                    let max_start = nodes.len().saturating_sub(batch_len);
                    let mut iteration = 0usize;
                    while !stop.get() {
                        let start_index = if max_start == 0 {
                            0
                        } else {
                            (iteration * batch_len) % (max_start + 1)
                        };
                        let slice = &nodes[start_index..start_index + batch_len];
                        let started = Instant::now();
                        let read_ok = match read_values(&client, slice).await {
                            Ok(items) => all_reads_good(&items, batch_len),
                            Err(_) => false,
                        };
                        result.read_latencies_ms.push(elapsed_ms(started));
                        result.read_attempts += 1;
                        if read_ok {
                            result.points_read += batch_len as u64;
                        } else {
                            result.read_errors += 1;
                        }

                        let write_index = (client_index + iteration * client_count) % nodes.len();
                        let value = 1_000.0 + write_index as f64;
                        let write_node = nodes[write_index].clone();
                        let writes = [(write_node, DataValue::new_now(Variant::Double(value)))];
                        let started = Instant::now();
                        let write_ok = match write_values(&client, &writes).await {
                            Ok(results) => results.len() == 1 && results[0].status.is_good(),
                            Err(_) => false,
                        };
                        result.write_latencies_ms.push(elapsed_ms(started));
                        result.write_attempts += 1;
                        if write_ok {
                            result.points_written += 1;
                        } else {
                            result.write_errors += 1;
                        }
                        iteration += 1;
                    }
                    let _ = client.disconnect().await;
                    result
                }));
            }

            // 所有任务已 spawn_local；让出执行权即开始负载，sleep 结束后停止并汇总。
            let load_started = Instant::now();
            sleep(duration).await;
            let duration_ms = elapsed_ms(load_started);
            stop.set(true);

            let mut merged = LoadClientResult::default();
            for handle in handles {
                let result = handle.await.context("负载任务异常退出")?;
                merged.merge(result);
            }
            Ok::<_, anyhow::Error>(LoadStats::from_merged(
                merged,
                client_count,
                duration_ms,
                read_batch_points,
            ))
        })
        .await
}

/// 运行一次完整端到端性能采集；返回单个 `(points, clients)` 场景。
async fn run_performance(params: PerfParams) -> Result<PerfScenario> {
    params.validate()?;
    let settings = params.settings;
    let port = free_port()?;
    let endpoint = format!("opc.tcp://127.0.0.1:{port}");
    let config = TempConfig::write(&server_config(port), &points_toml(params.points))?;

    let started = Instant::now();
    let mut server = ServerProcess::new(spawn_server(config.dir())?);
    let client = wait_connectable(&endpoint).await?;
    let startup_to_connect_ms = rounded_elapsed_ms(started);

    let discovery_started = Instant::now();
    let ns = resolve_namespace(&client, "urn:dtsp:opcua:lab").await?;
    let namespace_resolve_ms = elapsed_ms(discovery_started);
    let browse_started = Instant::now();
    let mut discovered = browse_objects(&client, ns).await?;
    let browse_only_ms = elapsed_ms(browse_started);
    let browse_discovery_ms = elapsed_ms(discovery_started);
    // 服务端自带的会话数诊断节点不属于性能点位。
    discovered.remove("ClientSessionCount");
    ensure!(
        discovered.len() == params.points,
        "发现 {} 个点，配置为 {} 个",
        discovered.len(),
        params.points
    );

    let mut names: Vec<_> = discovered.keys().cloned().collect();
    names.sort();
    let node_ids: Vec<_> = names.iter().map(|name| discovered[name].clone()).collect();
    let first_name = names[0].clone();
    let first_node = node_ids[0].clone();

    let mut single_read_ms = Vec::with_capacity(settings.single_samples);
    for _ in 0..WARMUP_SAMPLES {
        read_single_good(&client, &first_node).await?;
    }
    for _ in 0..settings.single_samples {
        let started = Instant::now();
        read_single_good(&client, &first_node).await?;
        single_read_ms.push(elapsed_ms(started));
    }
    let single_read = LatencyStats::from_millis(&single_read_ms);

    let mut single_write_ms = Vec::with_capacity(settings.single_samples);
    for warmup in 0..WARMUP_SAMPLES {
        write_single(&client, &first_node, 10.0 + warmup as f64).await?;
    }
    for sample in 0..settings.single_samples {
        let started = Instant::now();
        write_single(&client, &first_node, 100.0 + sample as f64).await?;
        single_write_ms.push(elapsed_ms(started));
    }
    let single_write = LatencyStats::from_millis(&single_write_ms);

    read_all(&client, &node_ids, settings.read_chunk).await?;
    let mut batch_read_ms = Vec::with_capacity(settings.batch_rounds);
    for _ in 0..settings.batch_rounds {
        let started = Instant::now();
        let count = read_all(&client, &node_ids, settings.read_chunk).await?;
        let elapsed = elapsed_ms(started);
        ensure!(count == params.points, "批量读成功数量不一致");
        batch_read_ms.push(elapsed);
    }
    let batch_read = BatchStats::from_rounds(&batch_read_ms, params.points);

    write_all(&client, &node_ids, 42.0, settings.read_chunk).await?;
    let mut batch_write_ms = Vec::with_capacity(settings.batch_rounds);
    for _ in 0..settings.batch_rounds {
        let started = Instant::now();
        let count = write_all(&client, &node_ids, 42.0, settings.read_chunk).await?;
        let elapsed = elapsed_ms(started);
        ensure!(count == params.points, "批量写成功数量不一致");
        batch_write_ms.push(elapsed);
    }
    let batch_write = BatchStats::from_rounds(&batch_write_ms, params.points);
    let sample = read_values(&client, &node_ids[..5.min(node_ids.len())]).await?;
    ensure!(
        all_reads_good(&sample, 5.min(node_ids.len())),
        "批量写后抽样回读失败"
    );

    let points: Vec<(String, NodeRef)> = names
        .iter()
        .cloned()
        .zip(node_ids.iter().cloned())
        .collect();
    let local = LocalSet::new();
    let (subscription_create_ms, subscription_first_notify_ms, subscription_change_notify) = local
        .run_until(async {
            collect_subscription_metrics(
                &client,
                &points,
                &first_name,
                &first_node,
                params.points,
                settings.notify_rounds,
            )
            .await
        })
        .await?;

    let multi_client_load = collect_load_metrics(&endpoint, &node_ids, params).await?;
    ensure!(
        multi_client_load.read_latency.samples > 0 && multi_client_load.write_latency.samples > 0,
        "多客户端负载阶段没有产生样本"
    );
    ensure!(
        multi_client_load.errors == 0 && multi_client_load.error_rate == 0.0,
        "多客户端负载存在错误：errors={}, error_rate={}",
        multi_client_load.errors,
        multi_client_load.error_rate
    );

    let _ = client.disconnect().await;
    server.terminate();

    Ok(PerfScenario {
        points: params.points,
        clients: params.clients,
        startup_to_connect_ms,
        namespace_resolve_ms: round3(namespace_resolve_ms),
        browse_only_ms: round3(browse_only_ms),
        browse_discovery_ms: round3(browse_discovery_ms),
        single_read,
        single_write,
        batch_read,
        batch_write,
        subscription_create_ms,
        subscription_first_notify_ms,
        subscription_change_notify,
        multi_client_load,
    })
}

fn rounded_elapsed_ms(started: Instant) -> f64 {
    round3(elapsed_ms(started))
}

fn write_json(path: &Path, report: &PerfReport) -> Result<()> {
    let mut text = serde_json::to_string_pretty(report)?;
    text.push('\n');
    fs::write(path, text).with_context(|| format!("写出 JSON 失败: {}", path.display()))
}

fn csv_escape(value: &str) -> String {
    if value.contains([',', '"', '\n']) {
        format!("\"{}\"", value.replace('"', "\"\""))
    } else {
        value.to_string()
    }
}

fn write_csv(path: &Path, report: &PerfReport) -> Result<()> {
    const HEADER: &str = "schema_version,commit,dirty,generated_at_unix_s,points,clients,startup_to_connect_ms,namespace_resolve_ms,browse_only_ms,browse_discovery_ms,single_read_samples,single_read_avg_ms,single_read_p50_ms,single_read_p95_ms,single_read_max_ms,single_write_samples,single_write_avg_ms,single_write_p50_ms,single_write_p95_ms,single_write_max_ms,batch_read_samples,batch_read_avg_ms,batch_read_p95_ms,batch_read_max_ms,batch_read_points_per_sec,batch_write_samples,batch_write_avg_ms,batch_write_p95_ms,batch_write_max_ms,batch_write_points_per_sec,subscription_create_ms,subscription_first_notify_ms,subscription_change_samples,subscription_change_avg_ms,subscription_change_p95_ms,subscription_change_max_ms,load_clients,load_duration_ms,load_read_batch_points,load_read_attempts,load_read_errors,load_write_attempts,load_write_errors,load_points_read,load_points_written,load_errors,load_error_rate,load_read_ops_per_sec,load_write_ops_per_sec,load_read_points_per_sec,load_write_points_per_sec,load_read_avg_ms,load_read_p95_ms,load_read_max_ms,load_write_avg_ms,load_write_p95_ms,load_write_max_ms";
    let expected_columns = HEADER.split(',').count();
    let mut out = String::new();
    writeln!(&mut out, "{HEADER}")?;
    let metadata = &report.metadata;
    let dirty = match metadata.dirty {
        Some(true) => "true",
        Some(false) => "false",
        None => "",
    };
    for scenario in &report.scenarios {
        let single_read = &scenario.single_read;
        let single_write = &scenario.single_write;
        let batch_read = &scenario.batch_read;
        let batch_write = &scenario.batch_write;
        let change = &scenario.subscription_change_notify;
        let load = &scenario.multi_client_load;
        let row = vec![
            report.schema_version.to_string(),
            csv_escape(&metadata.commit),
            dirty.to_string(),
            metadata.generated_at_unix_s.to_string(),
            scenario.points.to_string(),
            scenario.clients.to_string(),
            fmt3(scenario.startup_to_connect_ms),
            fmt3(scenario.namespace_resolve_ms),
            fmt3(scenario.browse_only_ms),
            fmt3(scenario.browse_discovery_ms),
            single_read.samples.to_string(),
            fmt3(single_read.avg_ms),
            fmt3(single_read.p50_ms),
            fmt3(single_read.p95_ms),
            fmt3(single_read.max_ms),
            single_write.samples.to_string(),
            fmt3(single_write.avg_ms),
            fmt3(single_write.p50_ms),
            fmt3(single_write.p95_ms),
            fmt3(single_write.max_ms),
            batch_read.latency.samples.to_string(),
            fmt3(batch_read.latency.avg_ms),
            fmt3(batch_read.latency.p95_ms),
            fmt3(batch_read.latency.max_ms),
            fmt2(batch_read.points_per_sec),
            batch_write.latency.samples.to_string(),
            fmt3(batch_write.latency.avg_ms),
            fmt3(batch_write.latency.p95_ms),
            fmt3(batch_write.latency.max_ms),
            fmt2(batch_write.points_per_sec),
            fmt3(scenario.subscription_create_ms),
            fmt3(scenario.subscription_first_notify_ms),
            change.samples.to_string(),
            fmt3(change.avg_ms),
            fmt3(change.p95_ms),
            fmt3(change.max_ms),
            load.clients.to_string(),
            fmt3(load.duration_ms),
            load.read_batch_points.to_string(),
            load.read_attempts.to_string(),
            load.read_errors.to_string(),
            load.write_attempts.to_string(),
            load.write_errors.to_string(),
            load.points_read.to_string(),
            load.points_written.to_string(),
            load.errors.to_string(),
            fmt6(load.error_rate),
            fmt2(load.read_ops_per_sec),
            fmt2(load.write_ops_per_sec),
            fmt2(load.read_points_per_sec),
            fmt2(load.write_points_per_sec),
            fmt3(load.read_latency.avg_ms),
            fmt3(load.read_latency.p95_ms),
            fmt3(load.read_latency.max_ms),
            fmt3(load.write_latency.avg_ms),
            fmt3(load.write_latency.p95_ms),
            fmt3(load.write_latency.max_ms),
        ];
        debug_assert_eq!(row.len(), expected_columns);
        writeln!(&mut out, "{}", row.join(","))?;
    }
    fs::write(path, out).with_context(|| format!("写出 CSV 失败: {}", path.display()))
}

fn fmt2(value: f64) -> String {
    format!("{value:.2}")
}

fn fmt3(value: f64) -> String {
    format!("{value:.3}")
}

fn fmt6(value: f64) -> String {
    format!("{value:.6}")
}

fn env_usize(name: &str, default: usize) -> Result<usize> {
    let raw = std::env::var(name).unwrap_or_else(|_| default.to_string());
    raw.trim()
        .parse::<usize>()
        .with_context(|| format!("{name} 不是合法非负整数: {raw:?}"))
}

fn env_usize_list(name: &str, default: &str) -> Result<Vec<usize>> {
    let raw = std::env::var(name).unwrap_or_else(|_| default.to_string());
    let mut values = Vec::new();
    for part in raw
        .split(',')
        .map(str::trim)
        .filter(|part| !part.is_empty())
    {
        let value = part
            .parse::<usize>()
            .with_context(|| format!("{name} 包含非法整数: {part:?}"))?;
        values.push(value);
    }
    ensure!(!values.is_empty(), "{name} 至少需要一个值");
    Ok(values)
}

/// 相对路径以 workspace 根目录为准，保证从仓库根目录执行文档/CI 命令时产物路径一致。
fn resolve_artifact_dir(raw: &str) -> std::path::PathBuf {
    let path = std::path::PathBuf::from(raw);
    if path.is_absolute() {
        return path;
    }
    let workspace_root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(Path::parent)
        .map(Path::to_path_buf)
        .unwrap_or_else(|| std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")));
    workspace_root.join(path)
}

fn unique_temp_dir(label: &str) -> std::path::PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_nanos())
        .unwrap_or(0);
    std::env::temp_dir().join(format!("opcua-perf-{label}-{}-{nanos}", std::process::id()))
}

#[tokio::test]
async fn performance_smoke_outputs_json_and_csv() -> Result<()> {
    let params = PerfParams {
        points: 100,
        clients: 2,
        settings: PerfSettings {
            single_samples: 5,
            batch_rounds: 1,
            notify_rounds: 2,
            load_duration: Duration::from_millis(500),
            read_chunk: 50,
            load_read_batch_points: 20,
        },
    };
    let scenario = run_performance(params).await?;
    ensure!(
        scenario.points == 100 && scenario.clients == 2,
        "场景字段不一致"
    );
    ensure!(
        scenario.multi_client_load.errors == 0,
        "多客户端冒烟出现错误"
    );
    ensure!(
        scenario.multi_client_load.read_attempts > 0
            && scenario.multi_client_load.write_attempts > 0,
        "多客户端冒烟没有采样"
    );

    let report = PerfReport {
        schema_version: PERF_SCHEMA_VERSION,
        metadata: collect_metadata(),
        config: RunConfigDoc::from_settings(params.settings),
        scenarios: vec![scenario],
    };
    let dir = unique_temp_dir("smoke");
    fs::create_dir_all(&dir)?;
    let json_path = dir.join("performance.json");
    let csv_path = dir.join("performance.csv");
    write_json(&json_path, &report)?;
    write_csv(&csv_path, &report)?;

    let json_text = fs::read_to_string(&json_path)?;
    let value: serde_json::Value = serde_json::from_str(&json_text)?;
    ensure!(
        value["schema_version"] == PERF_SCHEMA_VERSION,
        "JSON schema_version 不一致"
    );
    ensure!(
        value["scenarios"].as_array().map(Vec::len) == Some(1),
        "JSON 场景数量不一致"
    );
    ensure!(value["scenarios"][0]["points"] == 100, "JSON points 不一致");
    let csv_text = fs::read_to_string(&csv_path)?;
    let lines: Vec<&str> = csv_text.lines().collect();
    ensure!(lines.len() == 2, "CSV 行数不正确: {}", lines.len());
    let header_columns = lines[0].split(',').count();
    ensure!(
        lines[1].split(',').count() == header_columns,
        "CSV 列数不一致: header={header_columns}, row={}",
        lines[1].split(',').count()
    );
    let _ = fs::remove_dir_all(&dir);
    Ok(())
}

#[tokio::test]
#[ignore = "手动执行：采集 1k/10k 端到端性能基线并输出 JSON/CSV"]
async fn performance_baseline() -> Result<()> {
    let points_list = env_usize_list("PERF_POINTS", "1000,10000")?;
    let clients_list = env_usize_list("PERF_CLIENTS", "5")?;
    let settings = PerfSettings {
        single_samples: env_usize("PERF_SINGLE_SAMPLES", 50)?,
        batch_rounds: env_usize("PERF_BATCH_ROUNDS", 5)?,
        notify_rounds: env_usize("PERF_NOTIFY_ROUNDS", 10)?,
        load_duration: Duration::from_millis(env_usize("PERF_LOAD_MS", 3000)? as u64),
        read_chunk: env_usize("PERF_READ_CHUNK", DEFAULT_READ_CHUNK)?,
        load_read_batch_points: env_usize(
            "PERF_LOAD_BATCH_POINTS",
            DEFAULT_LOAD_READ_BATCH_POINTS,
        )?,
    };
    ensure!(
        settings.single_samples > 0,
        "PERF_SINGLE_SAMPLES 必须大于 0"
    );
    ensure!(settings.batch_rounds > 0, "PERF_BATCH_ROUNDS 必须大于 0");
    ensure!(settings.notify_rounds > 0, "PERF_NOTIFY_ROUNDS 必须大于 0");
    ensure!(!settings.load_duration.is_zero(), "PERF_LOAD_MS 必须大于 0");
    ensure!(settings.read_chunk > 0, "PERF_READ_CHUNK 必须大于 0");
    ensure!(
        settings.load_read_batch_points > 0,
        "PERF_LOAD_BATCH_POINTS 必须大于 0"
    );

    let metadata = collect_metadata();
    let mut scenarios = Vec::with_capacity(points_list.len() * clients_list.len());
    for points in &points_list {
        for clients in &clients_list {
            let params = PerfParams {
                points: *points,
                clients: *clients,
                settings,
            };
            let scenario = run_performance(params).await?;
            println!(
                "[perf] points={} clients={} startup={:.3}ms browse={:.3}ms single_read_avg={:.3}ms single_write_avg={:.3}ms batch_read_avg={:.3}ms({:.0} pts/s) batch_write_avg={:.3}ms({:.0} pts/s) sub_first={:.3}ms sub_change_avg={:.3}ms load_read_ops/s={:.1} load_write_ops/s={:.1} load_error_rate={:.6}",
                scenario.points,
                scenario.clients,
                scenario.startup_to_connect_ms,
                scenario.browse_discovery_ms,
                scenario.single_read.avg_ms,
                scenario.single_write.avg_ms,
                scenario.batch_read.latency.avg_ms,
                scenario.batch_read.points_per_sec,
                scenario.batch_write.latency.avg_ms,
                scenario.batch_write.points_per_sec,
                scenario.subscription_first_notify_ms,
                scenario.subscription_change_notify.avg_ms,
                scenario.multi_client_load.read_ops_per_sec,
                scenario.multi_client_load.write_ops_per_sec,
                scenario.multi_client_load.error_rate,
            );
            scenarios.push(scenario);
        }
    }

    let report = PerfReport {
        schema_version: PERF_SCHEMA_VERSION,
        metadata,
        config: RunConfigDoc::from_settings(settings),
        scenarios,
    };
    let artifact_dir = std::env::var("PERF_ARTIFACT_DIR")
        .ok()
        .filter(|value| !value.trim().is_empty())
        .map(|raw| resolve_artifact_dir(&raw));
    if let Some(dir) = artifact_dir {
        fs::create_dir_all(&dir)
            .with_context(|| format!("创建性能产物目录失败: {}", dir.display()))?;
        let json_path = dir.join("performance.json");
        let csv_path = dir.join("performance.csv");
        write_json(&json_path, &report)?;
        write_csv(&csv_path, &report)?;
        println!(
            "[perf] 已写出 {} 与 {}",
            json_path.display(),
            csv_path.display()
        );
    } else {
        println!("{}", serde_json::to_string_pretty(&report)?);
    }
    Ok(())
}
