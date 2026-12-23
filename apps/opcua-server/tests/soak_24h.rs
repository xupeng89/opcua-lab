//! 24 小时混合 Soak：稳定订阅、批量读取、低频写入、周期断网恢复、Server 重启与增量热更新。
//!
//! 默认时长 24 小时，标记为 `#[ignore]`，只用于手动/Windows 夜间任务，不进入每次 PR：
//!
//! ```text
//! SOAK24_SECS=86400 cargo test -p opcua-server --test soak_24h soak_24h_mixed -- --ignored --nocapture --test-threads=1
//! ```
//!
//! 可通过 `SOAK24_*` 环境变量缩短时长做冒烟验证；`scripts/run_soak_24h.ps1` 负责 Windows
//! 执行、1 Hz CPU/RSS 采样和证据归档。测试使用临时端口与临时配置，不触碰本地
//! `config/`，也不影响正在运行的 Server。

mod common;

use anyhow::{Context, Result, bail, ensure};
use comm_core::PointQuality;
use comm_opcua::{
    client::{
        ClientHandle, SubscriptionOptions, browse_objects, read_values, resolve_namespace,
        write_values,
    },
    managed::{ConnectionEvent, ManagedConnection, run_managed_connection},
    reliability::ReliabilitySettings,
    security::SecuritySettings,
};
use common::{TempConfig, bind_ephemeral, disconnect, free_port, spawn_server, wait_connectable};
use open62541::{AsyncClient, ua};
use std::{
    collections::HashSet,
    fs::{self, File, OpenOptions},
    io::Write as _,
    net::TcpListener,
    path::{Path, PathBuf},
    process::Child,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt},
    sync::mpsc,
    task::LocalSet,
    time::{sleep, timeout},
};

const NAMESPACE_URI: &str = "urn:dtsp:opcua:lab";
const READ_CHUNK: usize = 500;
const SPARE_POINT_ID: &str = "HotSpare";
const SPARE_POINT_PATH: &str = "Process.HotSpare";
/// Soak 聚焦长时稳定性而非陈旧判定；静态点位默认 10s 后会按设计变为 Uncertain。
const SOAK_STALE_AFTER_MS: u64 = 7 * 24 * 60 * 60 * 1000;

const MANAGED_RELIABILITY: ReliabilitySettings = ReliabilitySettings {
    connect_timeout: Duration::from_secs(3),
    probe_timeout: Duration::from_secs(1),
    heartbeat_interval: Duration::from_secs(1),
    heartbeat_timeout: Duration::from_millis(500),
    max_heartbeat_failures: 2,
    stale_after: comm_core::FreshnessPolicy::DEFAULT,
    session_recovery: Duration::from_secs(3),
};

#[derive(Clone, Copy)]
struct SoakConfig {
    seconds: u64,
    points: usize,
    fault_interval: Duration,
    network_fault: Duration,
    read_interval: Duration,
    write_interval: Duration,
    progress_interval: Duration,
}

impl SoakConfig {
    fn from_env() -> Result<Self> {
        let seconds = env_u64("SOAK24_SECS", 86_400)?;
        let points = usize::try_from(env_u64("SOAK24_POINTS", 1_000)?)
            .context("SOAK24_POINTS 超出平台 usize 范围")?;
        ensure!(seconds > 0, "SOAK24_SECS 必须大于 0");
        ensure!(points > 0, "SOAK24_POINTS 必须大于 0");
        let fault_interval = Duration::from_secs(env_u64("SOAK24_FAULT_INTERVAL_SECS", 10_800)?);
        let network_fault = Duration::from_secs(env_u64("SOAK24_NETWORK_FAULT_SECS", 15)?);
        let read_interval = Duration::from_secs(env_u64("SOAK24_READ_INTERVAL_SECS", 5)?);
        let write_interval = Duration::from_secs(env_u64("SOAK24_WRITE_INTERVAL_SECS", 30)?);
        let progress_interval = Duration::from_secs(env_u64("SOAK24_PROGRESS_SECS", 600)?);
        ensure!(
            fault_interval > Duration::ZERO,
            "SOAK24_FAULT_INTERVAL_SECS 必须大于 0"
        );
        ensure!(
            network_fault > Duration::ZERO,
            "SOAK24_NETWORK_FAULT_SECS 必须大于 0"
        );
        ensure!(
            read_interval > Duration::ZERO,
            "SOAK24_READ_INTERVAL_SECS 必须大于 0"
        );
        ensure!(
            write_interval > Duration::ZERO,
            "SOAK24_WRITE_INTERVAL_SECS 必须大于 0"
        );
        ensure!(
            progress_interval > Duration::ZERO,
            "SOAK24_PROGRESS_SECS 必须大于 0"
        );
        Ok(Self {
            seconds,
            points,
            fault_interval,
            network_fault,
            read_interval,
            write_interval,
            progress_interval,
        })
    }
}

fn env_u64(name: &str, default: u64) -> Result<u64> {
    match std::env::var(name) {
        Ok(value) if !value.trim().is_empty() => value
            .trim()
            .parse::<u64>()
            .with_context(|| format!("{name}={value} 不是有效整数")),
        _ => Ok(default),
    }
}

fn unix_millis() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
}

/// 生成扁平点位配置；`with_spare` 时额外挂一个 `HotSpare` 点位，用于增量热更新增删。
fn points_toml(count: usize, with_spare: bool) -> String {
    let mut toml = String::from(
        r#"[[objects]]
id = "Process"
browse_name = "Process"
display_name = "Soak 24h Process"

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
    if with_spare {
        toml.push_str(&format!(
            r#"[[points]]
id = "{SPARE_POINT_ID}"
parent = "Process"
browse_name = "{SPARE_POINT_ID}"
display_name = "Hot Spare"
data_type = "double"
initial_value = 1.5
access = "read_write"

"#
        ));
    }
    toml
}

fn server_toml(port: u16) -> String {
    let mut config = common::server_toml(port);
    config.push_str(&format!(
        "\n[connections.opcua.reliability]\nstale_after_ms = {SOAK_STALE_AFTER_MS}\n"
    ));
    config
}

/// 把事件日志、PID 与配置路径写到外部指定目录；未设置 `SOAK24_ARTIFACT_DIR` 时仅打印。
struct Artifacts {
    dir: Option<PathBuf>,
    events: Option<File>,
}

impl Artifacts {
    fn new() -> Result<Self> {
        let dir = match std::env::var("SOAK24_ARTIFACT_DIR") {
            Ok(value) if !value.trim().is_empty() => Some(PathBuf::from(value)),
            _ => None,
        };
        let events = match &dir {
            Some(dir) => {
                fs::create_dir_all(dir)
                    .with_context(|| format!("创建 Soak 证据目录失败: {}", dir.display()))?;
                Some(
                    OpenOptions::new()
                        .create(true)
                        .append(true)
                        .open(dir.join("events.log"))
                        .context("打开 events.log 失败")?,
                )
            }
            None => None,
        };
        Ok(Self { dir, events })
    }

    fn event(&mut self, message: &str) {
        let line = format!("ts_unix_ms={} {message}", unix_millis());
        println!("[soak24] {line}");
        if let Some(file) = self.events.as_mut() {
            let _ = writeln!(file, "{line}");
            let _ = file.flush();
        }
    }

    fn write_text(&mut self, name: &str, content: &str) -> Result<()> {
        if let Some(dir) = &self.dir {
            fs::write(dir.join(name), content).with_context(|| format!("写入 {name} 失败"))?;
        }
        Ok(())
    }

    fn write_server_pid(&mut self, pid: u32) -> Result<()> {
        self.write_text("server.pid", &format!("{pid}\n"))
    }
}

struct RunningServer {
    child: Option<Child>,
}

impl RunningServer {
    fn start(config_dir: &Path, artifacts: &mut Artifacts) -> Result<Self> {
        let child = spawn_server(config_dir)?;
        artifacts.write_server_pid(child.id())?;
        Ok(Self { child: Some(child) })
    }

    fn stop(&mut self, artifacts: &mut Artifacts) {
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
        let _ = artifacts.write_server_pid(0);
    }

    fn restart(&mut self, config_dir: &Path, artifacts: &mut Artifacts) -> Result<()> {
        self.stop(artifacts);
        let child = spawn_server(config_dir)?;
        artifacts.write_server_pid(child.id())?;
        self.child = Some(child);
        Ok(())
    }
}

impl Drop for RunningServer {
    fn drop(&mut self) {
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

/// 可冻结的 TCP 代理：冻结期间保持连接不断开但停止转发，用于模拟周期断网/恢复。
struct FreezeProxy {
    port: u16,
    frozen: Arc<AtomicBool>,
}

impl FreezeProxy {
    fn start(target_port: u16) -> Result<Self> {
        let (port, listener) = bind_ephemeral().context("绑定 Soak 代理端口失败")?;
        listener.set_nonblocking(true)?;
        let frozen = Arc::new(AtomicBool::new(false));
        let thread_frozen = Arc::clone(&frozen);
        std::thread::spawn(move || {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("创建 Soak 代理 runtime 失败");
            if let Err(error) = runtime.block_on(run_proxy(listener, target_port, thread_frozen)) {
                eprintln!("[soak24-proxy] 退出: {error:#}");
            }
        });
        Ok(Self { port, frozen })
    }

    fn set_frozen(&self, value: bool) {
        self.frozen.store(value, Ordering::SeqCst);
    }
}

async fn run_proxy(listener: TcpListener, target_port: u16, frozen: Arc<AtomicBool>) -> Result<()> {
    let listener = tokio::net::TcpListener::from_std(listener).context("创建代理监听失败")?;
    loop {
        let (client, _) = listener.accept().await.context("代理 accept 失败")?;
        let Ok(server) = tokio::net::TcpStream::connect(("127.0.0.1", target_port)).await else {
            continue;
        };
        let (client_read, client_write) = client.into_split();
        let (server_read, server_write) = server.into_split();
        tokio::spawn(pump(client_read, server_write, Arc::clone(&frozen)));
        tokio::spawn(pump(server_read, client_write, frozen.clone()));
    }
}

async fn pump<R, W>(mut src: R, mut dst: W, frozen: Arc<AtomicBool>)
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    let mut buffer = vec![0u8; 8192];
    loop {
        while frozen.load(Ordering::SeqCst) {
            sleep(Duration::from_millis(20)).await;
        }
        match src.read(&mut buffer).await {
            Ok(0) | Err(_) => break,
            Ok(n) => {
                while frozen.load(Ordering::SeqCst) {
                    sleep(Duration::from_millis(20)).await;
                }
                if dst.write_all(&buffer[..n]).await.is_err() {
                    break;
                }
            }
        }
    }
    let _ = dst.shutdown().await;
}

#[derive(Default)]
struct Stats {
    connected: u64,
    disconnected: u64,
    recovering: u64,
    good_updates: u64,
    bad_updates: u64,
    reads: u64,
    read_points: u64,
    writes: u64,
    worker_reconnects: u64,
    network_faults: u64,
    reload_faults: u64,
    restart_faults: u64,
    connected_now: bool,
}

impl Stats {
    fn observe(&mut self, event: &ConnectionEvent) {
        match event {
            ConnectionEvent::Connected { .. } => {
                self.connected += 1;
                self.connected_now = true;
            }
            ConnectionEvent::Disconnected { .. } => {
                self.disconnected += 1;
                self.connected_now = false;
            }
            ConnectionEvent::Recovering { .. } => {
                self.recovering += 1;
                self.connected_now = false;
            }
            ConnectionEvent::PointUpdate { update, .. } => {
                if update.quality == PointQuality::Good {
                    self.good_updates += 1;
                } else {
                    self.bad_updates += 1;
                }
            }
            ConnectionEvent::Sessions { .. } => {}
        }
    }

    fn drain(&mut self, rx: &mut mpsc::UnboundedReceiver<ConnectionEvent>) {
        while let Ok(event) = rx.try_recv() {
            self.observe(&event);
        }
    }

    fn summary(&self, elapsed: Duration, spare_present: bool) -> String {
        format!(
            "elapsed_s={} reads={} read_points={} writes={} good_updates={} bad_updates={} \
             connected={} disconnected={} recovering={} worker_reconnects={} \
             network_faults={} reload_faults={} restart_faults={} spare_present={spare_present}",
            elapsed.as_secs(),
            self.reads,
            self.read_points,
            self.writes,
            self.good_updates,
            self.bad_updates,
            self.connected,
            self.disconnected,
            self.recovering,
            self.worker_reconnects,
            self.network_faults,
            self.reload_faults,
            self.restart_faults,
        )
    }
}

struct Worker {
    client: ClientHandle,
    ns: u16,
    base_nodes: Vec<ua::NodeId>,
}

impl Worker {
    async fn connect(endpoint: &str, count: usize, spare_present: bool) -> Result<Self> {
        let client = wait_connectable(endpoint).await?;
        let ns = resolve_namespace(&client, NAMESPACE_URI).await?;
        let mut discovered = browse_objects(&client, ns).await?;
        discovered.remove("ClientSessionCount");
        let expected = count + usize::from(spare_present);
        ensure!(
            discovered.len() == expected,
            "发现点位数量不一致: 实际 {}，期望 {expected}",
            discovered.len()
        );
        let mut base_nodes = Vec::with_capacity(count);
        for index in 0..count {
            let key = format!("Process.P{index}");
            let node = discovered
                .remove(&key)
                .with_context(|| format!("缺少点位 {key}"))?;
            base_nodes.push(node);
        }
        if spare_present {
            ensure!(
                discovered.remove(SPARE_POINT_PATH).is_some(),
                "配置包含 HotSpare 但未发现 {SPARE_POINT_PATH}"
            );
        }
        ensure!(discovered.is_empty(), "发现未预期点位: {discovered:?}");
        Ok(Self {
            client,
            ns,
            base_nodes,
        })
    }

    async fn reconnect(self, endpoint: &str, count: usize, spare_present: bool) -> Result<Self> {
        disconnect(self.client).await;
        Self::connect(endpoint, count, spare_present).await
    }

    async fn has_spare(&self, expected: bool) -> Result<()> {
        let mut discovered = browse_objects(&self.client, self.ns).await?;
        discovered.remove("ClientSessionCount");
        ensure!(
            discovered.contains_key(SPARE_POINT_PATH) == expected,
            "HotSpare 存在性不符合预期（期望 {expected}，实际 {}）",
            discovered.contains_key(SPARE_POINT_PATH)
        );
        Ok(())
    }
}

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

async fn wait_initial_subscription(
    rx: &mut mpsc::UnboundedReceiver<ConnectionEvent>,
    stats: &mut Stats,
    count: usize,
    budget: Duration,
) -> Result<()> {
    let expected: HashSet<String> = (0..count)
        .map(|index| format!("Process.P{index}"))
        .collect();
    let mut seen = HashSet::new();
    let deadline = Instant::now() + budget;
    while seen.len() < count {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            bail!("等待订阅初始值超时: 已收到 {}/{}", seen.len(), count);
        }
        let event = timeout(remaining, rx.recv())
            .await
            .context("等待订阅初始值超时")?
            .context("托管连接事件通道提前关闭")?;
        stats.observe(&event);
        if let ConnectionEvent::PointUpdate { update, .. } = event
            && update.quality == PointQuality::Good
            && expected.contains(&update.point_id)
        {
            seen.insert(update.point_id);
        }
    }
    ensure!(stats.connected > 0, "订阅初始值到达前未观察到 Connected");
    Ok(())
}

async fn wait_subscription_value(
    rx: &mut mpsc::UnboundedReceiver<ConnectionEvent>,
    stats: &mut Stats,
    point_id: &str,
    expected: f64,
    budget: Duration,
) -> Result<()> {
    let deadline = Instant::now() + budget;
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            bail!("等待订阅变化通知超时: {point_id}={expected:.3}");
        }
        let event = timeout(remaining, rx.recv())
            .await
            .with_context(|| format!("等待订阅变化通知超时: {point_id}={expected:.3}"))?
            .context("托管连接事件通道提前关闭")?;
        stats.observe(&event);
        if let ConnectionEvent::PointUpdate { update, .. } = &event
            && update.point_id == point_id
            && update.quality == PointQuality::Good
            && update
                .value
                .as_deref()
                .and_then(|value| value.parse::<f64>().ok())
                .is_some_and(|value| (value - expected).abs() < 0.001)
        {
            return Ok(());
        }
    }
}

async fn write_and_verify_subscription(
    worker: &Worker,
    rx: &mut mpsc::UnboundedReceiver<ConnectionEvent>,
    stats: &mut Stats,
    point_index: usize,
    value: f64,
    budget: Duration,
) -> Result<()> {
    let node = worker
        .base_nodes
        .get(point_index)
        .with_context(|| format!("写入点位索引 {point_index} 越界"))?;
    let writes = write_values(
        &worker.client,
        &[(
            node.clone(),
            ua::DataValue::new(ua::Variant::scalar(ua::Double::new(value))),
        )],
    )
    .await?;
    ensure!(writes[0].status.is_good(), "写入 P{point_index} 失败");
    let point_id = format!("Process.P{point_index}");
    wait_subscription_value(rx, stats, &point_id, value, budget).await?;

    let readback = read_values(&worker.client, std::slice::from_ref(node)).await?;
    ensure!(
        readback[0]
            .status
            .as_ref()
            .is_none_or(|status| status.is_good()),
        "回读 P{point_index} 失败"
    );
    stats.writes += 1;
    Ok(())
}

async fn wait_until_connected(
    rx: &mut mpsc::UnboundedReceiver<ConnectionEvent>,
    stats: &mut Stats,
    budget: Duration,
) -> Result<()> {
    let deadline = Instant::now() + budget;
    loop {
        stats.drain(rx);
        if stats.connected_now {
            return Ok(());
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            bail!("等待托管连接恢复 Connected 超时");
        }
        match timeout(remaining.min(Duration::from_millis(200)), rx.recv()).await {
            Ok(Some(event)) => stats.observe(&event),
            Ok(None) => bail!("托管连接事件通道提前关闭"),
            Err(_) => {}
        }
    }
}

async fn wait_disconnected(
    rx: &mut mpsc::UnboundedReceiver<ConnectionEvent>,
    stats: &mut Stats,
    before: u64,
    budget: Duration,
) -> Result<()> {
    let deadline = Instant::now() + budget;
    loop {
        stats.drain(rx);
        if stats.disconnected > before {
            return Ok(());
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            bail!("等待托管连接检测到断线超时");
        }
        match timeout(remaining.min(Duration::from_millis(200)), rx.recv()).await {
            Ok(Some(event)) => stats.observe(&event),
            Ok(None) => bail!("托管连接事件通道提前关闭"),
            Err(_) => {}
        }
    }
}

fn write_points_atomic(path: &Path, content: &str) -> Result<()> {
    let tmp = path.with_extension(format!("toml.tmp.{}", std::process::id()));
    fs::write(&tmp, content).with_context(|| format!("写入临时配置失败: {}", tmp.display()))?;
    fs::rename(&tmp, path).with_context(|| format!("替换点位配置失败: {}", path.display()))?;
    Ok(())
}

async fn wait_log_line(
    path: &Path,
    from_offset: u64,
    needle: &str,
    budget: Duration,
) -> Result<String> {
    let deadline = Instant::now() + budget;
    loop {
        if let Ok(bytes) = fs::read(path)
            && bytes.len() as u64 > from_offset
        {
            let text = String::from_utf8_lossy(&bytes[from_offset as usize..]);
            if let Some(line) = text.lines().find(|line| line.contains(needle)) {
                return Ok(line.to_owned());
            }
        }
        if Instant::now() >= deadline {
            bail!("等待 Server 日志出现 `{needle}` 超时");
        }
        sleep(Duration::from_millis(100)).await;
    }
}

#[tokio::test]
#[ignore = "手动执行：24 小时混合 Soak（Windows 计划见 scripts/run_soak_24h.ps1）"]
async fn soak_24h_mixed() -> Result<()> {
    let config = SoakConfig::from_env()?;
    let mut artifacts = Artifacts::new()?;
    artifacts.event(&format!(
        "phase=start points={} duration_s={} fault_interval_s={} network_fault_s={} \
         read_interval_s={} write_interval_s={} progress_interval_s={}",
        config.points,
        config.seconds,
        config.fault_interval.as_secs(),
        config.network_fault.as_secs(),
        config.read_interval.as_secs(),
        config.write_interval.as_secs(),
        config.progress_interval.as_secs(),
    ));

    let server_port = free_port()?;
    let proxy = FreezeProxy::start(server_port)?;
    let endpoint = format!("opc.tcp://127.0.0.1:{}", proxy.port);
    let config_dir = TempConfig::write(
        server_port,
        &server_toml(server_port),
        &points_toml(config.points, false),
    )?;
    let points_path = config_dir.dir().join("config").join("points.toml");
    let server_log = config_dir.dir().join("server.log");
    artifacts.write_text(
        "config_dir.txt",
        &format!("{}\n", config_dir.dir().display()),
    )?;
    artifacts.write_text("points_initial.toml", &points_toml(config.points, false))?;

    let mut server = RunningServer::start(config_dir.dir(), &mut artifacts)?;
    artifacts.event(&format!(
        "phase=server_started server_port={server_port} proxy_port={} config_dir={}",
        proxy.port,
        config_dir.dir().display()
    ));

    let local = LocalSet::new();
    local
        .run_until(async {
            let mut worker = Worker::connect(&endpoint, config.points, false).await?;
            let (event_tx, mut event_rx) = mpsc::unbounded_channel();
            let managed = ManagedConnection {
                id: "soak24".into(),
                endpoint: endpoint.clone(),
                namespace_uris: vec![NAMESPACE_URI.into()],
                namespace_aliases: Default::default(),
                subscription: SubscriptionOptions::default(),
                reliability: MANAGED_RELIABILITY,
                security: SecuritySettings::default(),
                discovery: None,
            };
            let managed_handle = tokio::task::spawn_local(run_managed_connection(managed, event_tx));
            let mut stats = Stats::default();
            wait_initial_subscription(
                &mut event_rx,
                &mut stats,
                config.points,
                Duration::from_secs(120),
            )
            .await?;
            artifacts.event(&format!(
                "phase=initial_subscription_ready points={}",
                config.points
            ));

            let started = Instant::now();
            let duration = Duration::from_secs(config.seconds);
            let mut next_fault_at = config.fault_interval;
            let mut fault_cycle = 0u64;
            let mut next_read_at = Instant::now();
            let mut next_write_at = Instant::now();
            let mut next_progress_at = config.progress_interval;
            let mut write_sequence = 0u64;
            let mut spare_present = false;
            let mut write_index = 0usize;

            while started.elapsed() < duration {
                let elapsed = started.elapsed();

                if elapsed >= next_fault_at {
                    let kind = fault_cycle % 3;
                    fault_cycle += 1;
                    next_fault_at = config.fault_interval * (fault_cycle as u32 + 1);
                    match kind {
                        0 => {
                            artifacts.event(&format!(
                                "fault_begin kind=network freeze_s={}",
                                config.network_fault.as_secs()
                            ));
                            let connected_before = stats.connected;
                            let outage_before = stats.disconnected + stats.recovering;
                            proxy.set_frozen(true);
                            let freeze_until = Instant::now() + config.network_fault;
                            while Instant::now() < freeze_until {
                                stats.drain(&mut event_rx);
                                sleep(Duration::from_millis(100)).await;
                            }
                            proxy.set_frozen(false);
                            artifacts.event("fault_step kind=network unfrozen");
                            worker = worker
                                .reconnect(&endpoint, config.points, spare_present)
                                .await?;
                            stats.worker_reconnects += 1;
                            wait_until_connected(
                                &mut event_rx,
                                &mut stats,
                                Duration::from_secs(60),
                            )
                            .await?;
                            ensure!(
                                stats.disconnected + stats.recovering > outage_before,
                                "网络冻结未触发连接断线/恢复检测"
                            );
                            ensure!(
                                stats.connected > connected_before,
                                "网络恢复后未重新观察到 Connected"
                            );
                            write_sequence += 1;
                            let value = 10_000.0 + write_sequence as f64;
                            write_and_verify_subscription(
                                &worker,
                                &mut event_rx,
                                &mut stats,
                                0,
                                value,
                                Duration::from_secs(30),
                            )
                            .await?;
                            stats.network_faults += 1;
                            artifacts.event(&format!(
                                "fault_end kind=network recovered=true {}",
                                stats.summary(started.elapsed(), spare_present)
                            ));
                        }
                        1 => {
                            artifacts.event("fault_begin kind=reload");
                            let connected_before = stats.connected;
                            let disconnected_before = stats.disconnected;
                            let recovering_before = stats.recovering;
                            let log_offset = fs::metadata(&server_log).map(|m| m.len()).unwrap_or(0);
                            spare_present = !spare_present;
                            write_points_atomic(
                                &points_path,
                                &points_toml(config.points, spare_present),
                            )?;
                            let line = wait_log_line(
                                &server_log,
                                log_offset,
                                "点位配置已增量应用",
                                Duration::from_secs(30),
                            )
                            .await?;
                            ensure!(
                                line.contains("会话与订阅保持"),
                                "热重载日志不符合预期: {line}"
                            );
                            wait_until_connected(
                                &mut event_rx,
                                &mut stats,
                                Duration::from_secs(1),
                            )
                            .await?;
                            stats.drain(&mut event_rx);
                            ensure!(
                                stats.connected == connected_before
                                    && stats.disconnected == disconnected_before
                                    && stats.recovering == recovering_before,
                                "增量热重载期间不应发生重连"
                            );
                            worker.has_spare(spare_present).await?;
                            write_sequence += 1;
                            let value = 20_000.0 + write_sequence as f64;
                            write_and_verify_subscription(
                                &worker,
                                &mut event_rx,
                                &mut stats,
                                1 % config.points,
                                value,
                                Duration::from_secs(15),
                            )
                            .await?;
                            stats.reload_faults += 1;
                            artifacts.event(&format!(
                                "fault_end kind=reload incremental=true spare_present={spare_present} {}",
                                stats.summary(started.elapsed(), spare_present)
                            ));
                        }
                        _ => {
                            artifacts.event("fault_begin kind=restart");
                            let disconnected_before = stats.disconnected;
                            let connected_before = stats.connected;
                            server.stop(&mut artifacts);
                            wait_disconnected(
                                &mut event_rx,
                                &mut stats,
                                disconnected_before,
                                Duration::from_secs(15),
                            )
                            .await?;
                            sleep(Duration::from_secs(1)).await;
                            server.restart(config_dir.dir(), &mut artifacts)?;
                            wait_until_connected(
                                &mut event_rx,
                                &mut stats,
                                Duration::from_secs(30),
                            )
                            .await?;
                            ensure!(
                                stats.connected > connected_before,
                                "Server 重启后未重新观察到 Connected"
                            );
                            worker = worker
                                .reconnect(&endpoint, config.points, spare_present)
                                .await?;
                            stats.worker_reconnects += 1;
                            write_sequence += 1;
                            let value = 30_000.0 + write_sequence as f64;
                            write_and_verify_subscription(
                                &worker,
                                &mut event_rx,
                                &mut stats,
                                2 % config.points,
                                value,
                                Duration::from_secs(30),
                            )
                            .await?;
                            stats.restart_faults += 1;
                            artifacts.event(&format!(
                                "fault_end kind=restart recovered=true {}",
                                stats.summary(started.elapsed(), spare_present)
                            ));
                        }
                    }
                    continue;
                }

                let now = Instant::now();
                if now >= next_read_at {
                    let read_count = read_all(&worker.client, &worker.base_nodes).await?;
                    ensure!(read_count == config.points, "批量读成功数量不一致");
                    stats.reads += 1;
                    stats.read_points += read_count as u64;
                    next_read_at = Instant::now() + config.read_interval;
                }

                let now = Instant::now();
                if now >= next_write_at {
                    write_sequence += 1;
                    let value = 1_000.0 + write_sequence as f64;
                    let index = write_index % config.points;
                    write_and_verify_subscription(
                        &worker,
                        &mut event_rx,
                        &mut stats,
                        index,
                        value,
                        Duration::from_secs(15),
                    )
                    .await?;
                    write_index += 1;
                    next_write_at = Instant::now() + config.write_interval;
                }

                if started.elapsed() >= next_progress_at {
                    artifacts.event(&format!(
                        "phase=progress {}",
                        stats.summary(started.elapsed(), spare_present)
                    ));
                    next_progress_at += config.progress_interval;
                }

                stats.drain(&mut event_rx);
                sleep(Duration::from_millis(100)).await;
            }

            // 收尾前再做一次真实写入-订阅往返，确认运行结束时链路仍可用。
            write_sequence += 1;
            let final_value = 40_000.0 + write_sequence as f64;
            write_and_verify_subscription(
                &worker,
                &mut event_rx,
                &mut stats,
                0,
                final_value,
                Duration::from_secs(15),
            )
            .await?;

            artifacts.event(&format!(
                "phase=complete {}",
                stats.summary(started.elapsed(), spare_present)
            ));
            println!(
                "[24h混合SOAK] 完成 {}s：读 {} 次（{} 点次），写 {} 次，订阅通知 Good/Bad={}/{}，连接/断线/恢复={}/{}/{}，失败注入 network/reload/restart={}/{}/{}",
                started.elapsed().as_secs(),
                stats.reads,
                stats.read_points,
                stats.writes,
                stats.good_updates,
                stats.bad_updates,
                stats.connected,
                stats.disconnected,
                stats.recovering,
                stats.network_faults,
                stats.reload_faults,
                stats.restart_faults
            );

            disconnect(worker.client).await;
            server.stop(&mut artifacts);
            drop(event_rx);
            timeout(Duration::from_secs(15), managed_handle)
                .await
                .context("结束后托管连接任务未退出")?
                .context("托管连接任务 JoinError")?;
            Ok::<_, anyhow::Error>(())
        })
        .await?;

    Ok(())
}
