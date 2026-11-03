//! 服务端生命周期集成测试：真实起停 opcua-server，验证断线重连与会话数诊断。
//!
//! 放在本包的 tests 下，才能通过 `CARGO_BIN_EXE_opcua-server` 拿到被测二进制。
//! 测试使用临时端口与临时配置目录，不占用默认的 8840，也不影响本地正在运行的 server。

use anyhow::{Context, Result, bail};
use comm_opcua::{
    client_api::{connect_checked, resolve_namespace},
    security::{SecurityMode, SecurityPolicy, SecuritySettings},
};
use open62541::{AsyncClient, ua};
use std::{
    net::TcpListener,
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    time::{Duration, Instant},
};
use tokio::time::timeout;

const PROBE_TIMEOUT: Duration = Duration::from_secs(2);
const WAIT_TIMEOUT: Duration = Duration::from_secs(15);
const NAMESPACE_ARRAY_NODE: u32 = 2255;

fn workspace_root() -> Result<PathBuf> {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .canonicalize()
        .context("解析仓库根目录失败")
}

fn free_port() -> Result<u16> {
    let listener = TcpListener::bind("127.0.0.1:0").context("分配临时端口失败")?;
    let port = listener.local_addr()?.port();
    drop(listener);
    Ok(port)
}

/// 临时目录，drop 时清理。
struct TempConfig(PathBuf);

fn temp_dir(port: u16) -> PathBuf {
    // 端口唯一 → 目录唯一，避免并行测试写同一份临时配置。
    std::env::temp_dir().join(format!(
        "opcua-lab-server-test-{}-{port}",
        std::process::id()
    ))
}

fn make_certificate(dir: &Path, name: &str, application_uri: &str) -> Result<(PathBuf, PathBuf)> {
    let subject = ua::Array::from_slice(&[
        ua::String::new("C=CN")?,
        ua::String::new("O=DTSP")?,
        ua::String::new(&format!("CN={name}"))?,
    ]);
    let subject_alt_name = ua::Array::from_slice(&[
        ua::String::new("DNS:localhost")?,
        ua::String::new("IP:127.0.0.1")?,
        ua::String::new(&format!("URI:{application_uri}"))?,
    ]);

    let (certificate, private_key) = open62541::create_certificate(
        &subject,
        &subject_alt_name,
        &ua::CertificateFormat::DER,
        None,
    )?;

    let certificate_path = dir.join(format!("{name}.der"));
    let private_key_path = dir.join(format!("{name}.key"));
    std::fs::write(&certificate_path, certificate.as_bytes())?;
    std::fs::write(&private_key_path, private_key.as_bytes())?;
    Ok((certificate_path, private_key_path))
}

/// 测试专用 server.toml。不要读取仓库里的 config/server.toml：
/// 该文件可能被本地实验改成安全配置，测试不应因此失败。
fn server_config(port: u16, policy: &str, mode: &str, security: &str) -> String {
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
security_policy = "{policy}"
security_mode = "{mode}"
{security}"#
    )
}

impl TempConfig {
    fn write(root: &Path, port: u16, server_toml: &str) -> Result<Self> {
        let dir = temp_dir(port);
        let config_dir = dir.join("config");
        std::fs::create_dir_all(&config_dir).context("创建临时配置目录失败")?;
        std::fs::write(config_dir.join("server.toml"), server_toml)?;
        std::fs::copy(
            root.join("config/points.toml"),
            config_dir.join("points.toml"),
        )?;

        Ok(Self(dir))
    }

    fn prepare(root: &Path, port: u16) -> Result<Self> {
        Self::write(root, port, &server_config(port, "None", "None", ""))
    }
}

/// 安全配置的服务端：自签名服务端证书、Basic256Sha256 + 用户名密码。
/// 返回服务端配置目录与可直接连接的服务端客户端设置。
fn prepare_secure_config(
    root: &Path,
    port: u16,
    username: &str,
    password: &str,
) -> Result<(TempConfig, SecuritySettings)> {
    let dir = temp_dir(port);
    let pki = dir.join("pki");
    let trust = dir.join("trust");
    std::fs::create_dir_all(&pki)?;
    std::fs::create_dir_all(&trust)?;

    let (server_certificate, server_key) =
        make_certificate(&pki, "server", "urn:open62541.unconfigured.application")?;
    let (client_certificate, client_key) =
        make_certificate(&pki, "client", "urn:dtsp:opcua:client")?;

    // 信任目录只放服务端证书（DER 精确匹配）。
    std::fs::copy(&server_certificate, trust.join("server.der"))?;

    let security_section = format!(
        "\n[connections.opcua.security]\ncertificate = \"{}\"\nprivate_key = \"{}\"\naccept_all = true\nusername = \"{username}\"\npassword = \"{password}\"\n",
        server_certificate.display(),
        server_key.display()
    );
    let server_toml = server_config(port, "Basic256Sha256", "SignAndEncrypt", &security_section);

    let settings = SecuritySettings {
        policy: SecurityPolicy::Basic256Sha256,
        mode: SecurityMode::SignAndEncrypt,
        application_uri: "urn:dtsp:opcua:client".into(),
        certificate: Some(client_certificate),
        private_key: Some(client_key),
        trust_list: Some(trust),
        accept_all: false,
        username: Some(username.into()),
        password: Some(password.into()),
    };

    Ok((TempConfig::write(root, port, &server_toml)?, settings))
}

impl Drop for TempConfig {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn spawn_server(cwd: &Path) -> Result<Child> {
    Command::new(env!("CARGO_BIN_EXE_opcua-server"))
        .current_dir(cwd)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .context("启动 opcua-server 失败")
}

async fn wait_connectable(endpoint: &str, security: &SecuritySettings) -> Result<AsyncClient> {
    let deadline = Instant::now() + WAIT_TIMEOUT;
    loop {
        match connect_checked(endpoint, PROBE_TIMEOUT, security).await {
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

/// 读取标准 NamespaceArray 节点：连接存活时成功，服务端消失后在超时内失败。
async fn probe_read(client: &AsyncClient) -> bool {
    let node = ua::NodeId::numeric(0, NAMESPACE_ARRAY_NODE);
    timeout(PROBE_TIMEOUT, client.read_value(&node))
        .await
        .is_ok_and(|result| result.is_ok())
}

/// 读取服务端每秒刷新的会话数节点。
async fn session_count(client: &AsyncClient, node: &ua::NodeId) -> Option<usize> {
    let value = timeout(PROBE_TIMEOUT, client.read_value(node))
        .await
        .ok()?
        .ok()?;
    value
        .value()?
        .to_scalar::<ua::UInt32>()
        .map(|count| count.value() as usize)
}

async fn wait_for_sessions(client: &AsyncClient, node: &ua::NodeId, expected: usize) -> Result<()> {
    let deadline = Instant::now() + WAIT_TIMEOUT;
    loop {
        if session_count(client, node)
            .await
            .is_some_and(|count| count >= expected)
        {
            return Ok(());
        }
        if Instant::now() >= deadline {
            bail!("会话数在 {}s 内未达到 {expected}", WAIT_TIMEOUT.as_secs());
        }
        tokio::time::sleep(Duration::from_millis(300)).await;
    }
}

async fn disconnect(client: AsyncClient) {
    // 断线后的会话可能无法正常关闭，超时保护避免测试挂起。
    let _ = timeout(Duration::from_secs(5), client.disconnect()).await;
}

#[tokio::test]
async fn server_restart_reconnects() -> Result<()> {
    let root = workspace_root()?;
    let port = free_port()?;
    let endpoint = format!("opc.tcp://127.0.0.1:{port}");
    let config = TempConfig::prepare(&root, port)?;

    // 1. 首次连接可用
    let mut first_server = spawn_server(&config.0)?;
    let client = wait_connectable(&endpoint, &SecuritySettings::default()).await?;
    assert!(probe_read(&client).await, "首次连接后应能读取");

    // 2. 服务端消失：读操作必须在超时内失败（这是心跳判定断线的依据）
    first_server.kill().context("停止 opcua-server 失败")?;
    first_server.wait().context("等待 opcua-server 退出失败")?;
    assert!(
        !probe_read(&client).await,
        "服务端停止后读操作应在 {}s 超时内失败",
        PROBE_TIMEOUT.as_secs()
    );
    disconnect(client).await;

    // 3. 服务端恢复：应能重新连接并读取
    let mut second_server = spawn_server(&config.0)?;
    let client = wait_connectable(&endpoint, &SecuritySettings::default()).await?;
    assert!(probe_read(&client).await, "服务端恢复后应能重新连接并读取");

    disconnect(client).await;
    let _ = second_server.kill();
    let _ = second_server.wait();
    Ok(())
}

#[tokio::test]
async fn session_count_tracks_connected_clients() -> Result<()> {
    let root = workspace_root()?;
    let port = free_port()?;
    let endpoint = format!("opc.tcp://127.0.0.1:{port}");
    let config = TempConfig::prepare(&root, port)?;

    let mut server = spawn_server(&config.0)?;
    let first = wait_connectable(&endpoint, &SecuritySettings::default()).await?;
    let ns = resolve_namespace(&first, "urn:dtsp:opcua:lab").await?;
    let node = ua::NodeId::string(ns, comm_opcua::SESSION_COUNT_NODE_ID);

    // 服务端后台线程每秒刷新一次，等待首个会话被计入。
    wait_for_sessions(&first, &node, 1).await?;

    let second = wait_connectable(&endpoint, &SecuritySettings::default()).await?;
    wait_for_sessions(&first, &node, 2).await?;

    disconnect(second).await;
    disconnect(first).await;
    let _ = server.kill();
    let _ = server.wait();
    Ok(())
}

#[tokio::test]
async fn secure_login_accepts_valid_credentials_and_rejects_wrong_password() -> Result<()> {
    let root = workspace_root()?;
    let port = free_port()?;
    let endpoint = format!("opc.tcp://127.0.0.1:{port}");
    let (config, security) = prepare_secure_config(&root, port, "operator", "secret")?;

    let mut server = spawn_server(&config.0)?;
    let client = wait_connectable(&endpoint, &security).await?;
    assert!(probe_read(&client).await, "正确凭据应能加密连接并读取");
    disconnect(client).await;

    let mut wrong_password = security;
    wrong_password.password = Some("wrong".into());
    let result = timeout(
        Duration::from_secs(10),
        connect_checked(&endpoint, PROBE_TIMEOUT, &wrong_password),
    )
    .await;
    assert!(
        matches!(result, Ok(Err(_))),
        "错误密码应被拒绝，实际: {result:?}"
    );

    let _ = server.kill();
    let _ = server.wait();
    Ok(())
}
