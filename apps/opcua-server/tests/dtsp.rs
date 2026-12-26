//! fake DTSP 端到端测试：通过子进程运行真实 `run_server_with_source` + async-opcua
//! `DtspSource`，父进程只通过文件控制 fake producer / 写回调，并用 async-opcua Client
//! 验证 Read、Subscription、Client Write 写回与 generation 热重载。

use anyhow::{Context, Result, bail};
use comm_core::{PointQuality, PointValue};
use comm_opcua::{
    client::{
        ClientHandle, NodeRef, PointUpdate, SubscriptionOptions, SubscriptionSession,
        browse_objects, call_method_with_default_timeout, connect_checked, resolve_namespace,
        write_typed_value,
    },
    mapping::datetime_to_system_time,
    security::SecuritySettings,
};
use comm_simulation::{
    DtspHandle, DtspSource, DtspStatsSnapshot, DtspWriteError, DtspWriteHandler,
};
use opcua::types::{DataValue, Variant};
use std::{
    fs::{self, OpenOptions},
    io::Write as _,
    net::TcpListener,
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::atomic::{AtomicU64, Ordering},
    thread,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
use tokio::{sync::mpsc, time::timeout};

const NAMESPACE_URI: &str = "urn:dtsp:opcua:lab";

/// 父进程串行执行会拉起真实 Server 子进程的用例，避免临时端口竞争。
static TEST_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// 一个只读遥测点 + 一个可写设定值点。
const DTSP_POINTS: &str = r#"[[objects]]
id = "Process"
browse_name = "Process"
display_name = "DTSP Process"

[[points]]
id = "Temperature"
parent = "Process"
browse_name = "Temperature"
display_name = "Temperature"
point_kind = "telemetry"
data_type = "double"
initial_value = 25.0
access = "read_only"

[points.dtsp]
id = "line1.reactor.temperature"

[[points]]
id = "ValveOpening"
parent = "Process"
browse_name = "ValveOpening"
display_name = "ValveOpening"
point_kind = "setpoint"
data_type = "double"
initial_value = 50.0
access = "read_write"

[points.write_limits]
min = 0.0
max = 100.0

[points.dtsp]
id = "line1.valve.opening"

[[methods]]
id = "SetValveOpening"
display_name = "Set Valve Opening"
parent = "Process"
role = "operator"
target = "ValveOpening"
input_args = [{ name = "Opening", type = "double" }]
output_args = [{ name = "Current", type = "double" }]
idempotent = true
"#;

/// 与 [`DTSP_POINTS`] 保持完全相同的点位/类型/访问级别，仅替换阀门点的 DTSP ID；
/// 用于验证仅 DTSP 映射变更时的 generation 热更新（完整点位结构热重载属 T12）。
fn dtsp_points_with_valve(valve_dtsp_id: &str) -> String {
    format!(
        r#"[[objects]]
id = "Process"
browse_name = "Process"
display_name = "DTSP Process"

[[points]]
id = "Temperature"
parent = "Process"
browse_name = "Temperature"
display_name = "Temperature"
point_kind = "telemetry"
data_type = "double"
initial_value = 25.0
access = "read_only"

[points.dtsp]
id = "line1.reactor.temperature"

[[points]]
id = "ValveOpening"
parent = "Process"
browse_name = "ValveOpening"
display_name = "ValveOpening"
point_kind = "setpoint"
data_type = "double"
initial_value = 50.0
access = "read_write"

[points.write_limits]
min = 0.0
max = 100.0

[points.dtsp]
id = "{valve_dtsp_id}"
"#
    )
}

fn temp_dir(label: &str) -> PathBuf {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let unique = NEXT.fetch_add(1, Ordering::Relaxed);
    std::env::temp_dir().join(format!(
        "opcua-lab-dtsp-{label}-{}-{unique}",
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
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn server_toml(port: u16) -> String {
    format!(
        r#"[application]
name = "OPC UA DTSP test server"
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

fn free_port() -> Result<u16> {
    let listener = TcpListener::bind("127.0.0.1:0").context("绑定临时端口失败")?;
    let port = listener.local_addr()?.port();
    drop(listener);
    Ok(port)
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct FakeStatus {
    generation: i64,
    mapped: usize,
    published: u64,
    coalesced: u64,
    invalid: u64,
    dropped_unknown: u64,
    discarded: u64,
    write_applied: u64,
    write_rejected: u64,
    write_dropped: u64,
}

fn append_file_line(path: &Path, line: &str) {
    let Ok(mut file) = OpenOptions::new().create(true).append(true).open(path) else {
        return;
    };
    let _ = file.write_all(format!("{line}\n").as_bytes());
    let _ = file.flush();
}

fn format_status_line(stats: &DtspStatsSnapshot) -> String {
    let generation = stats
        .mapping_generation
        .map_or(-1, |generation| generation as i64);
    format!(
        "stats|generation={generation}|mapped={}|published={}|coalesced={}|invalid={}|dropped={}|discarded={}|write_applied={}|write_rejected={}|write_dropped={}",
        stats.mapped_points,
        stats.published,
        stats.coalesced,
        stats.invalid_samples,
        stats.dropped_unknown,
        stats.discarded_samples,
        stats.write_applied,
        stats.write_rejected,
        stats.write_dropped,
    )
}

fn parse_status_line(line: &str) -> Option<FakeStatus> {
    let line = line.strip_prefix("stats|")?;
    let mut status = FakeStatus {
        generation: -1,
        ..FakeStatus::default()
    };
    for field in line.split('|') {
        let (key, value) = field.split_once('=')?;
        let number = value.parse::<i64>().ok()?;
        match key {
            "generation" => status.generation = number,
            "mapped" => status.mapped = usize::try_from(number).ok()?,
            "published" => status.published = u64::try_from(number).ok()?,
            "coalesced" => status.coalesced = u64::try_from(number).ok()?,
            "invalid" => status.invalid = u64::try_from(number).ok()?,
            "dropped" => status.dropped_unknown = u64::try_from(number).ok()?,
            "discarded" => status.discarded = u64::try_from(number).ok()?,
            "write_applied" => status.write_applied = u64::try_from(number).ok()?,
            "write_rejected" => status.write_rejected = u64::try_from(number).ok()?,
            "write_dropped" => status.write_dropped = u64::try_from(number).ok()?,
            _ => {}
        }
    }
    Some(status)
}

fn apply_fake_command(handle: &DtspHandle, line: &str) {
    let parts: Vec<&str> = line.split('|').collect();
    match parts.as_slice() {
        ["update" | "reconnect", dtsp_id, value, time_ms] => {
            let (Ok(value), Ok(time_ms)) = (value.parse::<f64>(), time_ms.parse::<u64>()) else {
                return;
            };
            handle.publish_with_time(
                *dtsp_id,
                PointValue::Double(value),
                UNIX_EPOCH + Duration::from_millis(time_ms),
            );
        }
        ["disconnect", dtsp_id] => handle.publish_bad(*dtsp_id),
        _ => {}
    }
}

fn spawn_fake_producer(handle: DtspHandle, command_path: PathBuf, status_path: PathBuf) {
    thread::spawn(move || {
        let mut processed_lines = 0usize;
        let mut last_stats: Option<DtspStatsSnapshot> = None;
        loop {
            let stats = handle.stats();
            if last_stats != Some(stats) {
                append_file_line(&status_path, &format_status_line(&stats));
                last_stats = Some(stats);
            }
            if let Ok(text) = fs::read_to_string(&command_path) {
                let complete_end = text.rfind('\n').map_or(0, |index| index + 1);
                let lines: Vec<&str> = text[..complete_end].lines().collect();
                if lines.len() > processed_lines {
                    for line in &lines[processed_lines..] {
                        apply_fake_command(&handle, line);
                    }
                    processed_lines = lines.len();
                }
            }
            thread::sleep(Duration::from_millis(5));
        }
    });
}

/// fake DTSP 写回调：记录收到的 `(dtsp_id, value)`，可选在首次调用时阻塞以制造
/// “旧代次写回请求仍在队列中”的确定性窗口。
struct FakeDtspHandler {
    write_path: PathBuf,
    gate_file: Option<PathBuf>,
    calls: usize,
}

impl FakeDtspHandler {
    fn new(write_path: PathBuf, gate_file: Option<PathBuf>) -> Self {
        Self {
            write_path,
            gate_file,
            calls: 0,
        }
    }
}

impl DtspWriteHandler for FakeDtspHandler {
    fn apply_write(&mut self, dtsp_id: &str, value: &PointValue) -> Result<(), DtspWriteError> {
        let line = format!("write|{dtsp_id}|{value:?}");
        let mut file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.write_path)
            .map_err(|error| DtspWriteError::new(format!("打开写回日志失败: {error}")))?;
        file.write_all(format!("{line}\n").as_bytes())
            .and_then(|()| file.flush())
            .map_err(|error| DtspWriteError::new(format!("写入写回日志失败: {error}")))?;

        self.calls += 1;
        if self.calls == 1
            && let Some(gate_file) = &self.gate_file
        {
            let deadline = Instant::now() + Duration::from_secs(15);
            while !gate_file.exists() {
                if Instant::now() >= deadline {
                    return Err(DtspWriteError::new("等待测试 gate 超时"));
                }
                thread::sleep(Duration::from_millis(10));
            }
        }
        Ok(())
    }
}

fn required_env_path(name: &str) -> Result<PathBuf> {
    std::env::var_os(name)
        .map(PathBuf::from)
        .with_context(|| format!("缺少测试环境变量 {name}"))
}

/// 由 [`FakeDtspServer`] 以子进程方式调用的 fake DTSP 服务入口。
///
/// 正常测试运行时该用例被 `#[ignore]` 跳过；若手动 `--ignored` 运行但未带
/// `OPCUA_DTSP_TEST_HELPER` 环境变量则立即返回，避免挂住。
#[test]
#[ignore = "由 FakeDtspServer 作为子进程调用"]
fn dtsp_fake_server_process() -> Result<()> {
    if std::env::var_os("OPCUA_DTSP_TEST_HELPER").is_none() {
        return Ok(());
    }
    let server_path = required_env_path("OPCUA_DTSP_TEST_SERVER_TOML")?;
    let points_path = required_env_path("OPCUA_DTSP_TEST_POINTS_TOML")?;
    let command_path = required_env_path("OPCUA_DTSP_TEST_COMMAND_FILE")?;
    let status_path = required_env_path("OPCUA_DTSP_TEST_STATUS_FILE")?;
    let write_path = required_env_path("OPCUA_DTSP_TEST_WRITE_FILE")?;
    let gate_path = required_env_path("OPCUA_DTSP_TEST_GATE_FILE")?;

    let app = comm_config::load_config(&server_path)?;
    comm_config::validate_config(&app)?;
    let connections =
        comm_config::OpcuaConnections::from_config(&app, comm_config::OpcuaRole::Server);
    let points = comm_points::load_points(&points_path)?;
    comm_points::validate_points(&points)?;

    let gate_file = (std::env::var("OPCUA_DTSP_TEST_GATE_FIRST_WRITE").as_deref() == Ok("1"))
        .then_some(gate_path);
    let (source, handle) = DtspSource::new("DTSP", FakeDtspHandler::new(write_path, gate_file));
    spawn_fake_producer(handle, command_path, status_path);
    comm_opcua::run_server_with_source(
        &connections,
        &points,
        Some(&points_path),
        Some(&server_path),
        Box::new(source),
    )
}

fn log_tail_of(path: &Path) -> String {
    fs::read_to_string(path)
        .map(|text| {
            let lines: Vec<&str> = text.lines().collect();
            let start = lines.len().saturating_sub(20);
            lines[start..].join("\n")
        })
        .unwrap_or_default()
}

async fn connect_server_process(
    child: &mut Child,
    endpoint: &str,
    log_path: &Path,
) -> Result<ClientHandle> {
    let deadline = Instant::now() + Duration::from_secs(30);
    let security = SecuritySettings::default();
    loop {
        if let Some(status) = child.try_wait().context("检查子进程状态失败")? {
            bail!(
                "Server 进程提前退出（{status}）；server.log:\n{}",
                log_tail_of(log_path)
            );
        }
        match connect_checked(endpoint, Duration::from_secs(2), &security).await {
            Ok(client) => return Ok(client),
            Err(_error) if Instant::now() < deadline => {
                tokio::time::sleep(Duration::from_millis(200)).await;
            }
            Err(error) => {
                return Err(error).with_context(|| {
                    format!(
                        "Server 在 30s 内未变为可连接；server.log:\n{}",
                        log_tail_of(log_path)
                    )
                });
            }
        }
    }
}

struct ChildGuard(Child);

impl Drop for ChildGuard {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// 以当前测试可执行文件自身为宿主启动 fake DTSP 服务进程。
struct FakeDtspServer {
    child: Child,
    _config: TempConfig,
    endpoint: String,
    points_path: PathBuf,
    command_path: PathBuf,
    status_path: PathBuf,
    write_path: PathBuf,
    gate_path: PathBuf,
    log_path: PathBuf,
}

impl FakeDtspServer {
    fn start(points_toml: &str, gate_first_write: bool) -> Result<Self> {
        let port = free_port()?;
        let config = TempConfig::write(&server_toml(port), points_toml)?;
        let root = config.dir().to_path_buf();
        let config_dir = root.join("config");
        let points_path = config_dir.join("points.toml");
        let server_path = config_dir.join("server.toml");
        let command_path = root.join("dtsp_commands.log");
        let status_path = root.join("dtsp_status.log");
        let write_path = root.join("dtsp_writes.log");
        let gate_path = root.join("dtsp_release_write.gate");
        let log_path = root.join("server.log");
        fs::write(&command_path, b"")?;
        fs::write(&status_path, b"")?;
        fs::write(&write_path, b"")?;
        let log = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&log_path)
            .context("创建子进程日志文件失败")?;
        let log_err = log.try_clone().context("复制子进程日志句柄失败")?;

        let executable = std::env::current_exe().context("获取测试可执行文件路径失败")?;
        let mut command = Command::new(executable);
        command
            .current_dir(config.dir())
            .args([
                "--ignored",
                "--exact",
                "dtsp_fake_server_process",
                "--nocapture",
                "--test-threads=1",
            ])
            .env("OPCUA_DTSP_TEST_HELPER", "1")
            .env("OPCUA_DTSP_TEST_SERVER_TOML", &server_path)
            .env("OPCUA_DTSP_TEST_POINTS_TOML", &points_path)
            .env("OPCUA_DTSP_TEST_COMMAND_FILE", &command_path)
            .env("OPCUA_DTSP_TEST_STATUS_FILE", &status_path)
            .env("OPCUA_DTSP_TEST_WRITE_FILE", &write_path)
            .env("OPCUA_DTSP_TEST_GATE_FILE", &gate_path)
            .env(
                "OPCUA_DTSP_TEST_GATE_FIRST_WRITE",
                if gate_first_write { "1" } else { "0" },
            )
            .stdout(Stdio::from(log))
            .stderr(Stdio::from(log_err));
        let child = command.spawn().context("启动 fake DTSP 子进程失败")?;

        Ok(Self {
            child,
            _config: config,
            endpoint: format!("opc.tcp://127.0.0.1:{port}"),
            points_path,
            command_path,
            status_path,
            write_path,
            gate_path,
            log_path,
        })
    }

    fn log_tail(&self) -> String {
        log_tail_of(&self.log_path)
    }

    async fn connect_client(&mut self) -> Result<ClientHandle> {
        connect_server_process(&mut self.child, &self.endpoint, &self.log_path).await
    }

    fn send_command(&self, line: &str) -> Result<()> {
        let mut file = OpenOptions::new()
            .append(true)
            .open(&self.command_path)
            .context("打开 fake DTSP 命令文件失败")?;
        file.write_all(format!("{line}\n").as_bytes())?;
        file.flush()?;
        Ok(())
    }

    fn write_points(&self, points_toml: &str) -> Result<()> {
        fs::write(&self.points_path, points_toml).context("写入更新后的 points.toml 失败")?;
        Ok(())
    }

    fn release_write_gate(&self) -> Result<()> {
        fs::write(&self.gate_path, b"release").context("释放写回调 gate 失败")?;
        Ok(())
    }

    fn read_stats(&self) -> Option<FakeStatus> {
        let text = fs::read_to_string(&self.status_path).ok()?;
        let complete_end = text.rfind('\n').map_or(0, |index| index + 1);
        text[..complete_end]
            .lines()
            .rev()
            .find(|line| line.starts_with("stats|"))
            .and_then(parse_status_line)
    }

    fn read_write_log(&self) -> Result<String> {
        fs::read_to_string(&self.write_path).context("读取 fake DTSP 写回调日志失败")
    }

    async fn wait_stats(
        &self,
        label: &str,
        mut predicate: impl FnMut(&FakeStatus) -> bool,
    ) -> Result<FakeStatus> {
        let deadline = Instant::now() + Duration::from_secs(15);
        loop {
            if let Some(stats) = self.read_stats()
                && predicate(&stats)
            {
                return Ok(stats);
            }
            if Instant::now() >= deadline {
                bail!(
                    "等待超时: {label}；当前状态: {:?}；server.log:\n{}",
                    self.read_stats(),
                    self.log_tail()
                );
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    async fn wait_write_line(&self, expected: &str) -> Result<()> {
        let deadline = Instant::now() + Duration::from_secs(15);
        loop {
            let log = self.read_write_log()?;
            if log.lines().any(|line| line == expected) {
                return Ok(());
            }
            if Instant::now() >= deadline {
                bail!(
                    "等待写回调日志超时: {expected}；当前日志: {log:?}；server.log:\n{}",
                    self.log_tail()
                );
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }
}

impl Drop for FakeDtspServer {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn double_of(data_value: &DataValue) -> Option<f64> {
    match data_value.value.as_ref()? {
        Variant::Double(value) => Some(*value),
        _ => None,
    }
}

fn source_time_of(data_value: &DataValue) -> Option<SystemTime> {
    data_value
        .source_timestamp
        .as_ref()
        .and_then(datetime_to_system_time)
}

fn is_good(data_value: &DataValue) -> bool {
    data_value.status.is_none_or(|status| status.is_good())
}

fn is_bad(data_value: &DataValue) -> bool {
    data_value.status.is_some_and(|status| status.is_bad())
}

async fn wait_read_data_value(
    client: &ClientHandle,
    node: &comm_opcua::client::NodeRef,
    label: &str,
    mut predicate: impl FnMut(&DataValue) -> bool,
) -> Result<DataValue> {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let data_value = client
            .read_value(node.as_ua_node_id())
            .await
            .with_context(|| format!("读取点位失败: {label}"))?;
        if predicate(&data_value) {
            return Ok(data_value);
        }
        if Instant::now() >= deadline {
            bail!(
                "等待读取条件超时: {label}；当前值={:?}，状态={:?}，源时间={:?}",
                double_of(&data_value),
                data_value.status,
                source_time_of(&data_value)
            );
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

async fn wait_subscription_update(
    rx: &mut mpsc::Receiver<PointUpdate>,
    label: &str,
    mut predicate: impl FnMut(&PointUpdate) -> bool,
) -> Result<PointUpdate> {
    timeout(Duration::from_secs(10), async {
        loop {
            let update = rx.recv().await.context("订阅通道已关闭")?;
            if predicate(&update) {
                return Ok::<_, anyhow::Error>(update);
            }
        }
    })
    .await
    .with_context(|| format!("等待订阅通知超时: {label}"))?
}

#[tokio::test]
async fn dtsp_fake_producer_updates_bad_quality_and_recovers() -> Result<()> {
    let _guard = TEST_LOCK.lock().await;
    let mut server = FakeDtspServer::start(DTSP_POINTS, false)?;
    let client = server.connect_client().await?;
    server
        .wait_stats("初始 DTSP 映射生效", |stats| {
            stats.generation == 0 && stats.mapped == 2
        })
        .await?;

    let ns = resolve_namespace(&client, NAMESPACE_URI).await?;
    let temperature = browse_objects(&client, ns)
        .await?
        .remove("Process.Temperature")
        .context("未发现 Process.Temperature")?;

    let (tx, mut rx) = mpsc::channel(64);
    let options = SubscriptionOptions {
        publishing_interval: Duration::from_millis(100),
        sampling_interval: Some(Duration::from_millis(50)),
        ..SubscriptionOptions::default()
    };
    let subscription = SubscriptionSession::start(
        &client,
        &[("Process.Temperature".into(), temperature.clone())],
        tx,
        options,
    )
    .await?;
    let initial = wait_subscription_update(&mut rx, "订阅初始值", |update| {
        update.value.as_deref() == Some("25") && update.quality == PointQuality::Good
    })
    .await?;
    assert_eq!(initial.quality, PointQuality::Good);

    // 正常更新：值、质量与 DTSP 源时间戳同时到达 Read 与 Subscription。
    let first_ms = 1_700_000_123_456u64;
    server.send_command(&format!("update|line1.reactor.temperature|31.5|{first_ms}"))?;
    let good = wait_read_data_value(&client, &temperature, "Good 更新", |data_value| {
        is_good(data_value) && double_of(data_value) == Some(31.5)
    })
    .await?;
    assert_eq!(
        source_time_of(&good),
        Some(UNIX_EPOCH + Duration::from_millis(first_ms))
    );
    let update = wait_subscription_update(&mut rx, "Good 订阅通知", |update| {
        update.value.as_deref() == Some("31.5") && update.quality == PointQuality::Good
    })
    .await?;
    assert_eq!(
        update.source_time,
        Some(UNIX_EPOCH + Duration::from_millis(first_ms))
    );

    // 断开/采集失败：保留最近有效值与源时间，只把质量降为 Bad。
    server.send_command("disconnect|line1.reactor.temperature")?;
    let bad = wait_read_data_value(&client, &temperature, "断开 Bad", |data_value| {
        is_bad(data_value) && double_of(data_value) == Some(31.5)
    })
    .await?;
    assert_eq!(
        source_time_of(&bad),
        Some(UNIX_EPOCH + Duration::from_millis(first_ms))
    );
    let bad_update = wait_subscription_update(&mut rx, "Bad 订阅通知", |update| {
        update.quality == PointQuality::Bad
    })
    .await?;
    assert_eq!(bad_update.value.as_deref(), Some("31.5"));
    assert_eq!(
        bad_update.source_time,
        Some(UNIX_EPOCH + Duration::from_millis(first_ms))
    );

    // 恢复：必须等新的合法样本，恢复真实值与新源时间。
    let second_ms = first_ms + 5_000;
    server.send_command(&format!(
        "reconnect|line1.reactor.temperature|33.25|{second_ms}"
    ))?;
    let recovered = wait_read_data_value(&client, &temperature, "恢复 Good", |data_value| {
        is_good(data_value) && double_of(data_value) == Some(33.25)
    })
    .await?;
    assert_eq!(
        source_time_of(&recovered),
        Some(UNIX_EPOCH + Duration::from_millis(second_ms))
    );
    let recovered_update = wait_subscription_update(&mut rx, "恢复订阅通知", |update| {
        update.value.as_deref() == Some("33.25") && update.quality == PointQuality::Good
    })
    .await?;
    assert_eq!(
        recovered_update.source_time,
        Some(UNIX_EPOCH + Duration::from_millis(second_ms))
    );

    subscription.shutdown().await;
    client.disconnect().await?;
    Ok(())
}

#[tokio::test]
async fn dtsp_client_write_triggers_dtsp_writeback_callback() -> Result<()> {
    let _guard = TEST_LOCK.lock().await;
    let mut server = FakeDtspServer::start(DTSP_POINTS, false)?;
    let client = server.connect_client().await?;
    server
        .wait_stats("初始 DTSP 映射生效", |stats| {
            stats.generation == 0 && stats.mapped == 2
        })
        .await?;

    let ns = resolve_namespace(&client, NAMESPACE_URI).await?;
    let valve = browse_objects(&client, ns)
        .await?
        .remove("Process.ValveOpening")
        .context("未发现 Process.ValveOpening")?;

    write_typed_value(&client, valve.clone(), "73.5").await?;
    assert_eq!(
        comm_opcua::client::read_typed_value(&client, valve.clone()).await?,
        "73.5"
    );
    server
        .wait_write_line("write|line1.valve.opening|Double(73.5)")
        .await?;
    server
        .wait_stats("写回调成功计数", |stats| stats.write_applied == 1)
        .await?;

    // 写回后 DTSP 再次发布权威值，客户端读值与源时间戳随之更新。
    let feedback_ms = 1_700_000_223_456u64;
    server.send_command(&format!("update|line1.valve.opening|74.25|{feedback_ms}"))?;
    let feedback = wait_read_data_value(&client, &valve, "DTSP 写回后权威值", |data_value| {
        is_good(data_value) && double_of(data_value) == Some(74.25)
    })
    .await?;
    assert_eq!(
        source_time_of(&feedback),
        Some(UNIX_EPOCH + Duration::from_millis(feedback_ms))
    );
    assert_eq!(
        comm_opcua::client::read_typed_value(&client, valve.clone()).await?,
        "74.25"
    );

    client.disconnect().await?;
    Ok(())
}

#[tokio::test]
async fn dtsp_hot_reload_drops_stale_writeback_and_stops_old_mapping() -> Result<()> {
    let _guard = TEST_LOCK.lock().await;
    let mut server = FakeDtspServer::start(&dtsp_points_with_valve("line1.valve.old"), true)?;
    let client = server.connect_client().await?;
    server
        .wait_stats("初始 DTSP 映射生效", |stats| {
            stats.generation == 0 && stats.mapped == 2
        })
        .await?;

    let ns = resolve_namespace(&client, NAMESPACE_URI).await?;
    let valve = browse_objects(&client, ns)
        .await?
        .remove("Process.ValveOpening")
        .context("未发现 Process.ValveOpening")?;

    // 第一次写入进入写回调后被 gate 阻塞，制造旧 generation 请求仍在队列中的窗口。
    write_typed_value(&client, valve.clone(), "61").await?;
    assert_eq!(
        comm_opcua::client::read_typed_value(&client, valve.clone()).await?,
        "61"
    );
    server
        .wait_write_line("write|line1.valve.old|Double(61.0)")
        .await?;

    // worker 仍阻塞在第一次写回调时，第二次写入只落到 PointStore 并进入写回队列。
    write_typed_value(&client, valve.clone(), "77").await?;
    assert_eq!(
        comm_opcua::client::read_typed_value(&client, valve.clone()).await?,
        "77"
    );

    // 热重载把同一点位从旧 DTSP ID 改映射到新 DTSP ID，再释放 gate。
    server.write_points(&dtsp_points_with_valve("line1.valve.new"))?;
    server
        .wait_stats("热重载 generation=1", |stats| {
            stats.generation == 1 && stats.mapped == 2
        })
        .await?;
    server.release_write_gate()?;
    server
        .wait_stats("旧代次待写回请求被丢弃", |stats| {
            stats.write_applied >= 1 && stats.write_dropped >= 1
        })
        .await?;
    assert_eq!(
        comm_opcua::client::read_typed_value(&client, valve.clone()).await?,
        "77"
    );
    let log = server.read_write_log()?;
    assert!(
        log.contains("write|line1.valve.old|Double(61.0)"),
        "旧代次已开始的写回调应保留记录: {log:?}"
    );
    assert!(
        !log.contains("Double(77.0)"),
        "热重载前入队的 77 不应再写往新映射: {log:?}"
    );

    // 旧 DTSP ID 的样本在新 generation 下必须被丢弃，不更新点位。
    server.send_command("update|line1.valve.old|12.5|1700000323456")?;
    server
        .wait_stats("旧 DTSP ID 样本被丢弃", |stats| {
            stats.dropped_unknown >= 1
        })
        .await?;
    assert_eq!(
        comm_opcua::client::read_typed_value(&client, valve.clone()).await?,
        "77"
    );

    // 新 DTSP ID 的样本正常更新，随后客户端写入路由到新 DTSP ID。
    let new_ms = 1_700_000_324_456u64;
    server.send_command(&format!("update|line1.valve.new|42|{new_ms}"))?;
    let mapped = wait_read_data_value(
        &client,
        &valve,
        "新映射 DTSP 样本生效",
        |data_value| is_good(data_value) && double_of(data_value) == Some(42.0),
    )
    .await?;
    assert_eq!(
        source_time_of(&mapped),
        Some(UNIX_EPOCH + Duration::from_millis(new_ms))
    );

    write_typed_value(&client, valve.clone(), "88").await?;
    server
        .wait_write_line("write|line1.valve.new|Double(88.0)")
        .await?;
    server
        .wait_stats("新映射写回调成功", |stats| stats.write_applied >= 2)
        .await?;
    let final_log = server.read_write_log()?;
    assert!(
        !final_log.contains("Double(77.0)"),
        "旧代次写回 77 在后续流程中也不应出现: {final_log:?}"
    );

    client.disconnect().await?;
    Ok(())
}

#[tokio::test]
async fn dtsp_method_write_is_forwarded_to_write_back() -> Result<()> {
    let _guard = TEST_LOCK.lock().await;
    let mut server = FakeDtspServer::start(DTSP_POINTS, false)?;
    let client = server.connect_client().await?;
    server
        .wait_stats("初始 DTSP 映射生效", |stats| {
            stats.generation == 0 && stats.mapped == 2
        })
        .await?;

    let ns = resolve_namespace(&client, NAMESPACE_URI).await?;
    let process = NodeRef::string(ns, "Process");
    let method = NodeRef::string(ns, "SetValveOpening");
    let valve = NodeRef::string(ns, "ValveOpening");

    let out = call_method_with_default_timeout(&client, process, method, &[Variant::Double(66.5)])
        .await
        .context("调用 SetValveOpening 失败")?;
    assert_eq!(out.as_ref(), &[Variant::Double(66.5)]);
    assert_eq!(
        comm_opcua::client::read_typed_value(&client, valve).await?,
        "66.5"
    );
    server
        .wait_write_line("write|line1.valve.opening|Double(66.5)")
        .await?;
    server
        .wait_stats("方法触发写回调成功", |stats| {
            stats.write_applied >= 1
        })
        .await?;
    let log = server.read_write_log()?;
    assert!(
        log.contains("write|line1.valve.opening|Double(66.5)"),
        "方法写入应进入 DTSP 写回队列: {log:?}"
    );

    client.disconnect().await?;
    Ok(())
}

#[tokio::test]
async fn opcua_server_binary_accepts_dtsp_source() -> Result<()> {
    let _guard = TEST_LOCK.lock().await;
    let port = free_port()?;
    let config = TempConfig::write(&server_toml(port), DTSP_POINTS)?;
    let log_path = config.dir().join("cli-server.log");
    let log = OpenOptions::new()
        .create(true)
        .append(true)
        .open(&log_path)
        .context("创建 CLI 测试日志失败")?;
    let log_err = log.try_clone().context("复制 CLI 测试日志句柄失败")?;
    let child = Command::new(env!("CARGO_BIN_EXE_opcua-server"))
        .current_dir(config.dir())
        .args([
            "--config",
            "config/server.toml",
            "--points",
            "config/points.toml",
            "--source",
            "dtsp",
        ])
        .stdout(Stdio::from(log))
        .stderr(Stdio::from(log_err))
        .spawn()
        .context("启动 opcua-server 二进制失败")?;
    let mut child = ChildGuard(child);
    let endpoint = format!("opc.tcp://127.0.0.1:{port}");
    let client = connect_server_process(&mut child.0, &endpoint, &log_path).await?;

    let ns = resolve_namespace(&client, NAMESPACE_URI).await?;
    let temperature = comm_opcua::client::NodeRef::string(ns, "Temperature");
    let data_value = client.read_value(temperature.as_ua_node_id()).await?;
    assert!(is_good(&data_value), "初始点位应为 Good");
    assert_eq!(double_of(&data_value), Some(25.0));

    let log_text = fs::read_to_string(&log_path).unwrap_or_default();
    assert!(
        log_text.contains("DTSP 数据源已就绪"),
        "启动日志应说明 DTSP 数据源已接线: {log_text}"
    );
    assert!(
        log_text.contains("未内置真实 DTSP SDK"),
        "启动日志应说明真实 SDK 尚未注入: {log_text}"
    );

    client.disconnect().await?;
    Ok(())
}

#[tokio::test]
async fn dtsp_time_boundaries_drive_stale_with_long_publish_interval() -> Result<()> {
    let _guard = TEST_LOCK.lock().await;
    let points = DTSP_POINTS.replace(
        "[points.dtsp]\nid = \"line1.reactor.temperature\"",
        "[points.dtsp]\nid = \"line1.reactor.temperature\"\nstale_after_ms = 600",
    );
    assert!(
        points.contains("stale_after_ms = 600"),
        "测试点表应成功注入 DTSP 数据源级阈值"
    );
    let mut server = FakeDtspServer::start(&points, false)?;
    let client = server.connect_client().await?;
    server
        .wait_stats("初始 DTSP 映射生效", |stats| {
            stats.generation == 0 && stats.mapped == 2
        })
        .await?;

    let ns = resolve_namespace(&client, NAMESPACE_URI).await?;
    let temperature = browse_objects(&client, ns)
        .await?
        .remove("Process.Temperature")
        .context("未发现 Process.Temperature")?;

    // 设备采集时间早于本地很久（时钟偏移）：按本地接收时刻仍须判 Good，并原样保留 SourceTimestamp。
    let past_ms = 1_700_000_123_456u64;
    server.send_command(&format!("update|line1.reactor.temperature|31.5|{past_ms}"))?;
    let past_expected = UNIX_EPOCH + Duration::from_millis(past_ms);
    let good = wait_read_data_value(&client, &temperature, "旧 SourceTimestamp 仍 Good", |dv| {
        is_good(dv) && double_of(dv) == Some(31.5)
    })
    .await?;
    assert_eq!(source_time_of(&good), Some(past_expected));

    // 发布间隔（900ms）大于陈旧阈值（600ms）：初始 Good 仍送达，随后下一次发布送达
    // Uncertain，且值/SourceTimestamp 保持为最后一次样本。
    let (tx, mut rx) = mpsc::channel(64);
    let options = SubscriptionOptions {
        publishing_interval: Duration::from_millis(900),
        sampling_interval: Some(Duration::from_millis(50)),
        queue_size: 10,
        ..SubscriptionOptions::default()
    };
    let subscription = SubscriptionSession::start(
        &client,
        &[("Process.Temperature".into(), temperature.clone())],
        tx,
        options,
    )
    .await?;
    let initial = wait_subscription_update(&mut rx, "初始 Good 订阅", |update| {
        update.value.as_deref() == Some("31.5") && update.quality == PointQuality::Good
    })
    .await?;
    assert_eq!(initial.source_time, Some(past_expected));
    let stale = wait_subscription_update(&mut rx, "跨发布周期 Uncertain", |update| {
        update.quality == PointQuality::Uncertain
    })
    .await?;
    assert_eq!(stale.value.as_deref(), Some("31.5"));
    assert_eq!(stale.source_time, Some(past_expected));
    let read_stale = wait_read_data_value(&client, &temperature, "Read 陈旧", |dv| {
        comm_opcua::mapping::status_to_quality(dv.status) == PointQuality::Uncertain
            && double_of(dv) == Some(31.5)
    })
    .await?;
    assert_eq!(source_time_of(&read_stale), Some(past_expected));

    // 设备时钟超前本地一小时：新样本仍按本地接收时刻恢复 Good，并保留未来 SourceTimestamp。
    let future_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .context("系统时间早于 UNIX_EPOCH")?
        .as_millis() as u64
        + 3_600_000;
    let future_expected = UNIX_EPOCH + Duration::from_millis(future_ms);
    server.send_command(&format!(
        "update|line1.reactor.temperature|32.5|{future_ms}"
    ))?;
    let future = wait_read_data_value(
        &client,
        &temperature,
        "未来 SourceTimestamp 仍 Good",
        |dv| is_good(dv) && double_of(dv) == Some(32.5),
    )
    .await?;
    assert_eq!(source_time_of(&future), Some(future_expected));
    let recovered = wait_subscription_update(&mut rx, "恢复 Good 订阅", |update| {
        update.value.as_deref() == Some("32.5") && update.quality == PointQuality::Good
    })
    .await?;
    assert_eq!(recovered.source_time, Some(future_expected));

    subscription.shutdown().await;
    client.disconnect().await?;
    Ok(())
}
