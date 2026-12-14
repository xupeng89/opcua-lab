//! 压力/故障/互操作/基础通信测试共用的临时配置与服务端启停工具。
//!
//! 每个测试二进制会各自编译一份，实际只用到其中一部分，因此允许未使用项。

#![allow(dead_code)]

use anyhow::{Context, Result};
use comm_opcua::{
    client::connect_checked,
    security::{SecurityMode, SecurityPolicy, SecuritySettings},
};
use open62541::{AsyncClient, ua};
use std::{
    collections::HashSet,
    net::TcpListener,
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::{
        Mutex, OnceLock,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

pub const PROBE_TIMEOUT: Duration = Duration::from_secs(2);
pub const WAIT_TIMEOUT: Duration = Duration::from_secs(30);

/// 本进程已分发过的端口。
///
/// `free_port` 是「先 bind :0 再释放」，并行测试可能拿到同一个端口；
/// open62541 带 `SO_REUSEPORT`，重端口的两个 Server 会同时监听并把客户端随机分流，
/// 测试就会“全量偶发、单跑通过”。
fn allocated_ports() -> &'static Mutex<HashSet<u16>> {
    static PORTS: OnceLock<Mutex<HashSet<u16>>> = OnceLock::new();
    PORTS.get_or_init(|| Mutex::new(HashSet::new()))
}

pub fn free_port() -> Result<u16> {
    let mut allocated = allocated_ports()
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

/// 每个临时目录带进程内单调序号，不依赖端口，避免并行测试共写同一份配置/SQLite。
fn temp_dir(label: &str) -> PathBuf {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let unique = NEXT.fetch_add(1, Ordering::Relaxed);
    std::env::temp_dir().join(format!(
        "opcua-lab-test-{label}-{}-{unique}",
        std::process::id()
    ))
}

/// 临时配置目录，drop 时清理。
pub struct TempConfig(PathBuf);

impl TempConfig {
    pub fn write(_port: u16, server_toml: &str, points_toml: &str) -> Result<Self> {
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

/// 多命名空间测试配置；`namespace_uris` 第一项是主命名空间。
pub fn server_toml_with_namespaces(port: u16, namespace_uris: &[&str]) -> String {
    let uris = namespace_uris
        .iter()
        .map(|uri| format!("\"{uri}\""))
        .collect::<Vec<_>>()
        .join(", ");
    format!(
        r#"[application]
name = "OPC UA multi-namespace test server"
config_version = 1

[[connections]]
id = "opcua-main"
protocol = "opcua"
role = "server"
enabled = true

[connections.opcua]
endpoint = "opc.tcp://127.0.0.1:{port}"
application_uri = "urn:dtsp:opcua:server"
namespace_uris = [{uris}]
security_policy = "None"
security_mode = "None"
"#
    )
}

pub fn spawn_server(cwd: &Path) -> Result<Child> {
    spawn_server_with_args(cwd, &[])
}

/// 带命令行参数启动服务端（如 `--source static`）。
pub fn spawn_server_with_args(cwd: &Path, args: &[&str]) -> Result<Child> {
    let mut command = Command::new(env!("CARGO_BIN_EXE_opcua-server"));
    command
        .current_dir(cwd)
        .args(args)
        .stdout(Stdio::null())
        .stderr(Stdio::null());

    // 测试进程可能继承了被阻塞的 SIGTERM/SIGINT；exec 会保留信号掩码，
    // 导致服务端收不到 SIGTERM、只能等 10 s 超时后被强杀。启动前清空掩码，
    // 让 graceful shutdown 测试走真实信号路径。
    #[cfg(unix)]
    unsafe {
        use std::os::unix::process::CommandExt as _;
        command.pre_exec(|| {
            let mut set = std::mem::zeroed::<libc::sigset_t>();
            libc::sigemptyset(&mut set);
            libc::pthread_sigmask(libc::SIG_SETMASK, &set, std::ptr::null_mut());
            Ok(())
        });
    }

    command.spawn().context("启动 opcua-server 失败")
}

pub async fn wait_connectable(endpoint: &str) -> Result<AsyncClient> {
    wait_connectable_with(endpoint, &SecuritySettings::default()).await
}

/// 带登录凭据等待 Server 可连接（用于 None 安全策略下的用户名/密码会话）。
pub async fn wait_connectable_with(
    endpoint: &str,
    security: &SecuritySettings,
) -> Result<AsyncClient> {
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

/// 基础通信测试的四个标准点位：三个可写，ValveOpening 只读以验证权限拒绝。
pub const BASIC_POINTS: &str = r#"[[objects]]
id = "Process"
browse_name = "Process"
display_name = "Basic Process"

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
access = "read_write"

[[points]]
id = "FlowRate"
parent = "Process"
browse_name = "FlowRate"
display_name = "FlowRate"
data_type = "double"
initial_value = 100.0
access = "read_write"

[[points]]
id = "ValveOpening"
parent = "Process"
browse_name = "ValveOpening"
display_name = "ValveOpening"
data_type = "double"
initial_value = 50.0
access = "read_only"
"#;

/// 生成自签名证书（DER 证书 + 私钥），用于临时安全服务端与客户端。
pub fn make_certificate(
    dir: &Path,
    name: &str,
    application_uri: &str,
) -> Result<(PathBuf, PathBuf)> {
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

fn secure_server_toml(port: u16, security: &str) -> String {
    format!(
        r#"[application]
name = "OPC UA secure test server"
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
security_policy = "Basic256Sha256"
security_mode = "SignAndEncrypt"
{security}"#
    )
}

/// 安全配置的服务端：自签名证书、Basic256Sha256 + 多用户。
/// 返回服务端配置目录，以及按 users 顺序对应的客户端设置。
pub fn prepare_secure_config(
    port: u16,
    users: &[(&str, &str, &str)],
    points_toml: &str,
) -> Result<(TempConfig, Vec<SecuritySettings>)> {
    prepare_secure_config_inner(port, users, points_toml, false)
}

/// 同上，但额外配置 `security.rejected_dir`（被拒客户端证书落盘），
/// 返回该目录供「落盘 → 列表 → 提升信任」链路测试使用。
pub fn prepare_secure_config_with_rejected(
    port: u16,
    users: &[(&str, &str, &str)],
    points_toml: &str,
) -> Result<(TempConfig, Vec<SecuritySettings>, PathBuf)> {
    let (config, settings) = prepare_secure_config_inner(port, users, points_toml, true)?;
    let rejected = config.dir().join("rejected");
    Ok((config, settings, rejected))
}

fn prepare_secure_config_inner(
    port: u16,
    users: &[(&str, &str, &str)],
    points_toml: &str,
    with_rejected: bool,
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

    std::fs::copy(&server_certificate, trust.join("server.der"))?;
    std::fs::copy(&client_certificate, server_trust.join("client.der"))?;

    let mut security_section = format!(
        "\n[connections.opcua.security]\ncertificate = \"{}\"\nprivate_key = \"{}\"\ntrust_list = \"{}\"\n",
        server_certificate.display(),
        server_key.display(),
        server_trust.display()
    );
    if with_rejected {
        let rejected = dir.join("rejected");
        std::fs::create_dir_all(&rejected)?;
        security_section.push_str(&format!("rejected_dir = \"{}\"\n", rejected.display()));
    }
    for (username, password, role) in users {
        security_section.push_str(&format!(
            "\n[[connections.opcua.security.users]]\nusername = \"{username}\"\npassword = \"{password}\"\nrole = \"{role}\"\n"
        ));
    }
    let server_toml = secure_server_toml(port, &security_section);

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

/// RAII 测试服务端：无论测试成功还是 panic，drop 时都 kill 并 wait 子进程，
/// 临时目录由 [`TempConfig`] 自行清理，避免遗留进程与端口占用。
pub struct TestServer {
    child: Child,
    config: TempConfig,
}

impl TestServer {
    /// 用独立临时端口与临时配置启动真实 opcua-server 二进制，返回 endpoint 与守卫。
    pub fn start(port: u16, points_toml: &str) -> Result<(String, Self)> {
        let config = TempConfig::write(port, &server_toml(port), points_toml)?;
        Self::start_from_config(port, config)
    }

    /// 用多个命名空间启动真实服务端，供 T11 等多 ns 端到端测试复用。
    pub fn start_with_namespaces(
        port: u16,
        points_toml: &str,
        namespace_uris: &[&str],
    ) -> Result<(String, Self)> {
        let config = TempConfig::write(
            port,
            &server_toml_with_namespaces(port, namespace_uris),
            points_toml,
        )?;
        Self::start_from_config(port, config)
    }

    /// 用已生成的临时配置启动，便于复用安全证书/多用户配置。
    pub fn start_from_config(port: u16, config: TempConfig) -> Result<(String, Self)> {
        let child = spawn_server(config.dir())?;
        Ok((
            format!("opc.tcp://127.0.0.1:{port}"),
            Self { child, config },
        ))
    }

    /// 服务端进程状态：None 表示仍在正常运行。
    pub fn try_wait(&mut self) -> Result<Option<std::process::ExitStatus>> {
        Ok(self.child.try_wait()?)
    }

    /// 主动停机并等待端口释放；Drop 时再次 kill 对已退出进程无副作用。
    pub fn stop(&mut self) -> Result<()> {
        if self.child.try_wait()?.is_some() {
            return Ok(());
        }
        self.child.kill().context("停止 opcua-server 失败")?;
        self.child.wait().context("等待 opcua-server 退出失败")?;
        Ok(())
    }

    /// 发送 SIGTERM，让服务端走正常收尾流程（HistoryWriter 会排空队列并落盘）。
    #[cfg(unix)]
    pub fn stop_gracefully(&mut self) -> Result<()> {
        if self.child.try_wait()?.is_some() {
            return Ok(());
        }
        let pid = self.child.id().to_string();
        let sent = Command::new("kill")
            .args(["-TERM", &pid])
            .status()
            .map(|status| status.success())
            .unwrap_or(false);
        if !sent {
            return self.stop();
        }

        let deadline = Instant::now() + Duration::from_secs(10);
        while Instant::now() < deadline {
            if self.child.try_wait()?.is_some() {
                return Ok(());
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        self.stop()
    }

    /// 非 Unix 平台没有 SIGTERM，退化为强制停止。
    #[cfg(not(unix))]
    pub fn stop_gracefully(&mut self) -> Result<()> {
        self.stop()
    }

    /// 用同一份临时配置在原端口重新拉起进程，模拟 Server 崩溃后恢复。
    pub fn restart(&mut self) -> Result<()> {
        self.stop()?;
        self.child = spawn_server(self.config.dir())?;
        Ok(())
    }
}

impl Drop for TestServer {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// 断开客户端连接，超时保护避免异常会话让测试挂起。
pub async fn disconnect(client: AsyncClient) {
    let _ = tokio::time::timeout(Duration::from_secs(5), client.disconnect()).await;
}

/// 迷你 LDS：用 `open62541-sys` 裸 API 起一台 `applicationType = DiscoveryServer`
/// 的真实 OPC UA Server（None 安全策略、匿名）。只有 DiscoveryServer 才接受
/// RegisterServer（open62541 对普通 Server 直接回 BadServiceUnsupported），
/// 因此 LDS 端到端测试用它做注册目标，而不是普通 TestServer。
pub struct MiniLds {
    stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
    worker: Option<std::thread::JoinHandle<()>>,
    pub endpoint: String,
}

/// 裸指针跨线程搬运：UA_Server 只被 worker 线程 iterate，Drop 在 join 后清理。
struct ServerPtr(*mut open62541_sys::UA_Server);
unsafe impl Send for ServerPtr {}

impl MiniLds {
    pub const SERVER_URI: &'static str = "urn:dtsp:opcua:mini-lds";

    pub fn start(port: u16) -> Result<Self> {
        use open62541_sys as sys;
        use std::sync::{
            Arc,
            atomic::{AtomicBool, Ordering},
        };

        let stop = Arc::new(AtomicBool::new(false));
        let worker_stop = Arc::clone(&stop);

        // 创建与 startup 在调用线程完成，确保端口就绪后才返回。
        let server = unsafe {
            let server = sys::UA_Server_new();
            anyhow::ensure!(!server.is_null(), "UA_Server_new 返回空指针");
            let config = sys::UA_Server_getConfig(server);
            let status = sys::UA_ServerConfig_setMinimal(config, port, std::ptr::null());
            if status != sys::UA_STATUSCODE_GOOD {
                sys::UA_Server_delete(server);
                anyhow::bail!("初始化迷你 LDS 配置失败: {status:#x}");
            }
            let description = &mut (*config).applicationDescription;
            description.applicationType =
                sys::UA_ApplicationType::UA_APPLICATIONTYPE_DISCOVERYSERVER;
            sys::UA_String_clear(&mut description.applicationUri);
            let uri = std::ffi::CString::new(Self::SERVER_URI)?;
            description.applicationUri = sys::UA_String_fromChars(uri.as_ptr());

            let status = sys::UA_Server_run_startup(server);
            if status != sys::UA_STATUSCODE_GOOD {
                sys::UA_Server_delete(server);
                anyhow::bail!("迷你 LDS startup 失败: {status:#x}");
            }
            ServerPtr(server)
        };

        let worker = std::thread::spawn(move || {
            // 先整体搬进闭包再解构：直接解构会让闭包按字段捕获裸指针，绕过 Send 包装。
            let server = server;
            let ServerPtr(server) = server;
            while !worker_stop.load(Ordering::Relaxed) {
                unsafe { sys::UA_Server_run_iterate(server, false) };
                std::thread::sleep(Duration::from_millis(10));
            }
            unsafe {
                sys::UA_Server_run_shutdown(server);
                sys::UA_Server_delete(server);
            }
        });

        Ok(Self {
            stop,
            worker: Some(worker),
            endpoint: format!("opc.tcp://127.0.0.1:{port}"),
        })
    }
}

impl Drop for MiniLds {
    fn drop(&mut self) {
        self.stop.store(true, std::sync::atomic::Ordering::Relaxed);
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}
