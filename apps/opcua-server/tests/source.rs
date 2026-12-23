//! 数据源注入端到端：`--source static` 时点位保持初始值，只随外部写入变化。

mod common;

use anyhow::{Context, Result, bail};
use comm_core::{PointQuality, PointValue};
use comm_dtsp_source::{
    DtspHandle, DtspSource, DtspStatsSnapshot, DtspWriteError, DtspWriteHandler,
};
use comm_opcua::{
    SIMULATION_UPDATES_NODE_ID,
    client::{
        ClientHandle, PointUpdate, SubscriptionOptions, SubscriptionSession, browse_objects,
        read_typed_value, resolve_namespace, write_typed_value,
    },
};
use common::{
    TempConfig, disconnect, free_port, server_toml, spawn_server_with_args, wait_connectable,
};
use open62541::{DataValue, ua};
use std::{
    fs::{self, OpenOptions},
    io::Write as _,
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    thread,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
use tokio::{sync::mpsc, task::LocalSet, time::timeout};

/// 模拟已开启的点位：默认数据源会自动递增，静态数据源必须保持初始值。
const SIM_ENABLED_POINTS: &str = r#"[[objects]]
id = "Process"
browse_name = "Process"
display_name = "Source Process"

[[points]]
id = "Pressure"
parent = "Process"
browse_name = "Pressure"
display_name = "Pressure"
data_type = "double"
initial_value = 1.2
access = "read_write"

[points.simulation]
enabled = true
interval_ms = 100
mode = "increment"
step = 0.1
min = 1.2
max = 2.0
"#;

/// 模拟采样周期 200ms 接近陈旧阈值 450ms：用于验证周期更新不会被误判为陈旧。
const SIM_NEAR_THRESHOLD_POINTS: &str = r#"[[objects]]
id = "Process"
browse_name = "Process"
display_name = "Source Process"

[[points]]
id = "Pressure"
parent = "Process"
browse_name = "Pressure"
display_name = "Pressure"
data_type = "double"
initial_value = 1.2
access = "read_only"
stale_after_ms = 450

[points.simulation]
enabled = true
interval_ms = 200
mode = "increment"
step = 0.1
min = 1.2
max = 5.0
"#;

#[tokio::test]
async fn static_source_keeps_initial_values_and_accepts_writes() -> Result<()> {
    let port = free_port()?;
    let endpoint = format!("opc.tcp://127.0.0.1:{port}");
    let config = TempConfig::write(port, &server_toml(port), SIM_ENABLED_POINTS)?;
    let mut server = spawn_server_with_args(config.dir(), &["--source", "static"])?;
    let client = wait_connectable(&endpoint).await?;
    let ns = resolve_namespace(&client, "urn:dtsp:opcua:lab").await?;

    let discovered = browse_objects(&client, ns).await?;
    let pressure = discovered
        .get("Process.Pressure")
        .expect("应发现 Pressure 点位");

    // 模拟 interval 100ms；等 1.5s 后仍应是初始值，证明数据源没有推送。
    tokio::time::sleep(Duration::from_millis(1500)).await;
    assert_eq!(read_typed_value(&client, pressure).await?, "1.200");

    let updates = ua::NodeId::string(ns, SIMULATION_UPDATES_NODE_ID);
    assert_eq!(read_typed_value(&client, &updates).await?, "0");

    // 外部写入不受影响：值只随写入变化。
    write_typed_value(&client, pressure, "1.75").await?;
    assert_eq!(read_typed_value(&client, pressure).await?, "1.750");
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(read_typed_value(&client, pressure).await?, "1.750");

    let _ = server.kill();
    let _ = server.wait();
    Ok(())
}

#[tokio::test]
async fn default_source_still_simulates() -> Result<()> {
    let port = free_port()?;
    let endpoint = format!("opc.tcp://127.0.0.1:{port}");
    let config = TempConfig::write(port, &server_toml(port), SIM_ENABLED_POINTS)?;
    let mut server = spawn_server_with_args(config.dir(), &[])?;
    let client = wait_connectable(&endpoint).await?;
    let ns = resolve_namespace(&client, "urn:dtsp:opcua:lab").await?;

    let updates = ua::NodeId::string(ns, SIMULATION_UPDATES_NODE_ID);
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    loop {
        let count: u64 = read_typed_value(&client, &updates).await?.parse()?;
        if count > 0 {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "默认数据源应在 5s 内产生模拟更新"
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }

    let _ = server.kill();
    let _ = server.wait();
    Ok(())
}

const NAMESPACE_URI: &str = "urn:dtsp:opcua:lab";

/// T4.3 时间边界测试点位：单点可配陈旧阈值，用于覆盖源时间偏差/回拨/断线缓存/Bad 恢复与订阅发布周期。
fn dtsp_time_boundary_points(stale_after_ms: u64) -> String {
    format!(
        r#"[[objects]]
id = "Process"
browse_name = "Process"
display_name = "Time Boundary Process"

[[points]]
id = "Temperature"
parent = "Process"
browse_name = "Temperature"
display_name = "Temperature"
point_kind = "telemetry"
data_type = "double"
initial_value = 20.0
access = "read_only"
stale_after_ms = {stale_after_ms}

[points.dtsp]
id = "line1.temperature"
"#
    )
}

/// T3.3 fake DTSP producer 集成测试点位：一个只读遥测点 + 一个可写设定值点。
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

[points.limits]
min = 0.0
max = 100.0

[points.dtsp]
id = "line1.valve.opening"
"#;

fn hot_reload_points(dtsp_id: &str) -> String {
    format!(
        r#"[[objects]]
id = "Process"
browse_name = "Process"
display_name = "DTSP Process"

[[points]]
id = "ValveOpening"
parent = "Process"
browse_name = "ValveOpening"
display_name = "ValveOpening"
point_kind = "setpoint"
data_type = "double"
initial_value = 50.0
access = "read_write"

[points.limits]
min = 0.0
max = 100.0

[points.dtsp]
id = "{dtsp_id}"
"#
    )
}

/// fake DTSP 子进程写入的状态快照（只用于测试断言）。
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

/// fake DTSP 写回调：记录收到的 (dtsp_id, value)，可选在首次调用时阻塞以制造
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
    fn apply_write(
        &mut self,
        dtsp_id: &str,
        value: &PointValue,
    ) -> std::result::Result<(), DtspWriteError> {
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

/// 以当前测试可执行文件自身为宿主启动 fake DTSP 服务进程（真实 OPC UA Server +
/// `DtspSource` 适配器），父进程通过文件与 fake producer/写回调交互。
struct FakeDtspServer {
    child: Child,
    _config: TempConfig,
    endpoint: String,
    points_path: PathBuf,
    command_path: PathBuf,
    status_path: PathBuf,
    write_path: PathBuf,
    gate_path: PathBuf,
}

impl FakeDtspServer {
    fn start(points_toml: &str, gate_first_write: bool) -> Result<Self> {
        let port = free_port()?;
        let config = TempConfig::write(port, &server_toml(port), points_toml)?;
        let root = config.dir().to_path_buf();
        let config_dir = root.join("config");
        let points_path = config_dir.join("points.toml");
        let server_path = config_dir.join("server.toml");
        let command_path = root.join("dtsp_commands.log");
        let status_path = root.join("dtsp_status.log");
        let write_path = root.join("dtsp_writes.log");
        let gate_path = root.join("dtsp_release_write.gate");
        fs::write(&command_path, b"")?;
        fs::write(&status_path, b"")?;
        fs::write(&write_path, b"")?;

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
            .stdout(Stdio::null())
            .stderr(Stdio::null());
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
        })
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
                bail!("等待超时: {label}；当前状态: {:?}", self.read_stats());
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
                bail!("等待写回调日志超时: {expected}；当前日志: {log:?}");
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

fn double_of(data_value: &DataValue<ua::Variant>) -> Option<f64> {
    data_value
        .value()?
        .to_scalar::<ua::Double>()
        .map(|value| value.value())
}

fn source_nanos(data_value: &DataValue<ua::Variant>) -> Option<i128> {
    data_value
        .source_timestamp()
        .map(|timestamp| timestamp.as_unix_timestamp_nanos())
}

fn ms_nanos(milliseconds: u64) -> i128 {
    i128::from(milliseconds) * 1_000_000
}

fn is_good(data_value: &DataValue<ua::Variant>) -> bool {
    data_value.status().is_none_or(|status| status.is_good())
}

fn is_bad(data_value: &DataValue<ua::Variant>) -> bool {
    data_value.status().is_some_and(|status| status.is_bad())
}

fn is_uncertain(data_value: &DataValue<ua::Variant>) -> bool {
    data_value.status() == Some(ua::StatusCode::UNCERTAIN)
}

async fn wait_read_data_value(
    client: &ClientHandle,
    node: &ua::NodeId,
    label: &str,
    mut predicate: impl FnMut(&DataValue<ua::Variant>) -> bool,
) -> Result<DataValue<ua::Variant>> {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let data_value = client
            .read_value(node)
            .await
            .with_context(|| format!("读取点位失败: {label}"))?;
        if predicate(&data_value) {
            return Ok(data_value);
        }
        if Instant::now() >= deadline {
            bail!(
                "等待读取条件超时: {label}；当前值={:?}，状态={:?}，源时间={:?}",
                double_of(&data_value),
                data_value.status(),
                source_nanos(&data_value)
            );
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

async fn wait_subscription_update(
    rx: &mut mpsc::UnboundedReceiver<PointUpdate>,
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
    let server = FakeDtspServer::start(DTSP_POINTS, false)?;
    let client = wait_connectable(&server.endpoint).await?;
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

    let local = LocalSet::new();
    local
        .run_until(async {
            let (tx, mut rx) = mpsc::unbounded_channel();
            let subscription = SubscriptionSession::start(
                &client,
                &[("Process.Temperature".into(), temperature.clone())],
                tx,
                SubscriptionOptions::default(),
            )
            .await?;
            let initial = wait_subscription_update(&mut rx, "订阅初始值", |update| {
                update.value.as_deref() == Some("25.000")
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
            assert_eq!(source_nanos(&good), Some(ms_nanos(first_ms)));
            let update = wait_subscription_update(&mut rx, "Good 订阅通知", |update| {
                update.value.as_deref() == Some("31.500") && update.quality == PointQuality::Good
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
            assert_eq!(source_nanos(&bad), Some(ms_nanos(first_ms)));
            let bad_update = wait_subscription_update(&mut rx, "Bad 订阅通知", |update| {
                update.quality == PointQuality::Bad
            })
            .await?;
            assert_eq!(bad_update.value.as_deref(), Some("31.500"));
            assert_eq!(
                bad_update.source_time,
                Some(UNIX_EPOCH + Duration::from_millis(first_ms))
            );

            // 恢复：必须等新的合法样本，恢复真实值与新源时间。
            let second_ms = first_ms + 5_000;
            server.send_command(&format!(
                "reconnect|line1.reactor.temperature|33.25|{second_ms}"
            ))?;
            let recovered =
                wait_read_data_value(&client, &temperature, "恢复 Good", |data_value| {
                    is_good(data_value) && double_of(data_value) == Some(33.25)
                })
                .await?;
            assert_eq!(source_nanos(&recovered), Some(ms_nanos(second_ms)));
            let recovered_update =
                wait_subscription_update(&mut rx, "恢复订阅通知", |update| {
                    update.value.as_deref() == Some("33.250")
                        && update.quality == PointQuality::Good
                })
                .await?;
            assert_eq!(
                recovered_update.source_time,
                Some(UNIX_EPOCH + Duration::from_millis(second_ms))
            );

            drop(subscription);
            Ok::<_, anyhow::Error>(())
        })
        .await?;

    disconnect(client).await;
    Ok(())
}

#[tokio::test]
async fn dtsp_client_write_triggers_dtsp_writeback_callback() -> Result<()> {
    let server = FakeDtspServer::start(DTSP_POINTS, false)?;
    let client = wait_connectable(&server.endpoint).await?;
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

    write_typed_value(&client, &valve, "73.5").await?;
    assert_eq!(read_typed_value(&client, &valve).await?, "73.500");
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
    assert_eq!(source_nanos(&feedback), Some(ms_nanos(feedback_ms)));
    assert_eq!(read_typed_value(&client, &valve).await?, "74.250");

    disconnect(client).await;
    Ok(())
}

#[tokio::test]
async fn dtsp_hot_reload_drops_stale_writeback_and_stops_old_mapping() -> Result<()> {
    let server = FakeDtspServer::start(&hot_reload_points("line1.valve.old"), true)?;
    let client = wait_connectable(&server.endpoint).await?;
    server
        .wait_stats("初始 DTSP 映射生效", |stats| {
            stats.generation == 0 && stats.mapped == 1
        })
        .await?;

    let ns = resolve_namespace(&client, NAMESPACE_URI).await?;
    let valve = browse_objects(&client, ns)
        .await?
        .remove("Process.ValveOpening")
        .context("未发现 Process.ValveOpening")?;

    // 第一次写入进入写回调后被 gate 阻塞，制造旧 generation 请求仍在队列中的窗口。
    write_typed_value(&client, &valve, "61").await?;
    assert_eq!(read_typed_value(&client, &valve).await?, "61.000");
    server
        .wait_write_line("write|line1.valve.old|Double(61.0)")
        .await?;

    // worker 仍阻塞在第一次写回调时，第二次写入只落到 PointStore 并进入写回队列。
    write_typed_value(&client, &valve, "77").await?;
    assert_eq!(read_typed_value(&client, &valve).await?, "77.000");

    // 热重载把同一点位从旧 DTSP ID 改映射到新 DTSP ID，再释放 gate。
    server.write_points(&hot_reload_points("line1.valve.new"))?;
    server
        .wait_stats("热重载 generation=1", |stats| {
            stats.generation == 1 && stats.mapped == 1
        })
        .await?;
    server.release_write_gate()?;
    server
        .wait_stats("旧代次待写回请求被丢弃", |stats| {
            stats.write_applied >= 1 && stats.write_dropped >= 1
        })
        .await?;
    assert_eq!(read_typed_value(&client, &valve).await?, "77.000");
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
    assert_eq!(read_typed_value(&client, &valve).await?, "77.000");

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
    assert_eq!(source_nanos(&mapped), Some(ms_nanos(new_ms)));

    write_typed_value(&client, &valve, "88").await?;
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

    disconnect(client).await;
    Ok(())
}

#[tokio::test]
async fn simulation_sampling_interval_near_threshold_stays_good() -> Result<()> {
    let port = free_port()?;
    let endpoint = format!("opc.tcp://127.0.0.1:{port}");
    let config = TempConfig::write(port, &server_toml(port), SIM_NEAR_THRESHOLD_POINTS)?;
    let mut server = spawn_server_with_args(config.dir(), &[])?;
    let client = wait_connectable(&endpoint).await?;
    let ns = resolve_namespace(&client, NAMESPACE_URI).await?;
    let pressure = browse_objects(&client, ns)
        .await?
        .remove("Process.Pressure")
        .context("未发现 Process.Pressure")?;

    // 模拟源每 200ms 更新一次，陈旧阈值 450ms：观察窗口内每次读取都应保持 Good，
    // 且能读到实际变化，排除“只因没有更新而保持初始值”的假通过。
    let mut observed_change = false;
    for _ in 0..12 {
        tokio::time::sleep(Duration::from_millis(100)).await;
        let data_value = client.read_value(&pressure).await?;
        assert!(
            is_good(&data_value),
            "采样周期接近阈值时不应误判陈旧: status={:?}",
            data_value.status()
        );
        if double_of(&data_value).is_some_and(|value| (value - 1.2).abs() > f64::EPSILON) {
            observed_change = true;
        }
    }
    assert!(observed_change, "模拟源应在观察窗口内产生更新");

    let _ = server.kill();
    let _ = server.wait();
    Ok(())
}

#[tokio::test]
async fn dtsp_source_clock_skew_rollback_bad_and_cached_sample_boundaries() -> Result<()> {
    let server = FakeDtspServer::start(&dtsp_time_boundary_points(500), false)?;
    let client = wait_connectable(&server.endpoint).await?;
    server
        .wait_stats("时间边界测试点位映射生效", |stats| {
            stats.generation == 0 && stats.mapped == 1
        })
        .await?;

    let ns = resolve_namespace(&client, NAMESPACE_URI).await?;
    let temperature = browse_objects(&client, ns)
        .await?
        .remove("Process.Temperature")
        .context("未发现 Process.Temperature")?;
    let now_ms = u64::try_from(SystemTime::now().duration_since(UNIX_EPOCH)?.as_millis())?;

    // 1. 设备时间落后本机 1h：立即 Good，源时间原样透传。
    let behind_ms = now_ms.saturating_sub(3_600_000);
    server.send_command(&format!("update|line1.temperature|41.0|{behind_ms}"))?;
    let behind = wait_read_data_value(
        &client,
        &temperature,
        "设备时间落后样本",
        |data_value| is_good(data_value) && double_of(data_value) == Some(41.0),
    )
    .await?;
    assert_eq!(source_nanos(&behind), Some(ms_nanos(behind_ms)));

    // 2. 设备时间超前本机 1h：仍按本地接收计时；到期变 Uncertain，源时间不变。
    let ahead_ms = now_ms + 3_600_000;
    server.send_command(&format!("update|line1.temperature|42.0|{ahead_ms}"))?;
    let ahead = wait_read_data_value(
        &client,
        &temperature,
        "设备时间超前样本",
        |data_value| is_good(data_value) && double_of(data_value) == Some(42.0),
    )
    .await?;
    assert_eq!(source_nanos(&ahead), Some(ms_nanos(ahead_ms)));
    let ahead_stale = wait_read_data_value(
        &client,
        &temperature,
        "超前源时间到期陈旧",
        |data_value| is_uncertain(data_value) && double_of(data_value) == Some(42.0),
    )
    .await?;
    assert_eq!(
        source_nanos(&ahead_stale),
        Some(ms_nanos(ahead_ms)),
        "陈旧降级不应改写未来设备源时间"
    );

    // 3. 时钟回拨：新样本源时间早于上一样本，仍作为新到达样本接受并按本地接收重新计时。
    let rollback_ms = now_ms.saturating_sub(7_200_000);
    server.send_command(&format!("update|line1.temperature|43.0|{rollback_ms}"))?;
    let rolled = wait_read_data_value(&client, &temperature, "回拨时间样本", |data_value| {
        is_good(data_value) && double_of(data_value) == Some(43.0)
    })
    .await?;
    assert_eq!(source_nanos(&rolled), Some(ms_nanos(rollback_ms)));
    let rolled_stale = wait_read_data_value(
        &client,
        &temperature,
        "回拨时间样本到期陈旧",
        |data_value| is_uncertain(data_value) && double_of(data_value) == Some(43.0),
    )
    .await?;
    assert_eq!(source_nanos(&rolled_stale), Some(ms_nanos(rollback_ms)));

    // 4. 断线置 Bad；超过陈旧阈值后仍是 Bad，不能被陈旧规则改成 Uncertain。
    server.send_command("disconnect|line1.temperature")?;
    let bad = wait_read_data_value(&client, &temperature, "断线 Bad", |data_value| {
        is_bad(data_value) && double_of(data_value) == Some(43.0)
    })
    .await?;
    assert_eq!(source_nanos(&bad), Some(ms_nanos(rollback_ms)));
    tokio::time::sleep(Duration::from_millis(650)).await;
    let still_bad = client.read_value(&temperature).await?;
    assert!(
        is_bad(&still_bad),
        "Bad 经过陈旧时长后仍必须保持 Bad: status={:?}",
        still_bad.status()
    );
    assert_eq!(source_nanos(&still_bad), Some(ms_nanos(rollback_ms)));

    // 5. 断线后旧缓存样本到达：按本地到达恢复 Good 并重新计时，源时间保留旧采样时刻。
    let cached_ms = behind_ms;
    server.send_command(&format!("update|line1.temperature|44.0|{cached_ms}"))?;
    let cached = wait_read_data_value(
        &client,
        &temperature,
        "断线后旧缓存样本",
        |data_value| is_good(data_value) && double_of(data_value) == Some(44.0),
    )
    .await?;
    assert_eq!(
        source_nanos(&cached),
        Some(ms_nanos(cached_ms)),
        "旧缓存样本应保留旧 SourceTimestamp，不因陈旧被改写"
    );
    let cached_stale = wait_read_data_value(
        &client,
        &temperature,
        "旧缓存样本到期陈旧",
        |data_value| is_uncertain(data_value) && double_of(data_value) == Some(44.0),
    )
    .await?;
    assert_eq!(source_nanos(&cached_stale), Some(ms_nanos(cached_ms)));

    // 6. Bad / 陈旧后只有新的 Good 样本能恢复 Good + Fresh。
    let recovered_ms = now_ms + 1_000;
    server.send_command(&format!("update|line1.temperature|45.0|{recovered_ms}"))?;
    let recovered = wait_read_data_value(
        &client,
        &temperature,
        "新 Good 样本恢复",
        |data_value| is_good(data_value) && double_of(data_value) == Some(45.0),
    )
    .await?;
    assert_eq!(source_nanos(&recovered), Some(ms_nanos(recovered_ms)));

    disconnect(client).await;
    Ok(())
}

#[tokio::test]
async fn dtsp_subscription_publish_interval_larger_than_sampling_keeps_good_then_reports_stale()
-> Result<()> {
    let server = FakeDtspServer::start(&dtsp_time_boundary_points(800), false)?;
    let client = wait_connectable(&server.endpoint).await?;
    server
        .wait_stats("订阅时间边界测试映射生效", |stats| {
            stats.generation == 0 && stats.mapped == 1
        })
        .await?;

    let ns = resolve_namespace(&client, NAMESPACE_URI).await?;
    let temperature = browse_objects(&client, ns)
        .await?
        .remove("Process.Temperature")
        .context("未发现 Process.Temperature")?;
    let base_ms = u64::try_from(SystemTime::now().duration_since(UNIX_EPOCH)?.as_millis())?;

    let local = LocalSet::new();
    local
        .run_until(async {
            let (tx, mut rx) = mpsc::unbounded_channel();
            // 发布间隔 600ms 大于采样间隔 50ms，小于点位陈旧阈值 800ms。
            let options = SubscriptionOptions {
                publishing_interval: Duration::from_millis(600),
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

            // 每 450ms 发布一次（小于 800ms 陈旧阈值），覆盖“发布间隔大于采样周期”的订阅路径。
            let first_ts = base_ms + 1_000;
            server.send_command(&format!("update|line1.temperature|21.0|{first_ts}"))?;
            let mut last_ts = first_ts;
            for (value, offset_ms) in [(22.0, 2_000u64), (23.0, 3_000), (24.0, 4_000)] {
                tokio::time::sleep(Duration::from_millis(450)).await;
                last_ts = base_ms + offset_ms;
                server.send_command(&format!("update|line1.temperature|{value:.1}|{last_ts}"))?;
            }

            let last_update = timeout(Duration::from_secs(10), async {
                loop {
                    let update = rx.recv().await.context("订阅通道已关闭")?;
                    // 服务端启动时注册的初始值可能在订阅建立时已自然陈旧，忽略该初始通知。
                    if update.value.as_deref() == Some("20.000") {
                        continue;
                    }
                    assert_eq!(
                        update.quality,
                        PointQuality::Good,
                        "周期样本间隔小于陈旧阈值时订阅不应误报陈旧: {update:?}"
                    );
                    if update.value.as_deref() == Some("24.000") {
                        break Ok::<_, anyhow::Error>(update);
                    }
                }
            })
            .await
            .context("等待最后一个周期样本订阅通知超时")??;
            assert_eq!(
                last_update.source_time,
                Some(UNIX_EPOCH + Duration::from_millis(last_ts))
            );

            // 停止更新后，服务端在陈旧阈值之后通过同一订阅发送 Uncertain，并保留最后源时间。
            let stale = wait_subscription_update(
                &mut rx,
                "停止更新后的陈旧订阅通知",
                |update| {
                    update.value.as_deref() == Some("24.000")
                        && update.quality == PointQuality::Uncertain
                },
            )
            .await?;
            assert_eq!(
                stale.source_time,
                Some(UNIX_EPOCH + Duration::from_millis(last_ts)),
                "陈旧通知应保留最后有效样本的 SourceTimestamp"
            );

            drop(subscription);
            Ok::<_, anyhow::Error>(())
        })
        .await?;

    disconnect(client).await;
    Ok(())
}
