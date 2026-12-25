//! `opcua-server` 进程级测试公共夹具：临时配置、临时端口、真实 server 子进程与连接等待。
#![allow(dead_code)]

use anyhow::{Context, Result};
use comm_opcua::client::{ClientHandle, connect_checked};
use comm_opcua::security::SecuritySettings;
use std::{
    fs,
    net::TcpListener,
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::atomic::{AtomicU64, Ordering},
    time::{Duration, Instant},
};
use tokio::time::sleep;

pub const NAMESPACE_URI: &str = "urn:dtsp:opcua:lab";

/// Soak/压力测试聚焦长时稳定性而非陈旧判定，静态点位默认 10s 后会按设计变为 Uncertain；
/// 显式放宽到配置上限 7 天，避免把正常陈旧语义当成读失败。
pub const SOAK_STALE_AFTER_MS: u64 = 7 * 24 * 60 * 60 * 1000;

/// 生成 `count` 个扁平点位，挂在同一个 Process 对象下；`p0_stale_after_ms` 用于给 P0
/// 单独设置陈旧阈值，供长时间运行中的配置热更新场景使用。
pub fn points_toml(count: usize, p0_stale_after_ms: Option<u64>) -> String {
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
        if index == 0
            && let Some(stale_after_ms) = p0_stale_after_ms
        {
            toml.push_str(&format!("stale_after_ms = {stale_after_ms}\n"));
        }
        toml.push('\n');
    }
    toml
}

pub fn server_toml(port: u16) -> String {
    format!(
        r#"[application]
name = "OPC UA process test server"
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
security_policy = "None"
security_mode = "None"

[connections.opcua.reliability]
stale_after_ms = {SOAK_STALE_AFTER_MS}
"#
    )
}

pub fn free_port() -> Result<u16> {
    let listener = TcpListener::bind("127.0.0.1:0").context("绑定临时端口失败")?;
    let port = listener.local_addr()?.port();
    drop(listener);
    Ok(port)
}

/// 选取两个十进制位数相同的空闲端口，供做等长端口字节改写的 TCP 代理使用。
pub fn free_rewritable_ports() -> Result<(u16, u16)> {
    for _ in 0..64 {
        let first = TcpListener::bind("127.0.0.1:0").context("绑定临时端口失败")?;
        let second = TcpListener::bind("127.0.0.1:0").context("绑定临时端口失败")?;
        let a = first.local_addr()?.port();
        let b = second.local_addr()?.port();
        if a != b && a.to_string().len() == b.to_string().len() {
            drop(first);
            drop(second);
            return Ok((a, b));
        }
    }
    anyhow::bail!("找不到位数相同的两个空闲端口");
}

fn temp_dir(label: &str) -> PathBuf {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let unique = NEXT.fetch_add(1, Ordering::Relaxed);
    std::env::temp_dir().join(format!("opcua-lab-{label}-{}-{unique}", std::process::id()))
}

pub struct TempConfig(PathBuf);

impl TempConfig {
    pub fn write(server_toml: &str, points_toml: &str) -> Result<Self> {
        let dir = temp_dir("server");
        let config_dir = dir.join("config");
        fs::create_dir_all(&config_dir).context("创建临时配置目录失败")?;
        fs::write(config_dir.join("server.toml"), server_toml)?;
        fs::write(config_dir.join("points.toml"), points_toml)?;
        Ok(Self(dir))
    }

    pub fn dir(&self) -> &Path {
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

pub fn spawn_server(cwd: &Path) -> Result<Child> {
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

pub async fn wait_connectable(endpoint: &str) -> Result<ClientHandle> {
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
