//! 压力/故障/互操作测试共用的临时配置与服务端启停工具。
//!
//! 每个测试二进制会各自编译一份，实际只用到其中一部分，因此允许未使用项。

#![allow(dead_code)]

use anyhow::{Context, Result};
use comm_opcua::{client_api::connect_checked, security::SecuritySettings};
use open62541::AsyncClient;
use std::{
    net::TcpListener,
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    time::{Duration, Instant},
};

pub const PROBE_TIMEOUT: Duration = Duration::from_secs(2);
pub const WAIT_TIMEOUT: Duration = Duration::from_secs(30);

pub fn free_port() -> Result<u16> {
    let listener = TcpListener::bind("127.0.0.1:0").context("分配临时端口失败")?;
    let port = listener.local_addr()?.port();
    drop(listener);
    Ok(port)
}

fn temp_dir(port: u16) -> PathBuf {
    std::env::temp_dir().join(format!("opcua-lab-test-{}-{port}", std::process::id()))
}

/// 临时配置目录，drop 时清理。
pub struct TempConfig(PathBuf);

impl TempConfig {
    pub fn write(port: u16, server_toml: &str, points_toml: &str) -> Result<Self> {
        let dir = temp_dir(port);
        let config_dir = dir.join("config");
        std::fs::create_dir_all(&config_dir).context("创建临时配置目录失败")?;
        std::fs::write(config_dir.join("server.toml"), server_toml)?;
        std::fs::write(config_dir.join("points.toml"), points_toml)?;
        Ok(Self(dir))
    }

    pub fn dir(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempConfig {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// 无加密、无登录的测试服务端配置。
pub fn server_toml(port: u16) -> String {
    format!(
        r#"[application]
name = "OPC UA test server"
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

pub fn spawn_server(cwd: &Path) -> Result<Child> {
    Command::new(env!("CARGO_BIN_EXE_opcua-server"))
        .current_dir(cwd)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .context("启动 opcua-server 失败")
}

pub async fn wait_connectable(endpoint: &str) -> Result<AsyncClient> {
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
