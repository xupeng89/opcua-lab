//! T6.3 多客户端并发读写订阅与故障组合场景。
//!
//! 默认测试覆盖 1 与 5 个客户端并发读写订阅、写入顺序、订阅通知顺序与结束后会话清理；
//! 完整故障组合场景标记为 `#[ignore]`，用于手动按 5/20 客户端执行（默认 20）：
//!
//! ```text
//! cargo test -p opcua-server --test multi_client -- --nocapture
//! MC_CLIENTS=20 MC_ARTIFACT_DIR=/tmp/mc-artifacts \
//!   cargo test -p opcua-server --test multi_client multi_client_fault_combo -- --ignored --nocapture --test-threads=1
//! ```
//!
//! 完整场景使用 Basic256Sha256/SignAndEncrypt 真实 opcua-server，并依次注入：
//! 单客户端正常断开、单客户端网络冻结（慢消费者/停读）、增量热更新、证书轮换、
//! 客户端异常退出（无 CloseSession 直接丢弃连接），最后重启 Server。每个阶段验证
//! 其余客户端持续读写、订阅恢复、每写入者通知顺序不回退，结束后验证会话清理。
//! 资源曲线由测试内 1 Hz 采样写入 `resources.csv`，与 T6.4/PointStore Criterion 基准分开。

mod common;

use anyhow::{Context, Result, bail, ensure};
use comm_core::PointQuality;
use comm_opcua::{
    SESSION_COUNT_NODE_ID,
    client::{
        ClientHandle as ConnectionHandle, SubscriptionOptions, browse_objects, read_values,
        resolve_namespace, write_values,
    },
    managed::{ConnectionEvent, ManagedConnection, run_managed_connection},
    reliability::ReliabilitySettings,
    security::{SecurityMode, SecurityPolicy, SecuritySettings},
};
use common::{
    TempConfig, bind_ephemeral, free_port, make_certificate, spawn_server, wait_connectable_with,
};
use open62541::{AsyncClient, ua};
use std::{
    collections::{HashMap, HashSet},
    fs::{self, File},
    io::Write as _,
    net::TcpListener,
    path::{Path, PathBuf},
    process::Child,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt},
    sync::{mpsc, watch},
    task::{JoinHandle, LocalSet},
    time::{MissedTickBehavior, interval, sleep, timeout},
};

const NAMESPACE_URI: &str = "urn:dtsp:opcua:lab";
const POINT_PREFIX: &str = "Process.P";
const PING_PATH: &str = "Process.Ping";
const SPARE_ID: &str = "HotSpare";
const SPARE_PATH: &str = "Process.HotSpare";
const READ_CHUNK: usize = 500;
const VALUE_STRIDE: u64 = 1_000_000;
/// 多客户端场景聚焦并发/故障恢复而非陈旧判定；避免默认 10s 阈值按设计把点位降级。
const STALE_AFTER_MS: u64 = 7 * 24 * 60 * 60 * 1000;

const OP_TIMEOUT: Duration = Duration::from_secs(2);
const CONNECT_ATTEMPT_TIMEOUT: Duration = Duration::from_secs(1);

const MANAGED_RELIABILITY: ReliabilitySettings = ReliabilitySettings {
    connect_timeout: Duration::from_secs(2),
    probe_timeout: Duration::from_secs(1),
    heartbeat_interval: Duration::from_millis(300),
    heartbeat_timeout: Duration::from_millis(300),
    max_heartbeat_failures: 2,
    stale_after: comm_core::FreshnessPolicy::DEFAULT,
    session_recovery: Duration::from_secs(4),
};

fn unix_millis() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
}

fn unix_seconds() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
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

fn subscription_options() -> SubscriptionOptions {
    SubscriptionOptions {
        publishing_interval: Duration::from_millis(100),
        sampling_interval: None,
        queue_size: 64,
        discard_oldest: false,
        ..SubscriptionOptions::default()
    }
}

/// 生成 `count` 个可写点位 `Process.P0..P{count-1}`、一个用于触发订阅更新的 `Ping`，
/// 以及可选的热更新点位 `HotSpare`。
fn points_toml(count: usize, with_spare: bool) -> String {
    let mut toml = String::from(
        r#"[[objects]]
id = "Process"
browse_name = "Process"
display_name = "Multi Client Process"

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
    toml.push_str(
        r#"[[points]]
id = "Ping"
parent = "Process"
browse_name = "Ping"
display_name = "Ping"
data_type = "double"
initial_value = 0.0
access = "read_write"

"#,
    );
    if with_spare {
        toml.push_str(&format!(
            r#"[[points]]
id = "{SPARE_ID}"
parent = "Process"
browse_name = "{SPARE_ID}"
display_name = "Hot Spare"
data_type = "double"
initial_value = 1.5
access = "read_write"

"#
        ));
    }
    toml
}

fn reliability_section() -> String {
    format!("\n[connections.opcua.reliability]\nstale_after_ms = {STALE_AFTER_MS}\n")
}

fn insecure_server_toml(port: u16) -> String {
    let mut toml = common::server_toml(port);
    toml.push_str(&reliability_section());
    toml
}

struct SecureFixture {
    config: TempConfig,
    security: SecuritySettings,
}

/// 生成带独立证书与 admin 用户的安全配置，服务端与客户端都信任同一组测试证书。
/// 客户端开启 `accept_all` 以便服务端证书轮换后仍可重连；服务端仍校验客户端证书。
fn secure_fixture(port: u16, points: usize) -> Result<SecureFixture> {
    let config = TempConfig::write(
        port,
        &common::server_toml(port),
        &points_toml(points, false),
    )?;
    let root = config.dir();
    let pki = root.join("pki");
    let client_trust = root.join("trust-client");
    let server_trust = root.join("trust-server");
    fs::create_dir_all(&pki)?;
    fs::create_dir_all(&client_trust)?;
    fs::create_dir_all(&server_trust)?;

    let (server_cert, server_key) = make_certificate(&pki, "server", "urn:dtsp:opcua:server")?;
    let (client_cert, client_key) = make_certificate(&pki, "client", "urn:dtsp:opcua:client")?;
    fs::copy(&server_cert, client_trust.join("server.der"))?;
    fs::copy(&client_cert, server_trust.join("client.der"))?;

    let server_toml = format!(
        r#"[application]
name = "OPC UA multi-client test server"
config_version = 1

[[connections]]
id = "opcua-main"
protocol = "opcua"
role = "server"
enabled = true

[connections.opcua]
endpoint = "opc.tcp://127.0.0.1:{port}"
application_uri = "urn:dtsp:opcua:server"
namespace_uri = "{NAMESPACE_URI}"
security_policy = "Basic256Sha256"
security_mode = "SignAndEncrypt"
{reliability}
[connections.opcua.security]
certificate = "{server_cert}"
private_key = "{server_key}"
trust_list = "{server_trust}"

[[connections.opcua.security.users]]
username = "operator"
password = "secret"
role = "admin"
"#,
        reliability = reliability_section(),
        server_cert = server_cert.display(),
        server_key = server_key.display(),
        server_trust = server_trust.display(),
    );
    fs::write(root.join("config").join("server.toml"), server_toml)?;

    let security = SecuritySettings {
        policy: SecurityPolicy::Basic256Sha256,
        mode: SecurityMode::SignAndEncrypt,
        application_uri: "urn:dtsp:opcua:client".into(),
        certificate: Some(client_cert),
        private_key: Some(client_key),
        trust_list: Some(client_trust),
        accept_all: true,
        username: Some("operator".into()),
        password: Some("secret".into()),
        ..SecuritySettings::default()
    };
    Ok(SecureFixture { config, security })
}

struct RunningServer {
    child: Option<Child>,
}

impl RunningServer {
    fn start(config_dir: &Path) -> Result<Self> {
        Ok(Self {
            child: Some(spawn_server(config_dir)?),
        })
    }

    fn pid(&self) -> u32 {
        self.child.as_ref().map(Child::id).unwrap_or(0)
    }

    fn is_running(&mut self) -> Result<bool> {
        let Some(child) = self.child.as_mut() else {
            return Ok(false);
        };
        Ok(child.try_wait()?.is_none())
    }

    fn stop(&mut self) {
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }

    fn restart(&mut self, config_dir: &Path) -> Result<()> {
        self.stop();
        self.child = Some(spawn_server(config_dir)?);
        Ok(())
    }
}

impl Drop for RunningServer {
    fn drop(&mut self) {
        self.stop();
    }
}

/// 单客户端可冻结 TCP 代理：冻结期间保持连接存在但停止字节转发，用于模拟慢消费者/停读。
struct FreezeProxy {
    port: u16,
    frozen: Arc<AtomicBool>,
}

impl FreezeProxy {
    fn start(target_port: u16) -> Result<Self> {
        let (port, listener) = bind_ephemeral().context("绑定多客户端测试代理端口失败")?;
        listener.set_nonblocking(true)?;
        let frozen = Arc::new(AtomicBool::new(false));
        let thread_frozen = Arc::clone(&frozen);
        std::thread::spawn(move || {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("创建多客户端代理 runtime 失败");
            if let Err(error) = runtime.block_on(run_proxy(listener, target_port, thread_frozen)) {
                eprintln!("[mc-proxy] 退出: {error:#}");
            }
        });
        Ok(Self { port, frozen })
    }

    fn port(&self) -> u16 {
        self.port
    }

    fn set_frozen(&self, value: bool) {
        self.frozen.store(value, Ordering::SeqCst);
    }

    /// 冻结并由独立线程在 `duration` 后自动解冻，模拟外部网络在约定时间恢复，
    /// 避免测试主任务恰好在阻塞式安全建连上等待时无法主动解冻代理。
    fn freeze_for(&self, duration: Duration) {
        self.frozen.store(true, Ordering::SeqCst);
        let frozen = Arc::clone(&self.frozen);
        std::thread::spawn(move || {
            std::thread::sleep(duration);
            frozen.store(false, Ordering::SeqCst);
        });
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

/// 管理连接：读取会话数、写入 Ping 触发订阅事件、浏览点位与回读最终值。
struct Admin {
    endpoint: String,
    security: SecuritySettings,
    client: Option<ConnectionHandle>,
    ns: u16,
    ping_node: ua::NodeId,
    ping_seq: u64,
}

impl Admin {
    async fn connect(endpoint: &str, security: &SecuritySettings) -> Result<Self> {
        let client = wait_connectable_with(endpoint, security).await?;
        let ns = resolve_namespace(&client, NAMESPACE_URI).await?;
        let discovered = browse_objects(&client, ns).await?;
        let ping_node = discovered
            .get(PING_PATH)
            .cloned()
            .with_context(|| format!("缺少管理点位 {PING_PATH}"))?;
        Ok(Self {
            endpoint: endpoint.to_owned(),
            security: security.clone(),
            client: Some(client),
            ns,
            ping_node,
            ping_seq: 0,
        })
    }

    fn client(&self) -> &ConnectionHandle {
        self.client.as_ref().expect("管理连接已关闭")
    }

    async fn reconnect(&mut self) -> Result<()> {
        if let Some(old) = self.client.take() {
            let _ = timeout(Duration::from_secs(2), old.disconnect()).await;
        }
        let client = wait_connectable_with(&self.endpoint, &self.security).await?;
        let ns = resolve_namespace(&client, NAMESPACE_URI).await?;
        let discovered = browse_objects(&client, ns).await?;
        let ping_node = discovered
            .get(PING_PATH)
            .cloned()
            .with_context(|| format!("重连后缺少管理点位 {PING_PATH}"))?;
        self.ns = ns;
        self.ping_node = ping_node;
        self.client = Some(client);
        Ok(())
    }

    async fn shutdown(&mut self) {
        if let Some(client) = self.client.take() {
            let _ = timeout(Duration::from_secs(3), client.disconnect()).await;
        }
    }

    async fn bump_ping(&mut self) -> Result<()> {
        self.ping_seq = self.ping_seq.wrapping_add(1);
        let value = 100.0 + (self.ping_seq % 1000) as f64;
        let writes = timeout(
            OP_TIMEOUT,
            write_values(
                self.client(),
                &[(
                    self.ping_node.clone(),
                    ua::DataValue::new(ua::Variant::scalar(ua::Double::new(value))),
                )],
            ),
        )
        .await
        .context("写 Ping 超时")?
        .context("写 Ping 失败")?;
        ensure!(
            writes.first().is_some_and(|write| write.status.is_good()),
            "写 Ping 未返回 Good"
        );
        Ok(())
    }

    async fn session_count(&self) -> Option<usize> {
        let node = ua::NodeId::string(self.ns, SESSION_COUNT_NODE_ID);
        let reads = timeout(OP_TIMEOUT, read_values(self.client(), &[node]))
            .await
            .ok()?
            .ok()?;
        let item = reads.first()?;
        if !item.status.as_ref().is_none_or(|status| status.is_good()) {
            return None;
        }
        item.value.as_deref()?.trim().parse().ok()
    }

    async fn discover(&self) -> Result<HashMap<String, ua::NodeId>> {
        let mut discovered = browse_objects(self.client(), self.ns).await?;
        discovered.remove("ClientSessionCount");
        Ok(discovered)
    }

    async fn read_base_values(&self, points: usize) -> Result<Vec<f64>> {
        let discovered = self.discover().await?;
        let mut nodes = Vec::with_capacity(points);
        for index in 0..points {
            let key = format!("{POINT_PREFIX}{index}");
            nodes.push(
                discovered
                    .get(&key)
                    .cloned()
                    .with_context(|| format!("缺少点位 {key}"))?,
            );
        }
        let reads = timeout(OP_TIMEOUT, read_values(self.client(), &nodes))
            .await
            .context("回读基础点位超时")?
            .context("回读基础点位失败")?;
        ensure!(reads.len() == points, "回读点位数量不一致");
        reads
            .iter()
            .map(|item| {
                ensure!(
                    item.status.as_ref().is_none_or(|status| status.is_good()),
                    "回读点位状态非 Good"
                );
                item.value
                    .as_deref()
                    .context("回读点位值为空")?
                    .trim()
                    .parse::<f64>()
                    .context("回读点位值不是数值")
            })
            .collect()
    }
}

fn expected_sessions(active_clients: usize) -> usize {
    active_clients * 2 + 1
}

async fn wait_session_count(admin: &Admin, expected: usize, budget: Duration) -> Result<usize> {
    let deadline = Instant::now() + budget;
    let mut last = None;
    loop {
        if let Some(count) = admin.session_count().await {
            if count == expected {
                return Ok(count);
            }
            last = Some(count);
        }
        if Instant::now() >= deadline {
            bail!(
                "会话数未在 {}s 内达到预期 {expected}（最后观测 {last:?}）",
                budget.as_secs()
            );
        }
        sleep(Duration::from_millis(300)).await;
    }
}

#[derive(Default)]
struct WorkerProgress {
    connected: bool,
    connect_count: u64,
    writes_ok: u64,
    reads_ok: u64,
    read_points: u64,
    last_seq: u64,
    last_value: f64,
    last_error: Option<String>,
}

fn base_point_index(point_id: &str) -> Option<usize> {
    point_id.strip_prefix(POINT_PREFIX)?.parse::<usize>().ok()
}

struct SubStats {
    clients: usize,
    points: usize,
    connected: u64,
    disconnected: u64,
    recovering: u64,
    connected_now: bool,
    good_updates: u64,
    bad_updates: u64,
    seen_points: HashSet<String>,
    max_seq_by_writer: Vec<u64>,
    order_violation: Option<String>,
}

impl SubStats {
    fn new(clients: usize, points: usize) -> Self {
        Self {
            clients,
            points,
            connected: 0,
            disconnected: 0,
            recovering: 0,
            connected_now: false,
            good_updates: 0,
            bad_updates: 0,
            seen_points: HashSet::new(),
            max_seq_by_writer: vec![0; clients],
            order_violation: None,
        }
    }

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
            ConnectionEvent::Sessions { .. } => {}
            ConnectionEvent::PointUpdate { update, .. } => {
                if update.quality != PointQuality::Good {
                    self.bad_updates += 1;
                    return;
                }
                self.good_updates += 1;
                if let Some(index) = base_point_index(&update.point_id)
                    && index < self.points
                {
                    self.seen_points.insert(update.point_id.clone());
                }
                let Some(raw) = update
                    .value
                    .as_deref()
                    .and_then(|value| value.parse::<f64>().ok())
                else {
                    return;
                };
                if !raw.is_finite() || raw < VALUE_STRIDE as f64 {
                    return;
                }
                let rounded = raw.round() as u64;
                if (raw - rounded as f64).abs() > 0.001 {
                    return;
                }
                let writer_plus = (rounded / VALUE_STRIDE) as usize;
                let seq = rounded % VALUE_STRIDE;
                if writer_plus == 0 || writer_plus > self.clients || seq == 0 {
                    return;
                }
                let writer = writer_plus - 1;
                let previous = self.max_seq_by_writer[writer];
                if seq < previous {
                    if self.order_violation.is_none() {
                        self.order_violation = Some(format!(
                            "writer={writer} 收到回退通知 seq={seq} < previous={previous}"
                        ));
                    }
                } else if seq > previous {
                    self.max_seq_by_writer[writer] = seq;
                }
            }
        }
    }
}

struct ClientHandle {
    index: usize,
    active: bool,
    stats: Arc<Mutex<SubStats>>,
    progress: Arc<Mutex<WorkerProgress>>,
    consumer: Option<JoinHandle<()>>,
    managed: Option<JoinHandle<()>>,
    worker_stop: Option<watch::Sender<bool>>,
    worker: Option<JoinHandle<()>>,
}

struct WorkerArgs {
    endpoint: String,
    security: SecuritySettings,
    points: usize,
    own_index: usize,
    writer_id: usize,
    read_interval: Duration,
    write_interval: Duration,
    progress: Arc<Mutex<WorkerProgress>>,
    stop: watch::Receiver<bool>,
}

#[allow(clippy::too_many_arguments)]
fn spawn_client(
    index: usize,
    managed_endpoint: String,
    worker_endpoint: String,
    security: &SecuritySettings,
    clients: usize,
    points: usize,
    read_interval: Duration,
    write_interval: Duration,
) -> ClientHandle {
    let (event_tx, mut event_rx) = mpsc::unbounded_channel::<ConnectionEvent>();
    let stats = Arc::new(Mutex::new(SubStats::new(clients, points)));
    let consumer_stats = Arc::clone(&stats);
    let consumer = tokio::task::spawn_local(async move {
        while let Some(event) = event_rx.recv().await {
            lock(&consumer_stats).observe(&event);
        }
    });

    let managed = ManagedConnection {
        id: format!("mc-{index}"),
        endpoint: managed_endpoint,
        namespace_uris: vec![NAMESPACE_URI.into()],
        namespace_aliases: HashMap::new(),
        subscription: subscription_options(),
        reliability: MANAGED_RELIABILITY,
        security: security.clone(),
        discovery: None,
    };
    let managed_task = tokio::task::spawn_local(run_managed_connection(managed, event_tx));

    let progress = Arc::new(Mutex::new(WorkerProgress::default()));
    let (stop_tx, stop_rx) = watch::channel(false);
    let worker_task = tokio::task::spawn_local(run_worker_actor(WorkerArgs {
        endpoint: worker_endpoint,
        security: security.clone(),
        points,
        own_index: index % points,
        writer_id: index,
        read_interval,
        write_interval,
        progress: Arc::clone(&progress),
        stop: stop_rx,
    }));

    ClientHandle {
        index,
        active: true,
        stats,
        progress,
        consumer: Some(consumer),
        managed: Some(managed_task),
        worker_stop: Some(stop_tx),
        worker: Some(worker_task),
    }
}

impl ClientHandle {
    /// 正常断开：关闭事件接收端触发托管连接在收到下一次订阅更新后优雅退出，
    /// 并通知工作连接执行 `disconnect()`；两者都不使用任务 abort。
    async fn stop_gracefully(&mut self, admin: &mut Admin) -> Result<()> {
        if !self.active {
            return Ok(());
        }
        if let Some(task) = self.consumer.take() {
            task.abort();
            let _ = task.await;
        }
        admin.bump_ping().await?;
        if let Some(task) = self.managed.take() {
            timeout(Duration::from_secs(10), task)
                .await
                .context("等待托管连接优雅退出超时")??;
        }
        if let Some(stop) = self.worker_stop.take() {
            let _ = stop.send(true);
        }
        if let Some(task) = self.worker.take() {
            timeout(Duration::from_secs(10), task)
                .await
                .context("等待工作连接优雅退出超时")??;
        }
        self.active = false;
        Ok(())
    }

    /// 模拟客户端进程异常退出：直接取消任务并丢弃 AsyncClient，不发送 CloseSession；
    /// 对服务端而言与进程被杀导致的 TCP 断开等价。
    async fn abort_abruptly(&mut self) {
        if !self.active {
            return;
        }
        if let Some(task) = self.managed.take() {
            task.abort();
            let _ = task.await;
        }
        if let Some(task) = self.consumer.take() {
            task.abort();
            let _ = task.await;
        }
        if let Some(task) = self.worker.take() {
            task.abort();
            let _ = task.await;
        }
        self.worker_stop = None;
        self.active = false;
    }
}

async fn wait_stop(stop: &mut watch::Receiver<bool>) {
    loop {
        if *stop.borrow() {
            return;
        }
        if stop.changed().await.is_err() {
            return;
        }
    }
}

async fn discover_base_nodes(client: &AsyncClient, points: usize) -> Result<Vec<ua::NodeId>> {
    let ns = resolve_namespace(client, NAMESPACE_URI).await?;
    let mut discovered = browse_objects(client, ns).await?;
    discovered.remove("ClientSessionCount");
    let mut nodes = Vec::with_capacity(points);
    for index in 0..points {
        let key = format!("{POINT_PREFIX}{index}");
        nodes.push(
            discovered
                .remove(&key)
                .with_context(|| format!("工作连接缺少点位 {key}"))?,
        );
    }
    Ok(nodes)
}

async fn read_all_good(client: &AsyncClient, node_ids: &[ua::NodeId]) -> Result<usize> {
    for chunk in node_ids.chunks(READ_CHUNK) {
        let reads = read_values(client, chunk).await?;
        ensure!(reads.len() == chunk.len(), "批量读返回数量不一致");
        ensure!(
            reads
                .iter()
                .all(|item| item.status.as_ref().is_none_or(|status| status.is_good())),
            "批量读存在非 Good 点位"
        );
    }
    Ok(node_ids.len())
}

async fn run_worker_actor(args: WorkerArgs) {
    let WorkerArgs {
        endpoint,
        security,
        points,
        own_index,
        writer_id,
        read_interval,
        write_interval,
        progress,
        mut stop,
    } = args;
    let mut seq = 0u64;

    loop {
        if *stop.borrow() {
            return;
        }
        let (client, base_nodes) = loop {
            if *stop.borrow() {
                return;
            }
            let attempt = tokio::select! {
                _ = wait_stop(&mut stop) => return,
                result = comm_opcua::client::connect_checked(
                    &endpoint,
                    CONNECT_ATTEMPT_TIMEOUT,
                    &security,
                ) => result,
            };
            match attempt {
                Ok(client) => match discover_base_nodes(&client, points).await {
                    Ok(base_nodes) => {
                        let mut state = lock(&progress);
                        state.connected = true;
                        state.connect_count += 1;
                        state.last_error = None;
                        drop(state);
                        break (client, base_nodes);
                    }
                    Err(error) => {
                        lock(&progress).last_error = Some(format!("发现点位失败: {error:#}"));
                        let _ = timeout(Duration::from_secs(1), client.disconnect()).await;
                    }
                },
                Err(error) => {
                    lock(&progress).last_error = Some(format!("连接失败: {error:#}"));
                }
            }
            tokio::select! {
                _ = wait_stop(&mut stop) => return,
                _ = sleep(Duration::from_millis(250)) => {}
            }
        };

        let mut read_tick = interval(read_interval);
        read_tick.set_missed_tick_behavior(MissedTickBehavior::Skip);
        read_tick.tick().await;
        let mut write_tick = interval(write_interval);
        write_tick.set_missed_tick_behavior(MissedTickBehavior::Skip);
        write_tick.tick().await;

        let failure = loop {
            tokio::select! {
                _ = wait_stop(&mut stop) => {
                    lock(&progress).connected = false;
                    let _ = timeout(Duration::from_secs(3), client.disconnect()).await;
                    return;
                }
                _ = read_tick.tick() => {
                    match timeout(OP_TIMEOUT, read_all_good(&client, &base_nodes)).await {
                        Ok(Ok(count)) => {
                            let mut state = lock(&progress);
                            state.reads_ok += 1;
                            state.read_points += count as u64;
                        }
                        Ok(Err(error)) => break format!("批量读失败: {error:#}"),
                        Err(_) => break format!("批量读超时（{}s）", OP_TIMEOUT.as_secs()),
                    }
                }
                _ = write_tick.tick() => {
                    let candidate_seq = seq + 1;
                    let value =
                        (writer_id as u64 + 1) as f64 * VALUE_STRIDE as f64 + candidate_seq as f64;
                    let node = base_nodes[own_index].clone();
                    let result = timeout(
                        OP_TIMEOUT,
                        write_values(
                            &client,
                            &[(
                                node,
                                ua::DataValue::new(ua::Variant::scalar(ua::Double::new(value))),
                            )],
                        ),
                    )
                    .await;
                    let ok = match result {
                        Ok(Ok(writes)) => writes
                            .first()
                            .is_some_and(|write| write.status.is_good()),
                        _ => false,
                    };
                    if ok {
                        seq = candidate_seq;
                        let mut state = lock(&progress);
                        state.writes_ok += 1;
                        state.last_seq = seq;
                        state.last_value = value;
                        state.last_error = None;
                    } else {
                        break format!("写 P{own_index} 失败或超时（seq={candidate_seq}）");
                    }
                }
            }
        };

        {
            let mut state = lock(&progress);
            state.connected = false;
            state.last_error = Some(failure);
        }
        let _ = timeout(Duration::from_secs(2), client.disconnect()).await;
        tokio::select! {
            _ = wait_stop(&mut stop) => return,
            _ = sleep(Duration::from_millis(250)) => {}
        }
    }
}

async fn wait_all_ready(clients: &[ClientHandle], points: usize, budget: Duration) -> Result<()> {
    let deadline = Instant::now() + budget;
    loop {
        let mut pending = String::new();
        for client in clients.iter().filter(|client| client.active) {
            let (sub_now, seen, worker_connected) = {
                let stats = lock(&client.stats);
                let progress = lock(&client.progress);
                (
                    stats.connected_now,
                    stats.seen_points.len(),
                    progress.connected,
                )
            };
            if !(sub_now && seen >= points && worker_connected) {
                pending.push_str(&format!(
                    "[client={} managed={sub_now} seen={seen}/{points} worker={worker_connected}] ",
                    client.index
                ));
            }
        }
        if pending.is_empty() {
            return Ok(());
        }
        if Instant::now() >= deadline {
            bail!("等待多客户端就绪超时: {pending}");
        }
        sleep(Duration::from_millis(100)).await;
    }
}

fn order_violations(clients: &[ClientHandle]) -> Vec<String> {
    clients
        .iter()
        .filter_map(|client| {
            lock(&client.stats)
                .order_violation
                .clone()
                .map(|violation| format!("client={} {violation}", client.index))
        })
        .collect()
}

fn ensure_no_order_violation(clients: &[ClientHandle]) -> Result<()> {
    let violations = order_violations(clients);
    ensure!(
        violations.is_empty(),
        "订阅通知顺序回退: {}",
        violations.join(" | ")
    );
    Ok(())
}

async fn wait_writes_and_reads(
    clients: &[ClientHandle],
    min_writes: u64,
    min_reads: u64,
    budget: Duration,
) -> Result<()> {
    let before: Vec<(usize, u64, u64)> = clients
        .iter()
        .filter(|client| client.active)
        .map(|client| {
            let progress = lock(&client.progress);
            (client.index, progress.writes_ok, progress.reads_ok)
        })
        .collect();
    let deadline = Instant::now() + budget;
    loop {
        let mut pending = String::new();
        for (index, writes_before, reads_before) in &before {
            let Some(client) = clients.iter().find(|client| client.index == *index) else {
                continue;
            };
            let progress = lock(&client.progress);
            if progress.writes_ok < writes_before + min_writes
                || progress.reads_ok < reads_before + min_reads
            {
                pending.push_str(&format!(
                    "[client={index} writes={} reads={}] ",
                    progress.writes_ok, progress.reads_ok
                ));
            }
        }
        if pending.is_empty() {
            return Ok(());
        }
        if Instant::now() >= deadline {
            bail!("等待并发读写进展超时: {pending}");
        }
        sleep(Duration::from_millis(100)).await;
    }
}

/// 等待所有活跃客户端的订阅收到当前各写入者最新已确认序号（允许丢失中间值，但不得回退）。
async fn wait_subscription_catchup(clients: &[ClientHandle], budget: Duration) -> Result<()> {
    ensure_no_order_violation(clients)?;
    let targets: Vec<(usize, u64)> = clients
        .iter()
        .filter(|client| client.active)
        .map(|client| (client.index, lock(&client.progress).last_seq))
        .collect();
    let deadline = Instant::now() + budget;
    loop {
        ensure_no_order_violation(clients)?;
        let mut pending = String::new();
        for client in clients.iter().filter(|client| client.active) {
            let stats = lock(&client.stats);
            for (writer, target_seq) in &targets {
                if stats.max_seq_by_writer[*writer] < *target_seq {
                    pending.push_str(&format!(
                        "[client={} writer={writer} seen={} target={target_seq}] ",
                        client.index, stats.max_seq_by_writer[*writer]
                    ));
                }
            }
        }
        if pending.is_empty() {
            return Ok(());
        }
        if Instant::now() >= deadline {
            bail!("等待订阅通知追平超时: {pending}");
        }
        sleep(Duration::from_millis(100)).await;
    }
}

async fn wait_progress_and_subscriptions(
    clients: &[ClientHandle],
    min_writes: u64,
    budget: Duration,
) -> Result<()> {
    wait_writes_and_reads(clients, min_writes, 0, budget).await?;
    wait_subscription_catchup(clients, budget).await
}

fn active_snapshot_connected(clients: &[ClientHandle]) -> Vec<(usize, u64)> {
    clients
        .iter()
        .filter(|client| client.active)
        .map(|client| (client.index, lock(&client.stats).connected))
        .collect()
}

fn active_snapshot_worker_connects(clients: &[ClientHandle]) -> Vec<(usize, u64)> {
    clients
        .iter()
        .filter(|client| client.active)
        .map(|client| (client.index, lock(&client.progress).connect_count))
        .collect()
}

async fn wait_all_clients_reconnected(
    clients: &[ClientHandle],
    before_connected: &[(usize, u64)],
    before_worker_connects: &[(usize, u64)],
    budget: Duration,
) -> Result<()> {
    let deadline = Instant::now() + budget;
    loop {
        let mut pending = String::new();
        for client in clients.iter().filter(|client| client.active) {
            let before = before_connected
                .iter()
                .find(|(index, _)| *index == client.index)
                .map(|(_, value)| *value)
                .unwrap_or(0);
            let worker_before = before_worker_connects
                .iter()
                .find(|(index, _)| *index == client.index)
                .map(|(_, value)| *value)
                .unwrap_or(0);
            let (connected, connected_now) = {
                let stats = lock(&client.stats);
                (stats.connected, stats.connected_now)
            };
            let (worker_connected, worker_connect_count) = {
                let progress = lock(&client.progress);
                (progress.connected, progress.connect_count)
            };
            if !(connected > before
                && connected_now
                && worker_connected
                && worker_connect_count > worker_before)
            {
                pending.push_str(&format!(
                    "[client={} managed={connected} now={connected_now} worker_connects={worker_connect_count} connected={worker_connected}] ",
                    client.index
                ));
            }
        }
        if pending.is_empty() {
            return Ok(());
        }
        if Instant::now() >= deadline {
            bail!("等待客户端重连超时: {pending}");
        }
        sleep(Duration::from_millis(100)).await;
    }
}

async fn wait_all_clients_outage(clients: &[ClientHandle], budget: Duration) -> Result<()> {
    let deadline = Instant::now() + budget;
    loop {
        let mut pending = String::new();
        for client in clients.iter().filter(|client| client.active) {
            if lock(&client.stats).connected_now {
                pending.push_str(&format!("[client={} still_connected] ", client.index));
            }
        }
        if pending.is_empty() {
            return Ok(());
        }
        if Instant::now() >= deadline {
            bail!("等待客户端感知 Server 中断超时: {pending}");
        }
        sleep(Duration::from_millis(100)).await;
    }
}

async fn wait_target_connected(client: &ClientHandle, budget: Duration) -> Result<()> {
    let deadline = Instant::now() + budget;
    loop {
        let current = {
            let stats = lock(&client.stats);
            let progress = lock(&client.progress);
            (stats.connected_now, progress.connected)
        };
        if current.0 && current.1 {
            return Ok(());
        }
        if Instant::now() >= deadline {
            bail!(
                "等待客户端 {} 慢消费者恢复连接超时: {current:?}",
                client.index
            );
        }
        sleep(Duration::from_millis(100)).await;
    }
}

async fn stop_all_gracefully(clients: &mut [ClientHandle], admin: &mut Admin) -> Result<()> {
    if !clients.iter().any(|client| client.active) {
        return Ok(());
    }
    for client in clients.iter_mut().filter(|client| client.active) {
        if let Some(task) = client.consumer.take() {
            task.abort();
            let _ = task.await;
        }
    }
    admin.bump_ping().await?;
    for client in clients.iter_mut().filter(|client| client.active) {
        if let Some(task) = client.managed.take() {
            timeout(Duration::from_secs(10), task)
                .await
                .with_context(|| format!("等待客户端 {} 托管连接退出超时", client.index))??;
        }
    }
    for client in clients.iter_mut().filter(|client| client.active) {
        if let Some(stop) = client.worker_stop.take() {
            let _ = stop.send(true);
        }
    }
    for client in clients.iter_mut().filter(|client| client.active) {
        if let Some(task) = client.worker.take() {
            timeout(Duration::from_secs(10), task)
                .await
                .with_context(|| format!("等待客户端 {} 工作连接退出超时", client.index))??;
        }
        client.active = false;
    }
    Ok(())
}

fn file_len(path: &Path) -> u64 {
    fs::metadata(path).map(|meta| meta.len()).unwrap_or(0)
}

async fn wait_log_line(
    path: &Path,
    from_offset: u64,
    needles: &[&str],
    budget: Duration,
) -> Result<String> {
    let deadline = Instant::now() + budget;
    loop {
        if let Ok(bytes) = fs::read(path)
            && bytes.len() as u64 > from_offset
        {
            let text = String::from_utf8_lossy(&bytes[from_offset as usize..]);
            if let Some(line) = text
                .lines()
                .find(|line| needles.iter().all(|needle| line.contains(needle)))
            {
                return Ok(line.to_owned());
            }
        }
        if Instant::now() >= deadline {
            bail!("等待 Server 日志出现 {:?} 超时", needles);
        }
        sleep(Duration::from_millis(100)).await;
    }
}

fn write_points_atomic(path: &Path, content: &str) -> Result<()> {
    let tmp = path.with_extension(format!("toml.tmp.{}", std::process::id()));
    fs::write(&tmp, content).with_context(|| format!("写入临时点位配置失败: {}", tmp.display()))?;
    fs::rename(&tmp, path).with_context(|| format!("替换点位配置失败: {}", path.display()))?;
    Ok(())
}

// ---------------------------------------------------------------------------
// 资源采样：1 Hz 记录 Server 进程 CPU%（单核 100% 口径）与 RSS KB。
// macOS 使用 libproc::proc_pid_rusage（本机 ps 对后台子进程返回 0），Linux 读取 /proc。
// ---------------------------------------------------------------------------

struct ProcReading {
    cpu_ns: u64,
    rss_kb: i64,
}

#[cfg(target_os = "macos")]
mod proc_stats {
    use super::ProcReading;
    use std::sync::OnceLock;

    #[repr(C)]
    struct TimebaseInfo {
        numer: u32,
        denom: u32,
    }

    unsafe extern "C" {
        fn proc_pid_rusage(pid: i32, flavor: i32, buffer: *mut core::ffi::c_void) -> i32;
        fn mach_timebase_info(info: *mut TimebaseInfo) -> i32;
    }

    fn timebase() -> (u64, u64) {
        static TIMEBASE: OnceLock<(u64, u64)> = OnceLock::new();
        *TIMEBASE.get_or_init(|| {
            let mut info = TimebaseInfo { numer: 0, denom: 0 };
            // SAFETY: info 是合法的可写结构体指针；mach_timebase_info 无其他前置条件。
            let ret = unsafe { mach_timebase_info(&mut info) };
            if ret == 0 && info.denom != 0 {
                (u64::from(info.numer), u64::from(info.denom))
            } else {
                (1, 1)
            }
        })
    }

    pub fn read(pid: u32) -> Option<ProcReading> {
        let mut raw = [0u64; 64];
        // SAFETY: buffer 为 512 字节可写对齐缓冲，flavor=2 对应 rusage_info_v2。
        let ret = unsafe {
            proc_pid_rusage(
                i32::try_from(pid).ok()?,
                2,
                raw.as_mut_ptr().cast::<core::ffi::c_void>(),
            )
        };
        if ret != 0 {
            return None;
        }
        let (numer, denom) = timebase();
        let ticks = u128::from(raw[2].wrapping_add(raw[3]));
        let cpu_ns = (ticks * u128::from(numer) / u128::from(denom)) as u64;
        let rss_kb = (raw[8] / 1024) as i64;
        Some(ProcReading { cpu_ns, rss_kb })
    }
}

#[cfg(target_os = "linux")]
mod proc_stats {
    use super::ProcReading;
    use std::fs;

    pub fn read(pid: u32) -> Option<ProcReading> {
        let stat = fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
        let rparen = stat.rfind(')')?;
        let fields: Vec<&str> = stat[rparen + 2..].split_whitespace().collect();
        let utime: u64 = fields.get(11)?.parse().ok()?;
        let stime: u64 = fields.get(12)?.parse().ok()?;
        // SAFETY: sysconf 为只读系统查询。
        let hz = unsafe { libc::sysconf(libc::_SC_CLK_TCK) };
        let hz = if hz > 0 { hz as u64 } else { 100 };
        let cpu_ns = (utime + stime).saturating_mul(1_000_000_000) / hz;
        let statm = fs::read_to_string(format!("/proc/{pid}/statm")).ok()?;
        let resident_pages: i64 = statm.split_whitespace().nth(1)?.parse().ok()?;
        // SAFETY: sysconf 为只读系统查询。
        let page_size = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
        let page_size = if page_size > 0 {
            page_size as i64
        } else {
            4096
        };
        let rss_kb = resident_pages * page_size / 1024;
        Some(ProcReading { cpu_ns, rss_kb })
    }
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
mod proc_stats {
    use super::ProcReading;

    pub fn read(_pid: u32) -> Option<ProcReading> {
        None
    }
}

#[derive(Clone, Copy)]
struct ResourceRow {
    timestamp: u64,
    cpu_percent: f64,
    rss_kb: i64,
}

struct ResourceState {
    pid: u32,
    previous: Option<(u64, Instant)>,
    file: Option<File>,
    rows: Vec<ResourceRow>,
}

struct ResourceRecorder {
    state: Mutex<ResourceState>,
}

impl ResourceRecorder {
    fn new(artifact_dir: Option<&Path>) -> Result<Self> {
        let file = match artifact_dir {
            Some(dir) => {
                fs::create_dir_all(dir)
                    .with_context(|| format!("创建资源证据目录失败: {}", dir.display()))?;
                let path = dir.join("resources.csv");
                let mut file =
                    File::create(&path).with_context(|| format!("创建 {} 失败", path.display()))?;
                writeln!(file, "timestamp,cpu_percent,rss_kb")?;
                file.flush()?;
                Some(file)
            }
            None => None,
        };
        Ok(Self {
            state: Mutex::new(ResourceState {
                pid: 0,
                previous: None,
                file,
                rows: Vec::new(),
            }),
        })
    }

    fn set_pid(&self, pid: u32) {
        let mut state = lock(&self.state);
        state.pid = pid;
        state.previous = None;
    }

    fn sample(&self) {
        let mut state = lock(&self.state);
        if state.pid == 0 {
            return;
        }
        let Some(reading) = proc_stats::read(state.pid) else {
            return;
        };
        let now = Instant::now();
        let mut cpu_percent = 0.0;
        if let Some((previous_cpu, previous_at)) = state.previous {
            let elapsed = now.duration_since(previous_at).as_secs_f64();
            if elapsed > 0.0 && reading.cpu_ns >= previous_cpu {
                cpu_percent =
                    ((reading.cpu_ns - previous_cpu) as f64 / 1_000_000_000.0) / elapsed * 100.0;
            }
        }
        state.previous = Some((reading.cpu_ns, now));
        let row = ResourceRow {
            timestamp: unix_seconds(),
            cpu_percent,
            rss_kb: reading.rss_kb,
        };
        state.rows.push(row);
        if let Some(file) = state.file.as_mut() {
            let _ = writeln!(
                file,
                "{},{:.2},{}",
                row.timestamp, row.cpu_percent, row.rss_kb
            );
            let _ = file.flush();
        }
    }

    fn summary(&self) -> ResourceSummary {
        let rows = &lock(&self.state).rows;
        if rows.is_empty() {
            return ResourceSummary::default();
        }
        let mut cpu_sum = 0.0;
        let mut cpu_peak = 0.0f64;
        let mut rss_sum = 0.0;
        let mut rss_peak = i64::MIN;
        let mut rss_min = i64::MAX;
        for row in rows {
            cpu_sum += row.cpu_percent;
            cpu_peak = cpu_peak.max(row.cpu_percent);
            rss_sum += row.rss_kb as f64;
            rss_peak = rss_peak.max(row.rss_kb);
            rss_min = rss_min.min(row.rss_kb);
        }
        ResourceSummary {
            samples: rows.len(),
            span_s: rows
                .last()
                .unwrap()
                .timestamp
                .saturating_sub(rows[0].timestamp),
            cpu_avg: cpu_sum / rows.len() as f64,
            cpu_peak,
            rss_avg: rss_sum / rows.len() as f64,
            rss_peak,
            rss_min,
            rss_first: rows[0].rss_kb,
            rss_last: rows.last().unwrap().rss_kb,
        }
    }
}

#[derive(Default)]
struct ResourceSummary {
    samples: usize,
    span_s: u64,
    cpu_avg: f64,
    cpu_peak: f64,
    rss_avg: f64,
    rss_peak: i64,
    rss_min: i64,
    rss_first: i64,
    rss_last: i64,
}

async fn resource_loop(recorder: Arc<ResourceRecorder>, mut stop: watch::Receiver<bool>) {
    let mut ticker = interval(Duration::from_secs(1));
    ticker.set_missed_tick_behavior(MissedTickBehavior::Skip);
    ticker.tick().await;
    loop {
        tokio::select! {
            _ = wait_stop(&mut stop) => break,
            _ = ticker.tick() => recorder.sample(),
        }
    }
}

struct EventLog {
    dir: Option<PathBuf>,
    file: Option<File>,
}

impl EventLog {
    fn new(artifact_dir: Option<&Path>) -> Result<Self> {
        let (dir, file) = match artifact_dir {
            Some(dir) => {
                fs::create_dir_all(dir)
                    .with_context(|| format!("创建事件证据目录失败: {}", dir.display()))?;
                let path = dir.join("events.log");
                let file =
                    File::create(&path).with_context(|| format!("创建 {} 失败", path.display()))?;
                (Some(dir.to_path_buf()), Some(file))
            }
            None => (None, None),
        };
        Ok(Self { dir, file })
    }

    fn event(&mut self, message: impl AsRef<str>) {
        let line = format!("ts_unix_ms={} {}", unix_millis(), message.as_ref());
        println!("[mc] {line}");
        if let Some(file) = self.file.as_mut() {
            let _ = writeln!(file, "{line}");
            let _ = file.flush();
        }
    }

    fn write_text(&self, name: &str, content: &str) -> Result<()> {
        if let Some(dir) = &self.dir {
            fs::write(dir.join(name), content).with_context(|| format!("写入 {name} 失败"))?;
        }
        Ok(())
    }
}

#[derive(Default)]
struct ScenarioSummary {
    clients: usize,
    points: usize,
    writes_ok: u64,
    reads_ok: u64,
    read_points: u64,
    sub_good: u64,
    sub_bad: u64,
    managed_connected: u64,
    managed_disconnected: u64,
    managed_recovering: u64,
    order_violations: usize,
}

fn collect_summary(clients: &[ClientHandle], points: usize) -> ScenarioSummary {
    let mut summary = ScenarioSummary {
        clients: clients.len(),
        points,
        ..ScenarioSummary::default()
    };
    for client in clients {
        let progress = lock(&client.progress);
        summary.writes_ok += progress.writes_ok;
        summary.reads_ok += progress.reads_ok;
        summary.read_points += progress.read_points;
        drop(progress);
        let stats = lock(&client.stats);
        summary.sub_good += stats.good_updates;
        summary.sub_bad += stats.bad_updates;
        summary.managed_connected += stats.connected;
        summary.managed_disconnected += stats.disconnected;
        summary.managed_recovering += stats.recovering;
        if stats.order_violation.is_some() {
            summary.order_violations += 1;
        }
    }
    summary
}

// ---------------------------------------------------------------------------
// 默认集成测试：1 / 5 客户端并发写入顺序、最终值回读与会话清理。
// ---------------------------------------------------------------------------

async fn run_order_and_cleanup_scenario(clients_count: usize) -> Result<()> {
    ensure!(clients_count >= 1, "clients_count 必须大于 0");
    let port = free_port()?;
    let endpoint = format!("opc.tcp://127.0.0.1:{port}");
    let points = clients_count;
    let config = TempConfig::write(
        port,
        &insecure_server_toml(port),
        &points_toml(points, false),
    )?;
    let mut server = RunningServer::start(config.dir())?;

    let local = LocalSet::new();
    local
        .run_until(async {
            let mut admin = Admin::connect(&endpoint, &SecuritySettings::default()).await?;
            let mut clients = Vec::with_capacity(clients_count);
            for index in 0..clients_count {
                clients.push(spawn_client(
                    index,
                    endpoint.clone(),
                    endpoint.clone(),
                    &SecuritySettings::default(),
                    clients_count,
                    points,
                    Duration::from_millis(120),
                    Duration::from_millis(80),
                ));
            }

            wait_all_ready(&clients, points, Duration::from_secs(30)).await?;
            wait_session_count(
                &admin,
                expected_sessions(clients_count),
                Duration::from_secs(20),
            )
            .await?;
            wait_writes_and_reads(&clients, 4, 2, Duration::from_secs(30)).await?;
            wait_subscription_catchup(&clients, Duration::from_secs(30)).await?;
            ensure_no_order_violation(&clients)?;

            ensure_no_order_violation(&clients)?;
            for client in &clients {
                let seq = lock(&client.progress).last_seq;
                ensure!(seq >= 4, "客户端 {} 写入次数不足: seq={seq}", client.index);
            }

            stop_all_gracefully(&mut clients, &mut admin).await?;
            wait_session_count(&admin, 1, Duration::from_secs(20)).await?;

            let writes_after_stop: Vec<(usize, u64, f64)> = clients
                .iter()
                .map(|client| {
                    let progress = lock(&client.progress);
                    (client.index, progress.last_seq, progress.last_value)
                })
                .collect();
            let values = admin.read_base_values(points).await?;
            for (index, seq, expected) in &writes_after_stop {
                let actual = values
                    .get(*index)
                    .copied()
                    .with_context(|| format!("缺少点位 {index} 回读值"))?;
                ensure!(
                    (actual - *expected).abs() < 0.001,
                    "点位 {index} 最终值 {actual} 与最后确认写入（seq={seq}, value={expected}）不一致"
                );
            }
            ensure_no_order_violation(&clients)?;
            ensure!(server.is_running()?, "客户端清理后 Server 不应退出");

            admin.shutdown().await;
            Ok::<_, anyhow::Error>(())
        })
        .await?;

    server.stop();
    Ok(())
}

#[tokio::test]
async fn single_client_write_order_and_cleanup() -> Result<()> {
    run_order_and_cleanup_scenario(1).await
}

#[tokio::test]
async fn five_clients_write_order_and_cleanup() -> Result<()> {
    run_order_and_cleanup_scenario(5).await
}

// ---------------------------------------------------------------------------
// 完整故障组合场景（手动/夜间，默认 20 客户端，安全通道 + 真实证书轮换）。
// ---------------------------------------------------------------------------

#[derive(Clone, Copy)]
struct ScenarioConfig {
    clients: usize,
    points: usize,
    steady: Duration,
    slow: Duration,
    write_interval: Duration,
    read_interval: Duration,
}

impl ScenarioConfig {
    fn from_env() -> Result<Self> {
        let clients = usize::try_from(env_u64("MC_CLIENTS", 20)?)
            .context("MC_CLIENTS 超出平台 usize 范围")?;
        ensure!(
            (4..=100).contains(&clients),
            "MC_CLIENTS 需在 4..=100（单客户端基线由默认测试覆盖）"
        );
        let points = usize::try_from(env_u64("MC_POINTS", clients.max(20) as u64)?)
            .context("MC_POINTS 超出平台 usize 范围")?;
        ensure!(
            points >= clients,
            "MC_POINTS（{points}）必须不少于 MC_CLIENTS（{clients}），保证每个客户端写入独立点位"
        );
        let steady = Duration::from_secs(env_u64("MC_STEADY_SECS", 5)?);
        let slow = Duration::from_secs(env_u64("MC_SLOW_SECS", 4)?);
        ensure!(
            slow >= Duration::from_secs(3),
            "MC_SLOW_SECS 至少为 3 秒，确保慢消费者触发心跳断线检测"
        );
        let write_interval = Duration::from_millis(env_u64("MC_WRITE_INTERVAL_MS", 300)?);
        let read_interval = Duration::from_millis(env_u64("MC_READ_INTERVAL_MS", 1000)?);
        ensure!(
            write_interval > Duration::ZERO,
            "MC_WRITE_INTERVAL_MS 必须大于 0"
        );
        ensure!(
            read_interval > Duration::ZERO,
            "MC_READ_INTERVAL_MS 必须大于 0"
        );
        Ok(Self {
            clients,
            points,
            steady,
            slow,
            write_interval,
            read_interval,
        })
    }

    fn artifact_dir() -> Option<PathBuf> {
        std::env::var("MC_ARTIFACT_DIR")
            .ok()
            .filter(|value| !value.trim().is_empty())
            .map(PathBuf::from)
    }
}

async fn run_fault_combo(cfg: ScenarioConfig, artifact_dir: Option<PathBuf>) -> Result<()> {
    let mut log = EventLog::new(artifact_dir.as_deref())?;
    log.event(format!(
        "phase=start clients={} points={} steady_s={} slow_s={} write_interval_ms={} read_interval_ms={}",
        cfg.clients,
        cfg.points,
        cfg.steady.as_secs(),
        cfg.slow.as_secs(),
        cfg.write_interval.as_millis(),
        cfg.read_interval.as_millis(),
    ));

    let port = free_port()?;
    let endpoint = format!("opc.tcp://127.0.0.1:{port}");
    let fixture = secure_fixture(port, cfg.points)?;
    let config_dir = fixture.config.dir().to_path_buf();
    let points_path = config_dir.join("config").join("points.toml");
    let server_log = config_dir.join("server.log");
    let mut server = RunningServer::start(&config_dir)?;
    let recorder = Arc::new(ResourceRecorder::new(artifact_dir.as_deref())?);
    recorder.set_pid(server.pid());
    log.event(format!(
        "phase=server_started pid={} config_dir={}",
        server.pid(),
        config_dir.display()
    ));

    let local = LocalSet::new();
    local
        .run_until(async {
            let (resource_stop_tx, resource_stop_rx) = watch::channel(false);
            let resource_task =
                tokio::task::spawn_local(resource_loop(Arc::clone(&recorder), resource_stop_rx));

            let result = run_fault_combo_body(
                cfg,
                port,
                &endpoint,
                &config_dir,
                &points_path,
                &server_log,
                &mut server,
                &fixture.security,
                Arc::clone(&recorder),
                &mut log,
            )
            .await;

            let _ = resource_stop_tx.send(true);
            let _ = resource_task.await;
            let resources = recorder.summary();
            match result {
                Ok(summary) => {
                    ensure!(
                        summary.order_violations == 0,
                        "存在 {} 个客户端订阅顺序回退",
                        summary.order_violations
                    );
                    let text = format!(
                        "result=PASS\n\
                         clients={}\npoints={}\n\
                         writes_ok={}\nreads_ok={}\nread_points={}\n\
                         sub_good={}\nsub_bad={}\n\
                         managed_connected={}\nmanaged_disconnected={}\nmanaged_recovering={}\n\
                         order_violations={}\n\
                         resource_samples={}\nresource_span_s={}\n\
                         cpu_avg_percent={:.2}\ncpu_peak_percent={:.2}\n\
                         rss_avg_kb={:.1}\nrss_peak_kb={}\nrss_min_kb={}\nrss_first_kb={}\nrss_last_kb={}\n",
                        summary.clients,
                        summary.points,
                        summary.writes_ok,
                        summary.reads_ok,
                        summary.read_points,
                        summary.sub_good,
                        summary.sub_bad,
                        summary.managed_connected,
                        summary.managed_disconnected,
                        summary.managed_recovering,
                        summary.order_violations,
                        resources.samples,
                        resources.span_s,
                        resources.cpu_avg,
                        resources.cpu_peak,
                        resources.rss_avg,
                        resources.rss_peak,
                        resources.rss_min,
                        resources.rss_first,
                        resources.rss_last,
                    );
                    log.write_text("summary.txt", &text)?;
                    log.event(format!(
                        "phase=complete clients={} points={} writes_ok={} reads_ok={} read_points={} sub_good={} sub_bad={} managed_connected={} managed_disconnected={} managed_recovering={} order_violations=0 resource_samples={} cpu_avg={:.2} cpu_peak={:.2} rss_avg_kb={:.1} rss_peak_kb={} sessions_clean=true",
                        summary.clients,
                        summary.points,
                        summary.writes_ok,
                        summary.reads_ok,
                        summary.read_points,
                        summary.sub_good,
                        summary.sub_bad,
                        summary.managed_connected,
                        summary.managed_disconnected,
                        summary.managed_recovering,
                        resources.samples,
                        resources.cpu_avg,
                        resources.cpu_peak,
                        resources.rss_avg,
                        resources.rss_peak,
                    ));
                    Ok::<_, anyhow::Error>(())
                }
                Err(error) => {
                    log.event(format!("phase=failed error={error:#}"));
                    Err(error)
                }
            }
        })
        .await
}

fn active_client_count(clients: &[ClientHandle]) -> usize {
    clients.iter().filter(|client| client.active).count()
}

fn active_subscription_snapshot(clients: &[ClientHandle]) -> Vec<(usize, u64, u64, u64)> {
    clients
        .iter()
        .filter(|client| client.active)
        .map(|client| {
            let stats = lock(&client.stats);
            let progress = lock(&client.progress);
            (
                client.index,
                stats.connected,
                stats.disconnected + stats.recovering,
                progress.connect_count,
            )
        })
        .collect()
}

fn ensure_no_reconnect_during(
    clients: &[ClientHandle],
    before: &[(usize, u64, u64, u64)],
    stage: &str,
) -> Result<()> {
    for client in clients.iter().filter(|client| client.active) {
        let Some((_, connected_before, outage_before, worker_before)) =
            before.iter().find(|(index, ..)| *index == client.index)
        else {
            continue;
        };
        let stats = lock(&client.stats);
        ensure!(
            stats.connected == *connected_before
                && stats.disconnected + stats.recovering == *outage_before,
            "{stage} 期间客户端 {} 发生托管连接重连或断线: connected={} outage={}",
            client.index,
            stats.connected,
            stats.disconnected + stats.recovering
        );
        drop(stats);
        let progress = lock(&client.progress);
        ensure!(
            progress.connect_count == *worker_before,
            "{stage} 期间客户端 {} 工作连接发生重连: connect_count={}",
            client.index,
            progress.connect_count
        );
    }
    Ok(())
}

async fn read_single_f64(client: &AsyncClient, node: &ua::NodeId) -> Result<f64> {
    let reads = timeout(OP_TIMEOUT, read_values(client, std::slice::from_ref(node)))
        .await
        .context("单点读取超时")?
        .context("单点读取失败")?;
    let item = reads.first().context("单点读取无返回")?;
    ensure!(
        item.status.as_ref().is_none_or(|status| status.is_good()),
        "单点读取状态非 Good"
    );
    item.value
        .as_deref()
        .context("单点读取值为空")?
        .trim()
        .parse::<f64>()
        .context("单点读取值不是数值")
}

#[allow(clippy::too_many_arguments)]
async fn run_fault_combo_body(
    cfg: ScenarioConfig,
    port: u16,
    endpoint: &str,
    config_dir: &Path,
    points_path: &Path,
    server_log: &Path,
    server: &mut RunningServer,
    security: &SecuritySettings,
    recorder: Arc<ResourceRecorder>,
    log: &mut EventLog,
) -> Result<ScenarioSummary> {
    let mut admin = Admin::connect(endpoint, security).await?;
    let proxy = Arc::new(FreezeProxy::start(port)?);
    let slow_index = 1usize;
    let mut clients = Vec::with_capacity(cfg.clients);
    for index in 0..cfg.clients {
        // 慢消费者只冻结托管订阅连接；工作连接与其余客户端直连 Server，
        // 避免阻塞式安全握手恰好发生在冻结窗口内时卡住测试的 LocalSet。
        let managed_endpoint = if index == slow_index {
            format!("opc.tcp://127.0.0.1:{}", proxy.port())
        } else {
            endpoint.to_owned()
        };
        clients.push(spawn_client(
            index,
            managed_endpoint,
            endpoint.to_owned(),
            security,
            cfg.clients,
            cfg.points,
            cfg.read_interval,
            cfg.write_interval,
        ));
    }

    wait_all_ready(&clients, cfg.points, Duration::from_secs(120)).await?;
    wait_session_count(
        &admin,
        expected_sessions(cfg.clients),
        Duration::from_secs(30),
    )
    .await?;
    log.event(format!(
        "phase=clients_ready sessions={} active={} order_check=enabled",
        expected_sessions(cfg.clients),
        cfg.clients
    ));

    let warmup = cfg
        .steady
        .max(cfg.read_interval + Duration::from_millis(200));
    log.event(format!(
        "phase=steady_begin seconds={:.1}",
        warmup.as_secs_f64()
    ));
    sleep(warmup).await;
    wait_progress_and_subscriptions(&clients, 1, Duration::from_secs(30)).await?;
    wait_writes_and_reads(&clients, 0, 1, Duration::from_secs(30)).await?;
    log.event("phase=steady_end");

    // 1. 单客户端正常断开：验证其他客户端不中断、订阅继续，会话数立即清理。
    log.event("fault_begin kind=single_client_disconnect client=0");
    clients[0].stop_gracefully(&mut admin).await?;
    let active_after_disconnect = active_client_count(&clients);
    wait_session_count(
        &admin,
        expected_sessions(active_after_disconnect),
        Duration::from_secs(30),
    )
    .await?;
    wait_progress_and_subscriptions(&clients, 1, Duration::from_secs(30)).await?;
    log.event(format!(
        "fault_end kind=single_client_disconnect sessions_clean=true active={active_after_disconnect}"
    ));

    // 2. 单客户端慢消费者/停读：冻结其代理，其他客户端必须持续推进。
    let slow_before_connected = lock(&clients[slow_index].stats).connected;
    let slow_before_outage = {
        let stats = lock(&clients[slow_index].stats);
        stats.disconnected + stats.recovering
    };
    let others_before: Vec<(usize, u64, u64, u64, u64)> = clients
        .iter()
        .filter(|client| client.active && client.index != slow_index)
        .map(|client| {
            let stats = lock(&client.stats);
            let progress = lock(&client.progress);
            (
                client.index,
                stats.connected,
                stats.disconnected + stats.recovering,
                progress.writes_ok,
                progress.connect_count,
            )
        })
        .collect();
    let freeze_started = Instant::now();
    proxy.freeze_for(cfg.slow);
    log.event(format!(
        "fault_begin kind=slow_consumer client={slow_index} freeze_s={}",
        cfg.slow.as_secs()
    ));
    let outage_deadline = freeze_started + cfg.slow + Duration::from_secs(10);
    loop {
        let (connected_now, outage) = {
            let stats = lock(&clients[slow_index].stats);
            (stats.connected_now, stats.disconnected + stats.recovering)
        };
        if !connected_now && outage > slow_before_outage {
            break;
        }
        if Instant::now() >= outage_deadline {
            proxy.set_frozen(false);
            bail!("慢消费者在冻结后未在预期时间内触发托管连接断线检测");
        }
        sleep(Duration::from_millis(100)).await;
    }
    log.event(format!(
        "fault_step kind=slow_consumer outage_observed=true elapsed_ms={}",
        freeze_started.elapsed().as_millis()
    ));
    let unfreeze_at = freeze_started + cfg.slow;
    let progress_deadline = unfreeze_at + Duration::from_secs(20);
    loop {
        let others_progressed = others_before.iter().all(
            |(index, _connected_before, _outage_before, writes_before, _worker_before)| {
                clients
                    .iter()
                    .find(|client| client.index == *index)
                    .is_some_and(|client| lock(&client.progress).writes_ok > *writes_before)
            },
        );
        if Instant::now() >= unfreeze_at && others_progressed {
            break;
        }
        if Instant::now() >= progress_deadline {
            proxy.set_frozen(false);
            bail!("冻结慢消费者期间其余客户端未持续推进（others_progressed={others_progressed}）");
        }
        sleep(Duration::from_millis(50)).await;
    }
    proxy.set_frozen(false);
    log.event(format!(
        "fault_step kind=slow_consumer unfrozen elapsed_ms={}",
        freeze_started.elapsed().as_millis()
    ));
    wait_target_connected(&clients[slow_index], Duration::from_secs(30)).await?;
    ensure!(
        lock(&clients[slow_index].stats).connected > slow_before_connected,
        "慢消费者恢复后托管连接计数未增加"
    );
    wait_progress_and_subscriptions(&clients, 1, Duration::from_secs(45)).await?;
    for (index, connected_before, outage_before, writes_before, worker_before) in &others_before {
        let client = clients
            .iter()
            .find(|client| client.index == *index)
            .context("慢消费者阶段缺少其余客户端")?;
        let stats = lock(&client.stats);
        ensure!(
            stats.connected == *connected_before
                && stats.disconnected + stats.recovering == *outage_before,
            "慢消费者冻结影响到了其余客户端 {index}: connected={} outage={}",
            stats.connected,
            stats.disconnected + stats.recovering
        );
        drop(stats);
        let progress = lock(&client.progress);
        ensure!(
            progress.connect_count == *worker_before,
            "慢消费者冻结导致其余客户端 {index} 工作连接重连: {}",
            progress.connect_count
        );
        ensure!(
            progress.writes_ok > *writes_before,
            "慢消费者冻结期间其余客户端 {index} 写入未推进"
        );
    }
    log.event(format!(
        "fault_end kind=slow_consumer recovered=true others_unaffected=true slow_connected={}",
        lock(&clients[slow_index].stats).connected
    ));

    // 3. 增量热更新：增删 HotSpare，不触发任何托管/工作连接重连。
    log.event("fault_begin kind=hot_reload action=add_spare");
    let before_reload = active_subscription_snapshot(&clients);
    let reload_offset = file_len(server_log);
    write_points_atomic(points_path, &points_toml(cfg.points, true))?;
    let added_line = wait_log_line(
        server_log,
        reload_offset,
        &["[ConfigReload]", "点位配置已增量应用", "会话与订阅保持"],
        Duration::from_secs(30),
    )
    .await?;
    log.event(format!(
        "fault_step kind=hot_reload added line={}",
        added_line.trim()
    ));
    sleep(Duration::from_millis(300)).await;
    ensure_no_reconnect_during(&clients, &before_reload, "热更新新增 HotSpare")?;
    let discovered = admin.discover().await?;
    let spare_node = discovered
        .get(SPARE_PATH)
        .cloned()
        .with_context(|| format!("热更新后未发现 {SPARE_PATH}"))?;
    let spare_writes = timeout(
        OP_TIMEOUT,
        write_values(
            admin.client(),
            &[(
                spare_node.clone(),
                ua::DataValue::new(ua::Variant::scalar(ua::Double::new(7.5))),
            )],
        ),
    )
    .await
    .context("写 HotSpare 超时")?
    .context("写 HotSpare 失败")?;
    ensure!(
        spare_writes
            .first()
            .is_some_and(|write| write.status.is_good()),
        "写 HotSpare 未返回 Good"
    );
    let spare_value = read_single_f64(admin.client(), &spare_node).await?;
    ensure!(
        (spare_value - 7.5).abs() < 0.001,
        "HotSpare 回读值异常: {spare_value}"
    );

    let remove_offset = file_len(server_log);
    log.event("fault_step kind=hot_reload action=remove_spare");
    write_points_atomic(points_path, &points_toml(cfg.points, false))?;
    let removed_line = wait_log_line(
        server_log,
        remove_offset,
        &["[ConfigReload]", "点位配置已增量应用", "会话与订阅保持"],
        Duration::from_secs(30),
    )
    .await?;
    log.event(format!(
        "fault_step kind=hot_reload removed line={}",
        removed_line.trim()
    ));
    sleep(Duration::from_millis(300)).await;
    ensure_no_reconnect_during(&clients, &before_reload, "热更新移除 HotSpare")?;
    let discovered_after_remove = admin.discover().await?;
    ensure!(
        !discovered_after_remove.contains_key(SPARE_PATH),
        "移除 HotSpare 后仍可发现 {SPARE_PATH}"
    );
    wait_progress_and_subscriptions(&clients, 1, Duration::from_secs(30)).await?;
    log.event("fault_end kind=hot_reload add_remove_checked=true reconnects=0");

    // 4. 证书轮换：覆盖 server.der/server.key 触发进程内 UA_Server 重建，所有客户端重连。
    log.event("fault_begin kind=cert_rotation");
    let before_rotation_connected = active_snapshot_connected(&clients);
    let before_rotation_worker = active_snapshot_worker_connects(&clients);
    let rotation_offset = file_len(server_log);
    let pki = config_dir.join("pki");
    let (rotated_cert, rotated_key) =
        make_certificate(&pki, "server-rotated", "urn:dtsp:opcua:server")?;
    fs::copy(&rotated_cert, pki.join("server.der"))
        .with_context(|| format!("覆盖 server.der 失败: {}", rotated_cert.display()))?;
    fs::copy(&rotated_key, pki.join("server.key"))
        .with_context(|| format!("覆盖 server.key 失败: {}", rotated_key.display()))?;
    let rotation_line = wait_log_line(
        server_log,
        rotation_offset,
        &["[CertReload]", "已重新加载安全配置并重启"],
        Duration::from_secs(45),
    )
    .await?;
    log.event(format!(
        "fault_step kind=cert_rotation server_rebuilt=true line={}",
        rotation_line.trim()
    ));
    wait_all_clients_reconnected(
        &clients,
        &before_rotation_connected,
        &before_rotation_worker,
        Duration::from_secs(45),
    )
    .await?;
    admin.reconnect().await?;
    let active_after_rotation = active_client_count(&clients);
    wait_session_count(
        &admin,
        expected_sessions(active_after_rotation),
        Duration::from_secs(30),
    )
    .await?;
    wait_progress_and_subscriptions(&clients, 1, Duration::from_secs(45)).await?;
    log.event(format!(
        "fault_end kind=cert_rotation recovered=true active={active_after_rotation}"
    ));

    // 5. 客户端异常退出：直接丢弃连接（无 CloseSession），其余客户端不受影响。
    log.event("fault_begin kind=client_abnormal_exit client=2");
    clients[2].abort_abruptly().await;
    ensure!(server.is_running()?, "客户端异常退出后 Server 不应退出");
    wait_progress_and_subscriptions(&clients, 1, Duration::from_secs(30)).await?;
    let remaining_after_abnormal = active_client_count(&clients);
    let observed_sessions = admin.session_count().await;
    log.event(format!(
        "fault_step kind=client_abnormal_exit remaining={remaining_after_abnormal} sessions_observed={observed_sessions:?}"
    ));
    log.event(format!(
        "fault_end kind=client_abnormal_exit remaining={remaining_after_abnormal} others_unaffected=true"
    ));

    // 6. Server 重启：等待客户端感知中断后重启，验证会话/订阅恢复与写入顺序。
    log.event("fault_begin kind=server_restart");
    let before_restart_connected = active_snapshot_connected(&clients);
    let before_restart_worker = active_snapshot_worker_connects(&clients);
    let down_started = Instant::now();
    server.stop();
    log.event("fault_step kind=server_restart server_stopped");
    wait_all_clients_outage(&clients, Duration::from_secs(20)).await?;
    let down_elapsed = down_started.elapsed();
    if down_elapsed < Duration::from_secs(1) {
        sleep(Duration::from_secs(1) - down_elapsed).await;
    }
    server.restart(config_dir)?;
    recorder.set_pid(server.pid());
    log.event(format!(
        "fault_step kind=server_restart restarted pid={}",
        server.pid()
    ));
    wait_all_clients_reconnected(
        &clients,
        &before_restart_connected,
        &before_restart_worker,
        Duration::from_secs(45),
    )
    .await?;
    admin.reconnect().await?;
    let active_after_restart = active_client_count(&clients);
    wait_session_count(
        &admin,
        expected_sessions(active_after_restart),
        Duration::from_secs(30),
    )
    .await?;
    wait_progress_and_subscriptions(&clients, 1, Duration::from_secs(45)).await?;
    log.event(format!(
        "fault_end kind=server_restart recovered=true active={active_after_restart}"
    ));

    // 收尾稳态运行与资源采样。
    let hold = cfg
        .steady
        .max(cfg.read_interval + Duration::from_millis(200));
    log.event(format!(
        "phase=hold_begin seconds={:.1}",
        hold.as_secs_f64()
    ));
    sleep(hold).await;
    wait_writes_and_reads(&clients, 1, 1, Duration::from_secs(30)).await?;
    wait_subscription_catchup(&clients, Duration::from_secs(30)).await?;
    log.event("phase=hold_end");

    log.event("phase=cleanup begin");
    stop_all_gracefully(&mut clients, &mut admin).await?;
    wait_session_count(&admin, 1, Duration::from_secs(30)).await?;
    ensure!(server.is_running()?, "清理后 Server 不应退出");
    ensure_no_order_violation(&clients)?;
    let summary = collect_summary(&clients, cfg.points);
    log.event("phase=cleanup sessions=1 active=0");
    admin.shutdown().await;
    server.stop();
    Ok(summary)
}

#[tokio::test]
#[ignore = "手动执行：多客户端与故障组合场景（默认 20 客户端；MC_CLIENTS=5/20 可用）"]
async fn multi_client_fault_combo() -> Result<()> {
    let cfg = ScenarioConfig::from_env()?;
    let artifact_dir = ScenarioConfig::artifact_dir();
    run_fault_combo(cfg, artifact_dir).await
}
