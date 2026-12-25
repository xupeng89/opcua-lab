//! 进程级陈旧阈值热更新验收：真实 `opcua-server` 二进制轮询 `points.toml`，
//! 仅修改 `stale_after_ms` 时无需重启即可收紧/放宽 Read 结果；非法阈值 0 被校验拒绝
//! 并保留已应用阈值；全程客户端会话指纹保持不变。

use std::{
    fs::{self, OpenOptions},
    net::TcpListener,
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    time::{Duration, Instant},
};

use comm_core::PointQuality;
use comm_opcua::{
    client::{ClientHandle, NodeRef, connect_checked, resolve_namespace},
    mapping::status_to_quality,
    security::SecuritySettings,
};

const NAMESPACE_URI: &str = "urn:opcua-lab:stale-process";

fn free_port() -> u16 {
    TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

fn temp_dir() -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "opcua-lab-stale-process-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn write_points(path: &Path, stale_after_ms: u64) {
    let text = format!(
        r#"[[objects]]
id = "Plant"
browse_name = "Plant"
display_name = "Plant"

[[points]]
id = "temp"
parent = "Plant"
browse_name = "Temp"
display_name = "Temp"
data_type = "double"
initial_value = 20.5
access = "read_write"
stale_after_ms = {stale_after_ms}
"#
    );
    let staging = path.with_extension("toml.tmp");
    fs::write(&staging, text).unwrap();
    fs::rename(&staging, path).unwrap();
}

fn log_text(path: &Path) -> String {
    fs::read_to_string(path).unwrap_or_default()
}

async fn wait_log_contains(path: &Path, needle: &str, label: &str) {
    let deadline = Instant::now() + Duration::from_secs(8);
    loop {
        let text = log_text(path);
        if text.contains(needle) {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "等待日志 {label} 超时：缺少 {needle:?}\n{}",
            log_tail(&text)
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

fn log_tail(text: &str) -> String {
    let lines: Vec<&str> = text.lines().collect();
    let start = lines.len().saturating_sub(30);
    lines[start..].join("\n")
}

async fn wait_quality(client: &ClientHandle, node: &NodeRef, label: &str, expected: PointQuality) {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let value = client
            .read_value(node.as_ua_node_id())
            .await
            .unwrap_or_else(|error| panic!("读取 {label} 失败: {error}"));
        let quality = status_to_quality(value.status);
        if quality == expected {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "等待 {label} 质量 {expected:?} 超时；当前={quality:?} 值={:?}",
            value.value
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

struct ChildGuard(Child);

impl Drop for ChildGuard {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

async fn connect_when_ready(child: &mut Child, endpoint: &str, log_path: &Path) -> ClientHandle {
    let deadline = Instant::now() + Duration::from_secs(30);
    let security = SecuritySettings::default();
    loop {
        if let Some(status) = child.try_wait().unwrap() {
            panic!(
                "Server 进程提前退出（{status}）\n{}",
                log_tail(&log_text(log_path))
            );
        }
        match connect_checked(endpoint, Duration::from_secs(2), &security).await {
            Ok(client) => return client,
            Err(_) if Instant::now() < deadline => {
                tokio::time::sleep(Duration::from_millis(200)).await;
            }
            Err(error) => panic!(
                "Server 在 30s 内未变为可连接: {error}\n{}",
                log_tail(&log_text(log_path))
            ),
        }
    }
}

#[tokio::test]
async fn points_watcher_hot_reloads_stale_threshold_without_restart_and_rejects_invalid() {
    let dir = temp_dir();
    let port = free_port();
    let endpoint = format!("opc.tcp://127.0.0.1:{port}");
    let server_toml = dir.join("server.toml");
    let points_toml = dir.join("points.toml");
    let log_path = dir.join("server.log");
    fs::write(
        &server_toml,
        format!(
            r#"[application]
name = "Stale Threshold Process Test"
config_version = 1

[[connections]]
id = "opcua-main"
protocol = "opcua"
role = "server"
enabled = true

[connections.opcua]
endpoint = "{endpoint}"
application_uri = "urn:opcua-lab:stale-process-server"
namespace_uri = "{NAMESPACE_URI}"
security_policy = "None"
security_mode = "None"

[connections.opcua.reliability]
stale_after_ms = 10000
"#
        ),
    )
    .unwrap();
    // 初始阈值 60s，确保服务启动与首次读取阶段不会陈旧。
    write_points(&points_toml, 60_000);

    let log = OpenOptions::new()
        .create(true)
        .append(true)
        .open(&log_path)
        .unwrap();
    let log_err = log.try_clone().unwrap();
    let child = Command::new(env!("CARGO_BIN_EXE_opcua-server"))
        .current_dir(&dir)
        .args([
            "--source",
            "static",
            "--config",
            server_toml.to_str().unwrap(),
            "--points",
            points_toml.to_str().unwrap(),
        ])
        .stdout(Stdio::from(log))
        .stderr(Stdio::from(log_err))
        .spawn()
        .expect("启动 opcua-server 失败");
    let mut guard = ChildGuard(child);

    let client = connect_when_ready(&mut guard.0, &endpoint, &log_path).await;
    let ns = resolve_namespace(&client, NAMESPACE_URI).await.unwrap();
    let temp = NodeRef::string(ns, "temp");
    let session_before = client.session_token_fingerprint();
    wait_quality(&client, &temp, "初始阈值 60s", PointQuality::Good).await;
    let initial_value = client.read_value(temp.as_ua_node_id()).await.unwrap();
    let initial_time = initial_value.source_timestamp;

    // 收紧阈值到 150ms：真实文件轮询触发 [Freshness] 热更新，无需重启/重连。
    write_points(&points_toml, 150);
    wait_log_contains(&log_path, "[Freshness] 已从", "阈值热更新").await;
    wait_quality(
        &client,
        &temp,
        "收紧阈值后 Uncertain",
        PointQuality::Uncertain,
    )
    .await;
    let stale = client.read_value(temp.as_ua_node_id()).await.unwrap();
    assert_eq!(
        stale.source_timestamp, initial_time,
        "陈旧降级必须保留 SourceTimestamp"
    );
    assert_eq!(
        client.session_token_fingerprint(),
        session_before,
        "热更新不得重建会话"
    );

    // 非法阈值 0：轮询校验拒绝并保留当前生效的 150ms（点位仍为 Uncertain）。
    write_points(&points_toml, 0);
    wait_log_contains(&log_path, "stale_after_ms 必须大于 0", "非法阈值校验日志").await;
    wait_log_contains(
        &log_path,
        "解析/校验失败（保留当前配置）",
        "非法阈值保留旧配置",
    )
    .await;
    wait_quality(
        &client,
        &temp,
        "非法阈值后仍沿用旧策略",
        PointQuality::Uncertain,
    )
    .await;

    // 放宽到 60s：无需新样本即恢复 Good，仍保持同一会话。
    write_points(&points_toml, 60_000);
    let deadline = Instant::now() + Duration::from_secs(8);
    loop {
        let text = log_text(&log_path);
        if text.matches("[Freshness] 已从").count() >= 2 {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "等待第二次阈值热更新日志超时\n{}",
            log_tail(&text)
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    wait_quality(&client, &temp, "放宽阈值后 Good", PointQuality::Good).await;
    let relaxed = client.read_value(temp.as_ua_node_id()).await.unwrap();
    assert_eq!(
        relaxed.source_timestamp, initial_time,
        "阈值放宽不得改写源时间戳"
    );
    assert_eq!(client.session_token_fingerprint(), session_before);

    client.disconnect().await.unwrap();
    let _ = dir;
}
