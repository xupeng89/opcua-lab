//! 服务端生命周期集成测试：真实起停 opcua-server，验证断线重连与会话数诊断。
//!
//! 放在本包的 tests 下，才能通过 `CARGO_BIN_EXE_opcua-server` 拿到被测二进制。
//! 测试使用临时端口与临时配置目录，不占用默认的 8840，也不影响本地正在运行的 server。

use anyhow::{Context, Result, bail};
use comm_opcua::{
    client::{
        SubscriptionOptions, browse_objects, connect_checked, connect_sync, discover_endpoints,
        read_raw_history, read_typed_value, read_values, resolve_namespace, write_typed_value,
        write_values,
    },
    managed::{ConnectionEvent, ManagedConnection, run_managed_connection},
    reliability::ReliabilitySettings,
    security::{
        CertificateSpec, SecurityMode, SecurityPolicy, SecuritySettings, create_local_ca,
        inspect_file, issue_leaf, plan_server_rotation, rotate_server_leaf, write_generated,
    },
};
use open62541::{AsyncClient, ua};
use std::{
    collections::HashSet,
    io::{BufRead, BufReader},
    net::TcpListener,
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::{
        Mutex, OnceLock,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
use tokio::{sync::mpsc, task::LocalSet, time::timeout};

const PROBE_TIMEOUT: Duration = Duration::from_secs(2);
const WAIT_TIMEOUT: Duration = Duration::from_secs(15);
const NAMESPACE_ARRAY_NODE: u32 = 2255;

/// 测试专用点位：不依赖仓库里可能被本地改造的 config/points.toml。
const DEFAULT_POINTS: &str = r#"[[objects]]
id = "Process"
browse_name = "Process"
display_name = "DTSP Process"

[[points]]
id = "Temperature"
parent = "Process"
browse_name = "Temperature"
display_name = "Temperature"
data_type = "double"
initial_value = 25.0
access = "read_write"
"#;

/// 点位热重载测试：初始配置两个无模拟点位。
const HOT_POINTS_INITIAL: &str = r#"[[objects]]
id = "Process"
browse_name = "Process"
display_name = "DTSP Process"

[[points]]
id = "Temperature"
parent = "Process"
browse_name = "Temperature"
display_name = "Temperature"
data_type = "double"
initial_value = 25.0
access = "read_write"

[[points]]
id = "Valve"
parent = "Process"
browse_name = "Valve"
display_name = "Valve"
data_type = "double"
initial_value = 50.0
access = "read_write"
"#;

/// 热重载后：新增 Pressure，并给 Temperature 开启模拟。
const HOT_POINTS_UPDATED: &str = r#"[[objects]]
id = "Process"
browse_name = "Process"
display_name = "DTSP Process"

[[points]]
id = "Temperature"
parent = "Process"
browse_name = "Temperature"
display_name = "Temperature"
data_type = "double"
initial_value = 25.0
access = "read_write"

[points.simulation]
enabled = true
interval_ms = 100
mode = "increment"
step = 1.0
min = 0.0
max = 100.0

[[points]]
id = "Valve"
parent = "Process"
browse_name = "Valve"
display_name = "Valve"
data_type = "double"
initial_value = 50.0
access = "read_write"

[[points]]
id = "Pressure"
parent = "Process"
browse_name = "Pressure"
display_name = "Pressure"
data_type = "double"
initial_value = 10.5
access = "read_only"
"#;

/// 历史热重载：初始只启用 Temperature 历史，无 SQLite。
const HISTORY_HOT_POINTS_INITIAL: &str = r#"[[objects]]
id = "Process"
browse_name = "Process"
display_name = "DTSP Process"

[[points]]
id = "Temperature"
parent = "Process"
browse_name = "Temperature"
display_name = "Temperature"
data_type = "double"
initial_value = 25.0
access = "read_write"
history = true

[history]
enabled = true
capacity = 16
"#;

/// 历史热重载后：新增 Pressure 点位，触发 Server 与 HistoryStore 重建。
const HISTORY_HOT_POINTS_UPDATED: &str = r#"[[objects]]
id = "Process"
browse_name = "Process"
display_name = "DTSP Process"

[[points]]
id = "Temperature"
parent = "Process"
browse_name = "Temperature"
display_name = "Temperature"
data_type = "double"
initial_value = 25.0
access = "read_write"
history = true

[[points]]
id = "Pressure"
parent = "Process"
browse_name = "Pressure"
display_name = "Pressure"
data_type = "double"
initial_value = 10.5
access = "read_only"
history = true

[history]
enabled = true
capacity = 16
"#;

/// 批量读写测试点位：Temperature 可写，Pressure 只读。
const BATCH_POINTS: &str = r#"[[objects]]
id = "Process"
browse_name = "Process"
display_name = "DTSP Process"

[[points]]
id = "Temperature"
parent = "Process"
browse_name = "Temperature"
display_name = "Temperature"
data_type = "double"
initial_value = 25.0
access = "read_write"

[[points]]
id = "Pressure"
parent = "Process"
browse_name = "Pressure"
display_name = "Pressure"
data_type = "double"
initial_value = 1.2
access = "read_only"
"#;

/// 多连接测试点位：持续模拟更新，便于观察订阅是否仍在推送。
const MANAGED_POINTS: &str = r#"[[objects]]
id = "Process"
browse_name = "Process"
display_name = "DTSP Process"

[[points]]
id = "Temperature"
parent = "Process"
browse_name = "Temperature"
display_name = "Temperature"
data_type = "double"
initial_value = 25.0
access = "read_write"

[points.simulation]
enabled = true
interval_ms = 300
mode = "increment"
step = 0.5
min = 25.0
max = 40.0
"#;

/// 分层对象测试点位：Plant 下挂 Line1，点位分布在两级。
const HIERARCHICAL_POINTS: &str = r#"[[objects]]
id = "Plant"
browse_name = "Plant"
display_name = "Plant"

[[objects]]
id = "Line1"
parent = "Plant"
browse_name = "Line1"
display_name = "Line 1"

[[points]]
id = "Line1_Temperature"
parent = "Line1"
browse_name = "Temperature"
display_name = "Temperature"
data_type = "double"
initial_value = 25.0
access = "read_write"

[[points]]
id = "Plant_Pressure"
parent = "Plant"
browse_name = "Pressure"
display_name = "Pressure"
data_type = "double"
initial_value = 1.2
access = "read_only"
"#;

/// 带写入范围的点位，用于验证接受/拒绝两类审计日志。
const AUDIT_POINTS: &str = r#"[[objects]]
id = "Process"
browse_name = "Process"
display_name = "Audit Process"

[[points]]
id = "Temperature"
parent = "Process"
browse_name = "Temperature"
display_name = "Temperature"
data_type = "double"
initial_value = 25.0
access = "read_write"

[points.limits]
min = 0.0
max = 100.0
"#;

/// 带角色规则的点位：Temperature 读写分离，Pressure 仅 operator 可读。
const ROLE_POINTS: &str = r#"[[objects]]
id = "Process"
browse_name = "Process"
display_name = "DTSP Process"

[[points]]
id = "Temperature"
parent = "Process"
browse_name = "Temperature"
display_name = "Temperature"
data_type = "double"
initial_value = 25.0
access = "read_write"
read_roles = ["operator", "viewer"]
write_roles = ["operator"]

[[points]]
id = "Pressure"
parent = "Process"
browse_name = "Pressure"
display_name = "Pressure"
data_type = "double"
initial_value = 1.2
access = "read_write"
read_roles = ["operator"]
"#;

fn free_port() -> Result<u16> {
    // 本进程内不复用端口：open62541 带 SO_REUSEPORT，同端口两个 Server 会同时
    // 监听并把客户端随机分流，造成并行测试的间歇性失败。
    static ALLOCATED: OnceLock<Mutex<HashSet<u16>>> = OnceLock::new();
    let mut allocated = ALLOCATED
        .get_or_init(|| Mutex::new(HashSet::new()))
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    for _ in 0..128 {
        let listener = TcpListener::bind("127.0.0.1:0").context("分配临时端口失败")?;
        let port = listener.local_addr()?.port();
        drop(listener);
        if allocated.insert(port) {
            return Ok(port);
        }
    }
    anyhow::bail!("无法分配进程内唯一的临时端口")
}

/// 临时目录，drop 时清理。
struct TempConfig(PathBuf);

/// 每次调用生成唯一目录，不拿端口当唯一标识，避免并行测试共写同一份配置/SQLite。
fn temp_dir(label: &str) -> PathBuf {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let unique = NEXT.fetch_add(1, Ordering::Relaxed);
    std::env::temp_dir().join(format!(
        "opcua-lab-server-test-{label}-{}-{unique}",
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

fn run(command: &mut Command) -> Result<()> {
    let output = command
        .output()
        .with_context(|| format!("执行 {:?} 失败", command.get_program()))?;
    if !output.status.success() {
        bail!(
            "{:?} 返回 {}：\n{}",
            command.get_program(),
            output.status,
            String::from_utf8_lossy(&output.stderr)
        );
    }
    Ok(())
}

/// 用 openssl 搭建最小 CA 数据库：签发客户端证书，并可按需吊销后重建 CRL。
struct CaPki {
    /// openssl.cnf 路径，后续吊销/重建 CRL 复用。
    config: PathBuf,
    client_pem: PathBuf,
    client_certificate: PathBuf,
    client_key: PathBuf,
    crl_dir: PathBuf,
}

impl CaPki {
    fn create(root: &Path, trust_dir: &Path, crl_dir: &Path) -> Result<Self> {
        let db = root.join("db");
        std::fs::create_dir_all(db.join("newcerts"))?;
        std::fs::create_dir_all(trust_dir)?;
        std::fs::create_dir_all(crl_dir)?;
        std::fs::write(db.join("index.txt"), "")?;
        std::fs::write(db.join("serial"), "1000\n")?;
        std::fs::write(db.join("crlnumber"), "1000\n")?;

        run(Command::new("openssl").args([
            "req",
            "-x509",
            "-newkey",
            "rsa:2048",
            "-nodes",
            "-keyout",
            &root.join("ca.key").to_string_lossy(),
            "-out",
            &root.join("ca.pem").to_string_lossy(),
            "-days",
            "365",
            "-subj",
            "/C=CN/O=DTSP/CN=Test CA",
            "-addext",
            "basicConstraints=critical,CA:TRUE",
            "-addext",
            "keyUsage=critical,keyCertSign,cRLSign",
        ]))?;
        run(Command::new("openssl").args([
            "x509",
            "-in",
            &root.join("ca.pem").to_string_lossy(),
            "-outform",
            "der",
            "-out",
            &trust_dir.join("ca.der").to_string_lossy(),
        ]))?;

        let config = root.join("openssl.cnf");
        std::fs::write(
            &config,
            format!(
                r#"[ca]
default_ca = CA_default
[CA_default]
dir = {db}
database = {db}/index.txt
new_certs_dir = {db}/newcerts
serial = {db}/serial
crlnumber = {db}/crlnumber
certificate = {root}/ca.pem
private_key = {root}/ca.key
default_md = sha256
default_days = 365
default_crl_days = 30
policy = policy_any
unique_subject = no
[policy_any]
commonName = supplied
[client_ext]
subjectAltName = DNS:localhost,IP:127.0.0.1,URI:urn:dtsp:opcua:client
basicConstraints = critical,CA:FALSE
keyUsage = critical,digitalSignature,nonRepudiation,keyEncipherment,dataEncipherment
extendedKeyUsage = serverAuth,clientAuth
"#,
                db = db.display(),
                root = root.display(),
            ),
        )?;

        let client_pem = root.join("client.pem");
        run(Command::new("openssl").args([
            "req",
            "-new",
            "-newkey",
            "rsa:2048",
            "-nodes",
            "-keyout",
            &root.join("client.key").to_string_lossy(),
            "-out",
            &root.join("client.csr").to_string_lossy(),
            "-subj",
            "/C=CN/O=DTSP/CN=client",
        ]))?;
        run(Command::new("openssl").args([
            "ca",
            "-batch",
            "-config",
            &config.to_string_lossy(),
            "-extensions",
            "client_ext",
            "-in",
            &root.join("client.csr").to_string_lossy(),
            "-out",
            &client_pem.to_string_lossy(),
        ]))?;

        let client_certificate = root.join("client.der");
        run(Command::new("openssl").args([
            "x509",
            "-in",
            &client_pem.to_string_lossy(),
            "-outform",
            "der",
            "-out",
            &client_certificate.to_string_lossy(),
        ]))?;

        let pki = Self {
            config,
            client_pem,
            client_certificate,
            client_key: root.join("client.key"),
            crl_dir: crl_dir.to_path_buf(),
        };
        pki.generate_crl()?;
        Ok(pki)
    }

    fn generate_crl(&self) -> Result<()> {
        // PEM 中间文件放在 CA 目录，CRL 目录只保留 DER，避免被当成信任列表文件加载。
        let crl_pem = self
            .config
            .parent()
            .context("CA 配置缺少父目录")?
            .join("crl.pem");
        run(Command::new("openssl").args([
            "ca",
            "-batch",
            "-config",
            &self.config.to_string_lossy(),
            "-gencrl",
            "-out",
            &crl_pem.to_string_lossy(),
        ]))?;
        run(Command::new("openssl").args([
            "crl",
            "-in",
            &crl_pem.to_string_lossy(),
            "-outform",
            "der",
            "-out",
            &self.crl_dir.join("crl.der").to_string_lossy(),
        ]))?;
        Ok(())
    }

    fn revoke_client(&self) -> Result<()> {
        run(Command::new("openssl").args([
            "ca",
            "-batch",
            "-config",
            &self.config.to_string_lossy(),
            "-revoke",
            &self.client_pem.to_string_lossy(),
        ]))?;
        self.generate_crl()
    }
}

/// 一个进程内运行多个 Server 的测试配置。
fn multi_server_config(ports: &[u16]) -> String {
    let mut config =
        String::from("[application]\nname = \"OPC UA multi server\"\nconfig_version = 1\n");

    for (index, port) in ports.iter().enumerate() {
        config.push_str(&format!(
            r#"
[[connections]]
id = "server-{index}"
protocol = "opcua"
role = "server"
enabled = true

[connections.opcua]
endpoint = "opc.tcp://127.0.0.1:{port}"
application_uri = "urn:dtsp:opcua:server-{index}"
namespace_uri = "urn:dtsp:opcua:lab"
security_policy = "None"
security_mode = "None"
"#
        ));
    }

    config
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
    fn write(_port: u16, server_toml: &str, points_toml: &str) -> Result<Self> {
        Self::write_in(temp_dir("server"), server_toml, points_toml)
    }

    fn write_in(dir: PathBuf, server_toml: &str, points_toml: &str) -> Result<Self> {
        let config_dir = dir.join("config");
        std::fs::create_dir_all(&config_dir).context("创建临时配置目录失败")?;
        std::fs::write(config_dir.join("server.toml"), server_toml)?;
        std::fs::write(config_dir.join("points.toml"), points_toml)?;
        std::fs::write(
            config_dir.join("active.toml"),
            r#"profile = "default"

[profiles.default]
server = "server.toml"
points = "points.toml"
"#,
        )?;

        Ok(Self(dir))
    }

    fn prepare(port: u16) -> Result<Self> {
        Self::write(
            port,
            &server_config(port, "None", "None", ""),
            DEFAULT_POINTS,
        )
    }
}

/// 安全配置的服务端：自签名证书、Basic256Sha256 + 多用户。
/// 返回服务端配置目录，以及按 users 顺序对应的客户端设置。
fn prepare_secure_config(
    port: u16,
    users: &[(&str, &str, &str)],
    points_toml: &str,
) -> Result<(TempConfig, Vec<SecuritySettings>)> {
    let dir = temp_dir("secure");
    let pki = dir.join("pki");
    let trust = dir.join("trust");
    let server_trust = dir.join("trust-server");
    std::fs::create_dir_all(&pki)?;
    std::fs::create_dir_all(&trust)?;
    std::fs::create_dir_all(&server_trust)?;

    let (server_certificate, server_key) =
        make_certificate(&pki, "server", "urn:dtsp:opcua:server")?;
    let (client_certificate, client_key) =
        make_certificate(&pki, "client", "urn:dtsp:opcua:client")?;

    // 客户端信任目录放服务端证书，服务端信任目录放客户端证书：自签名证书作为
    // 直接信任锚，链校验走 mbedtls memory store。
    std::fs::copy(&server_certificate, trust.join("server.der"))?;
    std::fs::copy(&client_certificate, server_trust.join("client.der"))?;

    let mut security_section = format!(
        "\n[connections.opcua.security]\ncertificate = \"{}\"\nprivate_key = \"{}\"\ntrust_list = \"{}\"\n",
        server_certificate.display(),
        server_key.display(),
        server_trust.display()
    );
    for (username, password, role) in users {
        security_section.push_str(&format!(
            "\n[[connections.opcua.security.users]]\nusername = \"{username}\"\npassword = \"{password}\"\nrole = \"{role}\"\n"
        ));
    }
    let server_toml = server_config(port, "Basic256Sha256", "SignAndEncrypt", &security_section);

    let settings = users
        .iter()
        .map(|(username, password, _)| SecuritySettings {
            policy: SecurityPolicy::Basic256Sha256,
            mode: SecurityMode::SignAndEncrypt,
            application_uri: "urn:dtsp:opcua:client".into(),
            certificate: Some(client_certificate.clone()),
            private_key: Some(client_key.clone()),
            trust_list: Some(trust.clone()),
            crl_list: None,
            rejected_dir: None,
            accept_all: false,
            allow_none_sessions: false,
            username: Some((*username).into()),
            password: Some((*password).into()),
            users: Vec::new(),
            ..SecuritySettings::default()
        })
        .collect();

    Ok((
        TempConfig::write_in(dir, &server_toml, points_toml)?,
        settings,
    ))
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

/// 启动 Server 并把 stdout/stderr 转发到 channel，用于断言日志。
fn spawn_server_capture(cwd: &Path) -> Result<(Child, mpsc::UnboundedReceiver<String>)> {
    let mut child = Command::new(env!("CARGO_BIN_EXE_opcua-server"))
        .current_dir(cwd)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .context("启动 opcua-server 失败")?;
    let stdout = child.stdout.take().context("读取 Server stdout 失败")?;
    let stderr = child.stderr.take().context("读取 Server stderr 失败")?;
    let (tx, rx) = mpsc::unbounded_channel();

    for reader in [
        Box::new(stdout) as Box<dyn std::io::Read + Send>,
        Box::new(stderr),
    ] {
        let tx = tx.clone();
        std::thread::spawn(move || {
            for line in BufReader::new(reader).lines() {
                let Ok(line) = line else { break };
                if tx.send(line).is_err() {
                    break;
                }
            }
        });
    }

    Ok((child, rx))
}

async fn wait_for_audit_line(
    logs: &mut mpsc::UnboundedReceiver<String>,
    tag: &str,
    expected: &str,
) -> Result<String> {
    let mut seen = Vec::new();
    let result = timeout(Duration::from_secs(5), async {
        while let Some(line) = logs.recv().await {
            seen.push(line.clone());
            if line.contains(tag) && line.contains(expected) {
                return Ok(line);
            }
        }
        bail!("服务端日志通道关闭")
    })
    .await;

    match result {
        Ok(result) => result,
        Err(_) => bail!("等待 {tag} 日志超时，已看到: {}", seen.join(" | ")),
    }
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
    let port = free_port()?;
    let endpoint = format!("opc.tcp://127.0.0.1:{port}");
    let config = TempConfig::prepare(port)?;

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
    let port = free_port()?;
    let endpoint = format!("opc.tcp://127.0.0.1:{port}");
    let config = TempConfig::prepare(port)?;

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
    let port = free_port()?;
    let endpoint = format!("opc.tcp://127.0.0.1:{port}");
    let (config, settings) =
        prepare_secure_config(port, &[("operator", "secret", "admin")], DEFAULT_POINTS)?;
    let security = settings.into_iter().next().context("缺少客户端安全设置")?;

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

#[tokio::test]
async fn secure_server_limits_none_channel_to_discovery() -> Result<()> {
    let port = free_port()?;
    let endpoint = format!("opc.tcp://127.0.0.1:{port}");
    let (config, _settings) =
        prepare_secure_config(port, &[("operator", "secret", "operator")], DEFAULT_POINTS)?;
    let mut server = spawn_server(&config.0)?;

    let endpoints = timeout(WAIT_TIMEOUT, async {
        loop {
            match discover_endpoints(&endpoint, PROBE_TIMEOUT).await {
                Ok(endpoints) => break endpoints,
                Err(_) => tokio::time::sleep(Duration::from_millis(100)).await,
            }
        }
    })
    .await
    .context("等待 GetEndpoints 超时")?;

    assert!(
        endpoints.iter().any(|e| e.policy_name() == "none"),
        "应保留 None 端点供标准客户端发现: {endpoints:?}"
    );
    assert!(
        endpoints
            .iter()
            .any(|e| e.policy_name() == "basic256sha256"),
        "应保留已配置的加密端点: {endpoints:?}"
    );
    assert!(
        endpoints
            .iter()
            .all(|e| e.server_application_uri == "urn:dtsp:opcua:server"),
        "GetEndpoints 应返回配置的 applicationUri: {endpoints:?}"
    );

    // None 端点只允许发现服务：匿名连接可以取端点清单，但建立会话/读取会被拒绝。
    let anonymous = SecuritySettings::default();
    let result = timeout(
        Duration::from_secs(10),
        connect_checked(&endpoint, PROBE_TIMEOUT, &anonymous),
    )
    .await;
    let error = match result {
        Ok(Err(error)) => error,
        Ok(Ok(_)) => panic!("None 通道不应允许建立会话"),
        Err(error) => return Err(error).context("None 通道连接超时"),
    };
    assert!(
        format!("{error:#}").contains("BadSecurityPolicyRejected"),
        "None 通道应以 BadSecurityPolicyRejected 拒绝，实际: {error:#}"
    );

    let _ = server.kill();
    let _ = server.wait();
    Ok(())
}

#[tokio::test]
async fn secure_server_rejects_anonymous_session() -> Result<()> {
    let port = free_port()?;
    let endpoint = format!("opc.tcp://127.0.0.1:{port}");
    let (config, settings) =
        prepare_secure_config(port, &[("operator", "secret", "operator")], DEFAULT_POINTS)?;
    let mut anonymous = settings.into_iter().next().context("缺少客户端安全设置")?;
    anonymous.username = None;
    anonymous.password = None;

    let mut server = spawn_server(&config.0)?;
    let result = timeout(
        Duration::from_secs(10),
        connect_checked(&endpoint, PROBE_TIMEOUT, &anonymous),
    )
    .await;

    let error = match result {
        Ok(Err(error)) => error,
        Ok(Ok(_)) => panic!("匿名客户端不应能建立安全会话"),
        Err(error) => return Err(error).context("匿名连接超时"),
    };
    let message = format!("{error:#}");
    assert!(
        [
            "BadUserAccessDenied",
            "BadIdentityTokenRejected",
            "BadConnectionRejected"
        ]
        .iter()
        .any(|code| message.contains(code)),
        "匿名会话应被拒绝，实际: {message}"
    );

    let _ = server.kill();
    let _ = server.wait();
    Ok(())
}

#[tokio::test]
async fn secure_server_without_users_refuses_to_start() -> Result<()> {
    let port = free_port()?;
    let (config, _settings) = prepare_secure_config(port, &[], DEFAULT_POINTS)?;
    let (mut server, mut logs) = spawn_server_capture(&config.0)?;

    let line = timeout(Duration::from_secs(10), async {
        while let Some(line) = logs.recv().await {
            if line.contains("security.users") {
                return line;
            }
        }
        String::new()
    })
    .await
    .context("等待服务端启动失败日志超时")?;

    assert!(
        line.contains("security.users"),
        "应输出缺少用户的启动错误，实际: {line}"
    );
    let status = server.wait()?;
    assert!(!status.success(), "安全模式无用户时进程应非 0 退出");
    Ok(())
}

#[tokio::test]
async fn role_authorization_restricts_read_and_write() -> Result<()> {
    let port = free_port()?;
    let endpoint = format!("opc.tcp://127.0.0.1:{port}");
    let (config, settings) = prepare_secure_config(
        port,
        &[
            ("operator", "secret", "operator"),
            ("viewer", "viewer", "viewer"),
        ],
        ROLE_POINTS,
    )?;
    let operator = &settings[0];
    let viewer = &settings[1];

    let mut server = spawn_server(&config.0)?;
    let operator_client = wait_connectable(&endpoint, operator).await?;
    let viewer_client = wait_connectable(&endpoint, viewer).await?;

    let ns = resolve_namespace(&operator_client, "urn:dtsp:opcua:lab").await?;
    let temperature = ua::NodeId::string(ns, "Temperature");
    let pressure = ua::NodeId::string(ns, "Pressure");

    // operator：Temperature 可读写，Pressure 可读。
    assert_eq!(
        read_typed_value(&operator_client, &temperature).await?,
        "25.000"
    );
    write_typed_value(&operator_client, &temperature, "30").await?;
    assert_eq!(
        read_typed_value(&operator_client, &temperature).await?,
        "30.000"
    );
    read_typed_value(&operator_client, &pressure).await?;

    // viewer：Temperature 可读不可写，Pressure 不可读。
    assert_eq!(
        read_typed_value(&viewer_client, &temperature).await?,
        "30.000"
    );
    let denied_write = write_typed_value(&viewer_client, &temperature, "35").await;
    assert!(
        denied_write.is_err(),
        "viewer 不应能写 Temperature: {denied_write:?}"
    );
    let denied_read = read_typed_value(&viewer_client, &pressure).await;
    assert!(
        denied_read.is_err(),
        "viewer 不应能读 Pressure: {denied_read:?}"
    );

    // 被拒的写入不能改变点位值。
    assert_eq!(
        read_typed_value(&operator_client, &temperature).await?,
        "30.000"
    );

    disconnect(viewer_client).await;
    disconnect(operator_client).await;
    let _ = server.kill();
    let _ = server.wait();
    Ok(())
}

#[tokio::test]
async fn write_audit_records_user_point_value_and_result() -> Result<()> {
    let port = free_port()?;
    let endpoint = format!("opc.tcp://127.0.0.1:{port}");
    let (config, settings) =
        prepare_secure_config(port, &[("operator", "secret", "operator")], AUDIT_POINTS)?;
    let operator = &settings[0];

    let (mut server, mut logs) = spawn_server_capture(&config.0)?;
    let client = wait_connectable(&endpoint, operator).await?;
    let ns = resolve_namespace(&client, "urn:dtsp:opcua:lab").await?;
    let temperature = ua::NodeId::string(ns, "Temperature");

    write_typed_value(&client, &temperature, "42").await?;
    let accepted = wait_for_audit_line(&mut logs, "[WriteAudit]", "result=accepted").await?;
    assert!(accepted.contains("user=operator"), "{accepted}");
    assert!(accepted.contains("role=operator"), "{accepted}");
    assert!(accepted.contains("point=Temperature"), "{accepted}");
    assert!(accepted.contains("value=Double(42.0)"), "{accepted}");

    assert!(
        write_typed_value(&client, &temperature, "120")
            .await
            .is_err()
    );
    let rejected = wait_for_audit_line(&mut logs, "[WriteAudit]", "result=rejected").await?;
    assert!(rejected.contains("value=Double(120.0)"), "{rejected}");
    assert!(rejected.contains("error="), "{rejected}");

    disconnect(client).await;
    let _ = server.kill();
    let _ = server.wait();
    Ok(())
}

/// 登录/登出审计：成功登录、错误密码拒绝和正常断开都输出可关联的会话日志。
#[tokio::test]
async fn session_audit_records_login_rejection_and_logout() -> Result<()> {
    let port = free_port()?;
    let endpoint = format!("opc.tcp://127.0.0.1:{port}");
    let (config, settings) =
        prepare_secure_config(port, &[("operator", "secret", "operator")], DEFAULT_POINTS)?;
    let security = settings.into_iter().next().context("缺少客户端安全设置")?;

    let (mut server, mut logs) = spawn_server_capture(&config.0)?;
    let client = wait_connectable(&endpoint, &security).await?;

    let login =
        wait_for_audit_line(&mut logs, "[SessionAudit]", "event=login user=operator").await?;
    assert!(login.contains("role=operator"), "{login}");

    let mut wrong_password = security.clone();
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
    let rejected = wait_for_audit_line(
        &mut logs,
        "[SessionAudit]",
        "event=login-rejected user=operator",
    )
    .await?;
    assert!(rejected.contains("reason=bad-password"), "{rejected}");

    disconnect(client).await;
    let logout =
        wait_for_audit_line(&mut logs, "[SessionAudit]", "event=logout user=operator").await?;
    assert!(logout.contains("session="), "{logout}");

    let _ = server.kill();
    let _ = server.wait();
    Ok(())
}

/// 安全文件热更新：覆盖证书/私钥或变更信任目录后，进程内重启 UA_Server。
#[tokio::test]
async fn cert_change_restarts_server_in_process() -> Result<()> {
    let port = free_port()?;
    let endpoint = format!("opc.tcp://127.0.0.1:{port}");
    let (config, settings) =
        prepare_secure_config(port, &[("operator", "secret", "operator")], DEFAULT_POINTS)?;
    let mut security = settings.into_iter().next().context("缺少客户端安全设置")?;
    // 轮换后是新的自签名证书，客户端接受任意服务端证书以便验证重启后仍可连接。
    security.accept_all = true;

    let pki = config.0.join("pki");
    let (mut server, mut logs) = spawn_server_capture(&config.0)?;
    let client = wait_connectable(&endpoint, &security).await?;
    assert!(probe_read(&client).await, "初始连接应可读");

    let (rotated_cert, rotated_key) =
        make_certificate(&pki, "server-rotated", "urn:dtsp:opcua:server")?;
    std::fs::copy(&rotated_cert, pki.join("server.der"))?;
    std::fs::copy(&rotated_key, pki.join("server.key"))?;

    let detecting = wait_for_audit_line(&mut logs, "[CertReload]", "正在重启 Server").await?;
    assert!(detecting.contains("安全文件变更"), "{detecting}");

    let restarted =
        wait_for_audit_line(&mut logs, "[CertReload]", "已重新加载安全配置并重启").await?;
    assert!(
        restarted.contains("已重新加载安全配置并重启"),
        "{restarted}"
    );
    assert!(
        server.try_wait()?.is_none(),
        "证书变更只应重启 UA_Server，不应退出进程"
    );

    let client = wait_connectable(&endpoint, &security).await?;
    assert!(probe_read(&client).await, "重启后端点应可再次连接");
    disconnect(client).await;

    // 信任目录新增证书同样触发重建；复制已有客户端证书，保证新信任列表仍可加载。
    let trust = config.0.join("trust-server");
    std::fs::copy(trust.join("client.der"), trust.join("client-2.der"))?;

    let detecting = wait_for_audit_line(&mut logs, "[CertReload]", "正在重启 Server").await?;
    assert!(detecting.contains("安全文件变更"), "{detecting}");
    let restarted =
        wait_for_audit_line(&mut logs, "[CertReload]", "已重新加载安全配置并重启").await?;
    assert!(
        restarted.contains("已重新加载安全配置并重启"),
        "{restarted}"
    );
    assert!(server.try_wait()?.is_none(), "信任目录变更不应退出进程");

    let client = wait_connectable(&endpoint, &security).await?;
    assert!(probe_read(&client).await, "信任目录变更后端点应可再次连接");
    disconnect(client).await;

    let _ = server.kill();
    let _ = server.wait();
    Ok(())
}

/// C7：CA 签发的服务端叶子轮换后，客户端只信任根 CA 也能自动重连。
#[tokio::test]
async fn ca_signed_leaf_rotation_keeps_client_trust() -> Result<()> {
    if std::process::Command::new("openssl")
        .arg("version")
        .output()
        .is_err()
    {
        return Ok(());
    }
    let port = free_port()?;
    let endpoint = format!("opc.tcp://127.0.0.1:{port}");
    let application_uri = "urn:dtsp:opcua:server";
    let directory = temp_dir("ca-signed");
    let pki = directory.join("pki");
    let trust = directory.join("trust");
    let server_trust = directory.join("trust-server");
    std::fs::create_dir_all(&pki)?;
    std::fs::create_dir_all(&trust)?;
    std::fs::create_dir_all(&server_trust)?;

    let ca = create_local_ca(&pki, "Integration Root CA", "DTSP", "CN", 365)?;
    let server_spec = CertificateSpec::for_server(&endpoint, application_uri)?;
    let server_leaf = issue_leaf(&ca, &server_spec)?;
    let server_certificate = pki.join("server.der");
    let server_key = pki.join("server.key");
    write_generated(&server_certificate, &server_key, &server_leaf, true)?;
    let client_spec = CertificateSpec::for_client("urn:dtsp:opcua:client");
    let client_leaf = issue_leaf(&ca, &client_spec)?;
    let client_certificate = pki.join("client.der");
    let client_key = pki.join("client.key");
    write_generated(&client_certificate, &client_key, &client_leaf, true)?;
    std::fs::copy(pki.join("ca/ca.der"), trust.join("ca.der"))?;
    std::fs::copy(pki.join("ca/ca.der"), server_trust.join("ca.der"))?;

    let security_section = format!(
        "\n[connections.opcua.security]\ncertificate = \"{}\"\nprivate_key = \"{}\"\ntrust_list = \"{}\"\n\n[[connections.opcua.security.users]]\nusername = \"operator\"\npassword = \"secret\"\nrole = \"operator\"\n",
        server_certificate.display(),
        server_key.display(),
        server_trust.display()
    );
    let server_toml = server_config(port, "Basic256Sha256", "SignAndEncrypt", &security_section);
    let config = TempConfig::write(port, &server_toml, DEFAULT_POINTS)?;
    let server_security = SecuritySettings {
        policy: SecurityPolicy::Basic256Sha256,
        mode: SecurityMode::SignAndEncrypt,
        application_uri: application_uri.into(),
        certificate: Some(server_certificate.clone()),
        private_key: Some(server_key.clone()),
        trust_list: Some(server_trust.clone()),
        ..SecuritySettings::default()
    };
    let client_security = SecuritySettings {
        policy: SecurityPolicy::Basic256Sha256,
        mode: SecurityMode::SignAndEncrypt,
        application_uri: "urn:dtsp:opcua:client".into(),
        certificate: Some(client_certificate),
        private_key: Some(client_key),
        trust_list: Some(trust),
        username: Some("operator".into()),
        password: Some("secret".into()),
        ..SecuritySettings::default()
    };

    let (mut server, mut logs) = spawn_server_capture(&config.0)?;
    let client = wait_connectable(&endpoint, &client_security).await?;
    assert!(probe_read(&client).await, "初始连接应可读");
    disconnect(client).await;
    let before = inspect_file(&server_certificate)?.sha256_fingerprint;

    let plan = plan_server_rotation(&server_security, &endpoint, application_uri)?;
    assert!(
        matches!(
            plan.mode,
            comm_opcua::security::RotationMode::CaSigned { .. }
        ),
        "应使用现有根 CA 轮换"
    );
    let outcome = rotate_server_leaf(&plan)?;
    assert_ne!(before, outcome.new_info.sha256_fingerprint);

    let detecting = wait_for_audit_line(&mut logs, "[CertReload]", "正在重启 Server").await?;
    assert!(detecting.contains("安全文件变更"), "{detecting}");
    let restarted =
        wait_for_audit_line(&mut logs, "[CertReload]", "已重新加载安全配置并重启").await?;
    assert!(
        restarted.contains("已重新加载安全配置并重启"),
        "{restarted}"
    );

    let client = wait_connectable(&endpoint, &client_security).await?;
    assert!(probe_read(&client).await, "CA 轮换后客户端应可重连读取");
    disconnect(client).await;
    let _ = server.kill();
    let _ = server.wait();
    Ok(())
}

/// 点位热重载：新增点位、开启模拟生效；类型变化被拒绝且服务继续运行。
#[tokio::test]
async fn points_change_restarts_server_and_keeps_values() -> Result<()> {
    let port = free_port()?;
    let endpoint = format!("opc.tcp://127.0.0.1:{port}");
    let config = TempConfig::write(
        port,
        &server_config(port, "None", "None", ""),
        HOT_POINTS_INITIAL,
    )?;
    let points_file = config.0.join("config").join("points.toml");

    let (mut server, mut logs) = spawn_server_capture(&config.0)?;
    let client = wait_connectable(&endpoint, &SecuritySettings::default()).await?;
    let ns = resolve_namespace(&client, "urn:dtsp:opcua:lab").await?;
    let temperature = ua::NodeId::string(ns, "Temperature");
    let valve = ua::NodeId::string(ns, "Valve");
    assert_eq!(read_typed_value(&client, &temperature).await?, "25.000");
    assert_eq!(read_typed_value(&client, &valve).await?, "50.000");

    std::fs::write(&points_file, HOT_POINTS_UPDATED)?;

    let detecting =
        wait_for_audit_line(&mut logs, "[ConfigReload]", "检测到 points.toml 变更").await?;
    assert!(detecting.contains("重载点位配置"), "{detecting}");
    let reloaded = wait_for_audit_line(&mut logs, "[ConfigReload]", "点位配置已重载").await?;
    assert!(reloaded.contains("Server 已重启"), "{reloaded}");

    let client = wait_connectable(&endpoint, &SecuritySettings::default()).await?;
    let pressure = ua::NodeId::string(ns, "Pressure");
    assert_eq!(
        read_typed_value(&client, &pressure).await?,
        "10.500",
        "新增点位应可读"
    );
    assert_eq!(
        read_typed_value(&client, &valve).await?,
        "50.000",
        "已有点位应保留当前值"
    );

    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let value = read_typed_value(&client, &temperature).await?;
        if value != "25.000" {
            break;
        }
        if Instant::now() >= deadline {
            bail!("模拟参数重载后 Temperature 未变化");
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }

    // 数据类型变化无法平滑迁移，应拒绝并继续使用旧配置。
    let incompatible = HOT_POINTS_INITIAL.replacen(
        "data_type = \"double\"\ninitial_value = 25.0",
        "data_type = \"int32\"\ninitial_value = 26",
        1,
    );
    assert!(incompatible.contains("int32"), "测试配置未替换成功");
    std::fs::write(&points_file, &incompatible)?;

    let rejected =
        wait_for_audit_line(&mut logs, "[ConfigReload]", "拒绝 points.toml 变更").await?;
    assert!(rejected.contains("数据类型变化"), "{rejected}");
    assert!(server.try_wait()?.is_none(), "配置被拒绝后进程不应退出");

    let client = wait_connectable(&endpoint, &SecuritySettings::default()).await?;
    let value = read_typed_value(&client, &temperature).await?;
    assert!(
        value.parse::<f64>().is_ok(),
        "旧配置应继续提供 Temperature，实际: {value}"
    );

    let _ = server.kill();
    let _ = server.wait();
    Ok(())
}

/// 点位热重载：无 SQLite 时，内存历史也应迁移到新的 HistoryStore。
#[tokio::test]
async fn history_survives_points_reload_without_sqlite() -> Result<()> {
    let port = free_port()?;
    let endpoint = format!("opc.tcp://127.0.0.1:{port}");
    let config = TempConfig::write(
        port,
        &server_config(port, "None", "None", ""),
        HISTORY_HOT_POINTS_INITIAL,
    )?;
    let points_file = config.0.join("config").join("points.toml");

    let (mut server, mut logs) = spawn_server_capture(&config.0)?;
    let client = wait_connectable(&endpoint, &SecuritySettings::default()).await?;
    let ns = resolve_namespace(&client, "urn:dtsp:opcua:lab").await?;
    let temperature = ua::NodeId::string(ns, "Temperature");
    write_typed_value(&client, &temperature, "30.0").await?;
    disconnect(client).await;

    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .context("系统时间早于 UNIX_EPOCH")?
        .as_nanos()
        .cast_signed();
    let start = ua::DateTime::try_from_unix_timestamp_nanos(now - 60_000_000_000)
        .context("构造历史读取起点失败")?;
    let end = ua::DateTime::try_from_unix_timestamp_nanos(now + 60_000_000_000)
        .context("构造历史读取终点失败")?;

    let mut history = connect_sync(&endpoint, &SecuritySettings::default())?;
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut samples = read_raw_history(&mut history, &temperature, &start, &end, 0)?;
    while samples.is_empty() {
        if Instant::now() >= deadline {
            bail!("热重载前未产生历史样本");
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
        samples = read_raw_history(&mut history, &temperature, &start, &end, 0)?;
    }
    history.disconnect();

    std::fs::write(&points_file, HISTORY_HOT_POINTS_UPDATED)?;
    wait_for_audit_line(&mut logs, "[ConfigReload]", "检测到 points.toml 变更").await?;
    wait_for_audit_line(&mut logs, "[ConfigReload]", "点位配置已重载").await?;

    let client = wait_connectable(&endpoint, &SecuritySettings::default()).await?;
    let pressure = ua::NodeId::string(ns, "Pressure");
    assert_eq!(
        read_typed_value(&client, &pressure).await?,
        "10.500",
        "热重载后应能读取新增点位"
    );
    disconnect(client).await;

    let mut history = connect_sync(&endpoint, &SecuritySettings::default())?;
    let persisted = read_raw_history(&mut history, &temperature, &start, &end, 0)?;
    history.disconnect();
    assert!(
        !persisted.is_empty(),
        "无 SQLite 时点位热重载后历史样本不应丢失"
    );

    let _ = server.kill();
    let _ = server.wait();
    Ok(())
}

/// server.toml 热重载：端点切换生效，非法配置被拒绝且进程继续运行。
#[tokio::test]
async fn server_config_change_restarts_server_and_moves_endpoint() -> Result<()> {
    let port = free_port()?;
    let new_port = loop {
        let candidate = free_port()?;
        if candidate != port {
            break candidate;
        }
    };
    let old_endpoint = format!("opc.tcp://127.0.0.1:{port}");
    let new_endpoint = format!("opc.tcp://127.0.0.1:{new_port}");
    let config = TempConfig::write(
        port,
        &server_config(port, "None", "None", ""),
        DEFAULT_POINTS,
    )?;
    let server_file = config.0.join("config").join("server.toml");

    let (mut server, mut logs) = spawn_server_capture(&config.0)?;
    let client = wait_connectable(&old_endpoint, &SecuritySettings::default()).await?;
    let ns = resolve_namespace(&client, "urn:dtsp:opcua:lab").await?;

    std::fs::write(&server_file, server_config(new_port, "None", "None", ""))?;

    let detecting =
        wait_for_audit_line(&mut logs, "[ConfigReload]", "检测到 server.toml 变更").await?;
    assert!(detecting.contains("重载服务端配置"), "{detecting}");
    let reloaded = wait_for_audit_line(&mut logs, "[ConfigReload]", "server.toml 已重载").await?;
    assert!(reloaded.contains("Server 已重启"), "{reloaded}");

    let new_client = wait_connectable(&new_endpoint, &SecuritySettings::default()).await?;
    let temperature = ua::NodeId::string(ns, "Temperature");
    assert_eq!(
        read_typed_value(&new_client, &temperature).await?,
        "25.000",
        "新端点应提供原点位"
    );
    assert!(
        connect_checked(&old_endpoint, PROBE_TIMEOUT, &SecuritySettings::default())
            .await
            .is_err(),
        "旧端点应已关闭"
    );
    assert!(!probe_read(&client).await, "旧端点客户端应失效");

    // 非法 TOML 应被拒绝，进程继续使用上一份配置。
    std::fs::write(&server_file, "[[connections]\n")?;

    let rejected =
        wait_for_audit_line(&mut logs, "[ConfigReload]", "拒绝 server.toml 变更").await?;
    assert!(!rejected.is_empty());
    assert!(server.try_wait()?.is_none(), "配置被拒绝后进程不应退出");

    let new_client = wait_connectable(&new_endpoint, &SecuritySettings::default()).await?;
    assert_eq!(read_typed_value(&new_client, &temperature).await?, "25.000");

    let _ = server.kill();
    let _ = server.wait();
    Ok(())
}

/// 服务端信任列表：只信任目录中的客户端证书，未受信客户端在握手阶段被拒。
#[tokio::test]
async fn server_rejects_client_not_in_trust_list() -> Result<()> {
    let port = free_port()?;
    let endpoint = format!("opc.tcp://127.0.0.1:{port}");
    let (config, settings) =
        prepare_secure_config(port, &[("operator", "secret", "admin")], DEFAULT_POINTS)?;
    let trusted = settings.into_iter().next().context("缺少客户端安全设置")?;

    let mut server = spawn_server(&config.0)?;
    let client = wait_connectable(&endpoint, &trusted).await?;
    assert!(probe_read(&client).await, "受信客户端应能连接");
    disconnect(client).await;

    // 新证书不在服务端信任目录中。
    let (intruder_certificate, intruder_key) =
        make_certificate(&config.0.join("pki"), "intruder", "urn:dtsp:opcua:client")?;
    let untrusted = SecuritySettings {
        certificate: Some(intruder_certificate),
        private_key: Some(intruder_key),
        ..trusted
    };

    let result = timeout(
        Duration::from_secs(10),
        connect_checked(&endpoint, PROBE_TIMEOUT, &untrusted),
    )
    .await;
    assert!(
        matches!(result, Ok(Err(_))),
        "未受信客户端应被拒绝，实际: {result:?}"
    );

    let _ = server.kill();
    let _ = server.wait();
    Ok(())
}

/// CRL：服务端加载吊销列表后，已吊销的客户端证书在握手中被拒。
#[tokio::test]
async fn crl_revoked_client_is_rejected() -> Result<()> {
    let port = free_port()?;
    let endpoint = format!("opc.tcp://127.0.0.1:{port}");
    let dir = temp_dir("crl");
    let pki = dir.join("pki");
    std::fs::create_dir_all(&pki)?;

    let client_trust = dir.join("trust-client");
    std::fs::create_dir_all(&client_trust)?;
    let (server_certificate, server_key) =
        make_certificate(&pki, "server", "urn:dtsp:opcua:server")?;
    std::fs::copy(&server_certificate, client_trust.join("server.der"))?;

    let ca = CaPki::create(&dir.join("ca"), &dir.join("trust-server"), &dir.join("crl"))?;
    let security_section = format!(
        "\n[connections.opcua.security]\ncertificate = \"{}\"\nprivate_key = \"{}\"\ntrust_list = \"{}\"\ncrl_list = \"{}\"\n\n[[connections.opcua.security.users]]\nusername = \"operator\"\npassword = \"secret\"\nrole = \"admin\"\n",
        server_certificate.display(),
        server_key.display(),
        dir.join("trust-server").display(),
        dir.join("crl").display()
    );
    let config = TempConfig::write(
        port,
        &server_config(port, "Basic256Sha256", "SignAndEncrypt", &security_section),
        DEFAULT_POINTS,
    )?;

    let security = SecuritySettings {
        policy: SecurityPolicy::Basic256Sha256,
        mode: SecurityMode::SignAndEncrypt,
        application_uri: "urn:dtsp:opcua:client".into(),
        certificate: Some(ca.client_certificate.clone()),
        private_key: Some(ca.client_key.clone()),
        trust_list: Some(client_trust),
        crl_list: None,
        rejected_dir: None,
        accept_all: false,
        allow_none_sessions: false,
        username: Some("operator".into()),
        password: Some("secret".into()),
        users: Vec::new(),
        ..SecuritySettings::default()
    };

    // 1. 未吊销：CRL 覆盖 CA 且不含该证书，允许连接。
    let mut server = spawn_server(&config.0)?;
    let client = wait_connectable(&endpoint, &security).await?;
    assert!(probe_read(&client).await, "未吊销的证书应能连接");
    disconnect(client).await;
    let _ = server.kill();
    let _ = server.wait();

    // 2. 吊销并重建 CRL；CRL 在 Server 启动时加载，因此需要重启。
    ca.revoke_client()?;
    let mut server = spawn_server(&config.0)?;
    let result = timeout(
        Duration::from_secs(10),
        connect_checked(&endpoint, PROBE_TIMEOUT, &security),
    )
    .await;
    assert!(
        matches!(result, Ok(Err(_))),
        "已吊销的客户端证书应被拒绝，实际: {result:?}"
    );

    let _ = server.kill();
    let _ = server.wait();
    Ok(())
}

/// 不受信客户端证书被拒后，DER 会以 `CN[指纹].der` 落进 `security.rejected_dir`；
/// 把该 CA 移入信任目录并热重载后即可连上，且不再产生新的 rejected 文件。
#[tokio::test]
async fn untrusted_client_certificate_lands_in_rejected_dir() -> Result<()> {
    let port = free_port()?;
    let endpoint = format!("opc.tcp://127.0.0.1:{port}");
    let dir = temp_dir("rejected");
    let pki = dir.join("pki");
    std::fs::create_dir_all(&pki)?;

    // 两条互不相干的 CA：客户端证书由 client CA 签发，服务端只信任 server CA。
    let client_ca = CaPki::create(
        &dir.join("ca-client"),
        &dir.join("trust-client"),
        &dir.join("crl-client"),
    )?;
    let _server_ca = CaPki::create(
        &dir.join("ca-server"),
        &dir.join("trust-server"),
        &dir.join("crl-server"),
    )?;

    let (server_certificate, server_key) =
        make_certificate(&pki, "server", "urn:dtsp:opcua:server")?;
    std::fs::copy(
        &server_certificate,
        dir.join("trust-client").join("server.der"),
    )?;

    let rejected_dir = dir.join("rejected");
    let security_section = format!(
        "\n[connections.opcua.security]\ncertificate = \"{}\"\nprivate_key = \"{}\"\ntrust_list = \"{}\"\nrejected_dir = \"{}\"\n\n[[connections.opcua.security.users]]\nusername = \"operator\"\npassword = \"secret\"\nrole = \"admin\"\n",
        server_certificate.display(),
        server_key.display(),
        dir.join("trust-server").display(),
        rejected_dir.display()
    );
    let config = TempConfig::write(
        port,
        &server_config(port, "Basic256Sha256", "SignAndEncrypt", &security_section),
        DEFAULT_POINTS,
    )?;

    let security = SecuritySettings {
        policy: SecurityPolicy::Basic256Sha256,
        mode: SecurityMode::SignAndEncrypt,
        application_uri: "urn:dtsp:opcua:client".into(),
        certificate: Some(client_ca.client_certificate.clone()),
        private_key: Some(client_ca.client_key.clone()),
        trust_list: Some(dir.join("trust-client")),
        crl_list: None,
        rejected_dir: None,
        accept_all: false,
        allow_none_sessions: false,
        username: Some("operator".into()),
        password: Some("secret".into()),
        users: Vec::new(),
        ..SecuritySettings::default()
    };

    let mut server = spawn_server(&config.0)?;
    wait_listening(port).await?;

    // 1. 客户端证书不在信任列表：握手被拒，证书落进 rejected 目录。
    let result = timeout(
        Duration::from_secs(10),
        connect_checked(&endpoint, PROBE_TIMEOUT, &security),
    )
    .await;
    assert!(
        matches!(result, Ok(Err(_))),
        "不受信的客户端证书应被拒绝，实际: {result:?}"
    );

    let expected = std::fs::read(&client_ca.client_certificate)?;
    let rejected = wait_rejected_certificate(&rejected_dir, &expected).await?;
    assert!(
        rejected
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| name.contains("[") && name.ends_with(".der")),
        "rejected 文件名应为 CN[指纹].der: {}",
        rejected.display()
    );

    // 2. 把客户端 CA 移进信任目录，热重载后连接成功，且不再新增 rejected 文件。
    std::fs::copy(
        dir.join("trust-client").join("ca.der"),
        dir.join("trust-server").join("client-ca.der"),
    )?;
    let client = wait_connectable(&endpoint, &security).await?;
    assert!(probe_read(&client).await, "信任后应能正常读取");
    disconnect(client).await;

    let count = std::fs::read_dir(&rejected_dir)?.count();
    assert_eq!(count, 1, "信任后不应再产生新的 rejected 文件");

    let _ = server.kill();
    let _ = server.wait();
    Ok(())
}

/// 等服务端端口可连接（业务连接可能仍被证书拒绝）。
async fn wait_listening(port: u16) -> Result<()> {
    let deadline = Instant::now() + WAIT_TIMEOUT;
    while std::net::TcpStream::connect(("127.0.0.1", port)).is_err() {
        if Instant::now() >= deadline {
            bail!("服务端未在 {}s 内监听端口 {port}", WAIT_TIMEOUT.as_secs());
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    Ok(())
}

/// 轮询 rejected 目录，等到与客户端证书逐字节相同的 DER 出现。
async fn wait_rejected_certificate(dir: &Path, expected: &[u8]) -> Result<PathBuf> {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if let Ok(entries) = std::fs::read_dir(dir) {
            for entry in entries.flatten() {
                let path = entry.path();
                if path.is_file() && std::fs::read(&path).is_ok_and(|bytes| bytes == expected) {
                    return Ok(path);
                }
            }
        }
        if Instant::now() >= deadline {
            bail!("rejected 目录 {} 中未出现客户端证书", dir.display());
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

/// 浏览级授权：无读权限的点位不能被直接 Browse，也不能读取 BrowseName 属性。
#[tokio::test]
async fn browse_denies_nodes_without_read_permission() -> Result<()> {
    let port = free_port()?;
    let endpoint = format!("opc.tcp://127.0.0.1:{port}");
    let (config, settings) = prepare_secure_config(
        port,
        &[
            ("operator", "secret", "operator"),
            ("viewer", "viewer", "viewer"),
        ],
        ROLE_POINTS,
    )?;
    let operator = &settings[0];
    let viewer = &settings[1];

    let mut server = spawn_server(&config.0)?;
    let operator_client = wait_connectable(&endpoint, operator).await?;
    let viewer_client = wait_connectable(&endpoint, viewer).await?;

    let ns = resolve_namespace(&operator_client, "urn:dtsp:opcua:lab").await?;
    let temperature = ua::NodeId::string(ns, "Temperature");
    let pressure = ua::NodeId::string(ns, "Pressure");
    let browse = ua::BrowseDescription::default();

    // operator 可读 Pressure，因此可以浏览；viewer 无读权限，直接 Browse 被拒。
    assert!(
        operator_client
            .browse(&browse.clone().with_node_id(&pressure))
            .await
            .is_ok(),
        "operator 应能浏览 Pressure"
    );
    assert!(
        viewer_client
            .browse(&browse.clone().with_node_id(&pressure))
            .await
            .is_err(),
        "无读权限的 viewer 不应能浏览 Pressure"
    );

    // viewer 读取 BrowseName 属性同样被拒。
    let denied = viewer_client
        .read_attribute(&pressure, ua::AttributeId::BROWSENAME_T)
        .await?;
    assert!(
        denied.status().is_some_and(|status| !status.is_good()),
        "viewer 读取 Pressure 的 BrowseName 应被拒: {:?}",
        denied.status()
    );

    // Temperature 对 viewer 可读，浏览与属性读取都正常。
    assert!(
        viewer_client
            .browse(&browse.clone().with_node_id(&temperature))
            .await
            .is_ok(),
        "viewer 应能浏览可读的 Temperature"
    );
    let allowed = viewer_client
        .read_attribute(&temperature, ua::AttributeId::BROWSENAME_T)
        .await?;
    assert!(
        allowed.status().is_none_or(|status| status.is_good()),
        "viewer 读取 Temperature 的 BrowseName 应成功: {:?}",
        allowed.status()
    );

    disconnect(viewer_client).await;
    disconnect(operator_client).await;
    let _ = server.kill();
    let _ = server.wait();
    Ok(())
}

#[tokio::test]
async fn batch_read_and_write_isolate_node_errors() -> Result<()> {
    let port = free_port()?;
    let endpoint = format!("opc.tcp://127.0.0.1:{port}");
    let config = TempConfig::write(port, &server_config(port, "None", "None", ""), BATCH_POINTS)?;

    let mut server = spawn_server(&config.0)?;
    let client = wait_connectable(&endpoint, &SecuritySettings::default()).await?;
    let ns = resolve_namespace(&client, "urn:dtsp:opcua:lab").await?;
    let temperature = ua::NodeId::string(ns, "Temperature");
    let pressure = ua::NodeId::string(ns, "Pressure");

    // 批量读：两个节点在同一请求内返回。
    let reads = read_values(&client, &[temperature.clone(), pressure.clone()]).await?;
    assert_eq!(reads.len(), 2);
    assert!(
        reads[0]
            .status
            .as_ref()
            .is_none_or(|status| status.is_good())
    );
    assert_eq!(reads[0].value.as_deref(), Some("25.000"));
    assert!(
        reads[1]
            .status
            .as_ref()
            .is_none_or(|status| status.is_good())
    );
    assert_eq!(reads[1].value.as_deref(), Some("1.200"));

    // 批量写：Temperature 成功、Pressure 被拒，两者互不影响。
    let writes = write_values(
        &client,
        &[
            (
                temperature.clone(),
                ua::DataValue::new(ua::Variant::scalar(ua::Double::new(30.0))),
            ),
            (
                pressure.clone(),
                ua::DataValue::new(ua::Variant::scalar(ua::Double::new(1.5))),
            ),
        ],
    )
    .await?;
    assert_eq!(writes.len(), 2);
    assert!(
        writes[0].status.is_good(),
        "Temperature 写入应成功: {:?}",
        writes[0].status
    );
    assert!(
        !writes[1].status.is_good(),
        "Pressure 只读，写入应被拒: {:?}",
        writes[1].status
    );
    assert_eq!(
        read_typed_value(&client, &temperature).await?,
        "30.000",
        "成功的写入应生效"
    );
    assert_eq!(
        read_typed_value(&client, &pressure).await?,
        "1.200",
        "被拒的写入不应改变值"
    );

    disconnect(client).await;
    let _ = server.kill();
    let _ = server.wait();
    Ok(())
}

fn managed_connection(id: &str, port: u16) -> ManagedConnection {
    ManagedConnection {
        id: id.into(),
        endpoint: format!("opc.tcp://127.0.0.1:{port}"),
        namespace_uris: vec!["urn:dtsp:opcua:lab".into()],
        namespace_aliases: Default::default(),
        subscription: SubscriptionOptions::default(),
        reliability: ReliabilitySettings::default(),
        security: SecuritySettings::default(),
        discovery: None,
    }
}

async fn wait_for_event(
    rx: &mut mpsc::UnboundedReceiver<ConnectionEvent>,
    mut matches: impl FnMut(&ConnectionEvent) -> bool,
) -> Result<ConnectionEvent> {
    timeout(WAIT_TIMEOUT, async {
        while let Some(event) = rx.recv().await {
            if matches(&event) {
                return Some(event);
            }
        }
        None
    })
    .await
    .context("等待连接事件超时")?
    .context("连接事件通道已关闭")
}

#[tokio::test]
async fn hierarchical_objects_are_discovered_recursively() -> Result<()> {
    let port = free_port()?;
    let endpoint = format!("opc.tcp://127.0.0.1:{port}");
    let config = TempConfig::write(
        port,
        &server_config(port, "None", "None", ""),
        HIERARCHICAL_POINTS,
    )?;

    let mut server = spawn_server(&config.0)?;
    let client = wait_connectable(&endpoint, &SecuritySettings::default()).await?;
    let ns = resolve_namespace(&client, "urn:dtsp:opcua:lab").await?;

    let discovered = browse_objects(&client, ns).await?;
    let temperature = discovered
        .get("Plant.Line1.Temperature")
        .context("嵌套层级点位未按路径发现")?;
    assert_eq!(temperature, &ua::NodeId::string(ns, "Line1_Temperature"));
    assert_eq!(read_typed_value(&client, temperature).await?, "25.000");

    // 顶层对象下的点位仍按原方式工作。
    let pressure = discovered
        .get("Plant.Pressure")
        .context("顶层点位未按路径发现")?;
    assert_eq!(pressure, &ua::NodeId::string(ns, "Plant_Pressure"));
    assert_eq!(read_typed_value(&client, pressure).await?, "1.200");

    disconnect(client).await;
    let _ = server.kill();
    let _ = server.wait();
    Ok(())
}

#[tokio::test]
async fn multiple_servers_share_point_store() -> Result<()> {
    let port_a = free_port()?;
    let port_b = free_port()?;
    let endpoint_a = format!("opc.tcp://127.0.0.1:{port_a}");
    let endpoint_b = format!("opc.tcp://127.0.0.1:{port_b}");
    let config = TempConfig::write(
        port_a,
        &multi_server_config(&[port_a, port_b]),
        DEFAULT_POINTS,
    )?;

    // 同一个 opcua-server 进程同时提供两个端点。
    let mut server = spawn_server(&config.0)?;
    let client_a = wait_connectable(&endpoint_a, &SecuritySettings::default()).await?;
    let client_b = wait_connectable(&endpoint_b, &SecuritySettings::default()).await?;

    let ns_a = resolve_namespace(&client_a, "urn:dtsp:opcua:lab").await?;
    let ns_b = resolve_namespace(&client_b, "urn:dtsp:opcua:lab").await?;

    // A 写入后，B 应能读到共享 PointStore 中的新值。
    let temperature_a = ua::NodeId::string(ns_a, "Temperature");
    let temperature_b = ua::NodeId::string(ns_b, "Temperature");
    write_typed_value(&client_a, &temperature_a, "30").await?;
    assert_eq!(read_typed_value(&client_b, &temperature_b).await?, "30.000");

    // 反向写入同样共享。
    write_typed_value(&client_b, &temperature_b, "35").await?;
    assert_eq!(read_typed_value(&client_a, &temperature_a).await?, "35.000");

    disconnect(client_b).await;
    disconnect(client_a).await;
    let _ = server.kill();
    let _ = server.wait();
    Ok(())
}

#[tokio::test]
async fn managed_connections_are_independent() -> Result<()> {
    let port_a = free_port()?;
    let port_b = free_port()?;
    let config_a = TempConfig::write(
        port_a,
        &server_config(port_a, "None", "None", ""),
        MANAGED_POINTS,
    )?;
    let config_b = TempConfig::write(
        port_b,
        &server_config(port_b, "None", "None", ""),
        MANAGED_POINTS,
    )?;

    let mut server_a = spawn_server(&config_a.0)?;
    let mut server_b = spawn_server(&config_b.0)?;
    let server_a_id = "conn-a";
    let server_b_id = "conn-b";

    let local = LocalSet::new();
    local
        .run_until(async {
            let (tx, mut rx) = mpsc::unbounded_channel();
            for (id, port) in [(server_a_id, port_a), (server_b_id, port_b)] {
                tokio::task::spawn_local(run_managed_connection(
                    managed_connection(id, port),
                    tx.clone(),
                ));
            }
            drop(tx);

            // 两个连接都建立。
            let mut connected = HashSet::new();
            timeout(WAIT_TIMEOUT, async {
                while connected.len() < 2 {
                    if let Some(ConnectionEvent::Connected { connection_id }) = rx.recv().await {
                        connected.insert(connection_id);
                    }
                }
            })
            .await
            .context("等待两个连接建立超时")?;
            assert_eq!(connected.len(), 2);

            // 两个连接都在推送订阅数据。
            for id in [server_a_id, server_b_id] {
                wait_for_event(&mut rx, |event| {
                    matches!(
                        event,
                        ConnectionEvent::PointUpdate { connection_id, .. }
                            if connection_id == id
                    )
                })
                .await?;
            }

            // 停掉 A：应收到 A 的断线事件。
            server_a.kill().context("停止 server A 失败")?;
            server_a.wait().context("等待 server A 退出失败")?;
            wait_for_event(&mut rx, |event| {
                matches!(
                    event,
                    ConnectionEvent::Disconnected { connection_id, .. }
                        if connection_id == server_a_id
                )
            })
            .await?;

            // 清掉断线后积压的事件，确认 B 仍在持续推送。
            while rx.try_recv().is_ok() {}
            wait_for_event(&mut rx, |event| {
                matches!(
                    event,
                    ConnectionEvent::PointUpdate { connection_id, .. }
                        if connection_id == server_b_id
                )
            })
            .await?;

            Ok::<(), anyhow::Error>(())
        })
        .await?;

    let _ = server_b.kill();
    let _ = server_b.wait();
    Ok(())
}
