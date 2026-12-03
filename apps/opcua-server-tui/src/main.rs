mod portcheck;

use anyhow::{Context, Result};
use comm_config::{OpcuaConfig, OpcuaRole, load_config};
use comm_opcua::{
    client_api::{EventOptions, SubscriptionOptions},
    managed::{ConnectionEvent, ManagedConnection, run_managed_connection},
    reliability::ReliabilitySettings,
    security::{ADMIN_ROLE, SecuritySettings},
};
use comm_tui::{
    input::spawn_keyboard,
    runtime::{is_noisy_server_log, run},
    state::{App, BrowseRoot, ServerSummary, parse_browse_root},
    terminal::TerminalGuard,
};
use std::{
    io::{BufRead, BufReader, Read},
    process::{Child, Command, Stdio},
    sync::Mutex,
    thread,
    time::{Duration, Instant},
};
use tokio::{sync::mpsc, task::LocalSet};
struct ServerProcess {
    child: Child,
    /// 保持日志 channel 存活：读取线程结束后 recv 会挂起而不是立即返回 None。
    _log_tx: mpsc::UnboundedSender<String>,
}
impl Drop for ServerProcess {
    fn drop(&mut self) {
        // 先礼：发 SIGTERM 让 server 自己收尾（关监听、注销 mDNS/LDS 注册）。
        // 后兵：窗口内没退就 SIGKILL。只 kill 了事正是孤儿进程占端口的成因。
        if request_graceful_shutdown(&mut self.child) {
            return;
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// 给子进程发 SIGTERM 并最多等 2 秒；返回 true 表示已正常退出。
#[cfg(unix)]
fn request_graceful_shutdown(child: &mut Child) -> bool {
    // Safety: 只按 PID 投递信号，不触碰内存；PID 来自仍在生命周期内的 Child。
    unsafe { libc::kill(child.id() as libc::pid_t, libc::SIGTERM) };
    let deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < deadline {
        match child.try_wait() {
            Ok(Some(_)) => return true,
            Ok(None) => thread::sleep(Duration::from_millis(100)),
            Err(_) => return false,
        }
    }
    false
}

/// Windows 没有 SIGTERM 语义，直接交给 kill。
#[cfg(not(unix))]
fn request_graceful_shutdown(_child: &mut Child) -> bool {
    false
}

fn forward_server_logs<R: Read + Send + 'static>(reader: R, tx: mpsc::UnboundedSender<String>) {
    thread::spawn(move || {
        for line in BufReader::new(reader).lines() {
            let Ok(line) = line else { break };
            if !is_noisy_server_log(&line) && tx.send(line).is_err() {
                break;
            }
        }
    });
}

fn launch_server(
    source_args: &[String],
) -> Result<(ServerProcess, mpsc::UnboundedReceiver<String>)> {
    // Prefer the compiled binary; avoids launching Cargo from inside a Cargo-run binary.
    let exe = std::env::current_exe()?;
    // Windows 的可执行文件必须带 .exe；其他平台保持无后缀。
    let server_binary = if cfg!(windows) {
        "opcua-server.exe"
    } else {
        "opcua-server"
    };
    let path = exe
        .parent()
        .context("No executable directory")?
        .join(server_binary);
    let mut child = Command::new(&path)
        .args(source_args)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .with_context(|| {
            format!(
                "请先执行 cargo build -p opcua-server；启动失败: {}",
                path.display()
            )
        })?;

    let stdout = child.stdout.take().context("读取 Server stdout 失败")?;
    let stderr = child.stderr.take().context("读取 Server stderr 失败")?;
    let (log_tx, log_rx) = mpsc::unbounded_channel();
    forward_server_logs(stdout, log_tx.clone());
    forward_server_logs(stderr, log_tx.clone());

    Ok((
        ServerProcess {
            child,
            _log_tx: log_tx,
        },
        log_rx,
    ))
}
/// 解析 `--server <id>` / `--server=<id>`、`--root <取值>` 与 `--source <simulation|static>`。
/// `--server` 只决定监控目标；`--source` 原样透传给 opcua-server 子进程；
/// `--root` 决定节点树的浏览根（默认 objects，可设 views 或某个 View 节点）。
fn parse_args() -> Result<(Option<String>, Option<BrowseRoot>, Vec<String>)> {
    let mut server_id = None;
    let mut root = None;
    let mut source_args = Vec::new();
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        if let Some(id) = arg.strip_prefix("--server=") {
            server_id = Some(id.to_owned());
            continue;
        }
        if let Some(value) = arg.strip_prefix("--root=") {
            root = Some(parse_browse_root(value).map_err(anyhow::Error::msg)?);
            continue;
        }
        match arg.as_str() {
            "--server" => {
                server_id = Some(args.next().context("--server 缺少连接 ID")?);
            }
            "--root" => {
                let value = args.next().context("--root 缺选取值")?;
                root = Some(parse_browse_root(&value).map_err(anyhow::Error::msg)?);
            }
            "--source" => {
                let kind = args
                    .next()
                    .context("--source 缺少取值（simulation|static）")?;
                source_args = vec!["--source".to_owned(), kind];
            }
            other => anyhow::bail!(
                "未知参数: {other}（可用: --server <id> / --root <objects|views|i=<n>|s=<名称>> / --source <simulation|static>）"
            ),
        }
    }
    Ok((server_id, root, source_args))
}

/// 监控客户端复用服务端配置：多用户模式下取 admin（优先）或第一个用户登录，
/// 否则没有用户名密码会导致监控连接一直重连。
fn monitor_security(opcua: &OpcuaConfig) -> Result<SecuritySettings> {
    let mut security = SecuritySettings::from_config(opcua)?;
    let credentials = security
        .users
        .iter()
        .find(|user| user.role == ADMIN_ROLE)
        .or_else(|| security.users.first())
        .map(|user| (user.username.clone(), user.password.clone()));

    if security.username.is_none()
        && let Some((username, password)) = credentials
    {
        security.username = Some(username);
        security.password = Some(password);
    }

    Ok(security)
}

/// 把其他 Server 的连接事件写回共享汇总状态。
fn apply_peer_event(summaries: &Mutex<Vec<ServerSummary>>, event: ConnectionEvent) {
    let Ok(mut summaries) = summaries.lock() else {
        return;
    };

    match event {
        ConnectionEvent::Connected { connection_id } => {
            if let Some(summary) = summaries
                .iter_mut()
                .find(|summary| summary.id == connection_id)
            {
                summary.connected = true;
                summary.status = "Connected".into();
            }
        }
        ConnectionEvent::Sessions {
            connection_id,
            count,
        } => {
            if let Some(summary) = summaries
                .iter_mut()
                .find(|summary| summary.id == connection_id)
            {
                summary.connected = true;
                summary.sessions = Some(count);
                summary.status = "Connected".into();
            }
        }
        ConnectionEvent::Disconnected {
            connection_id,
            reason,
            retry_in,
        } => {
            if let Some(summary) = summaries
                .iter_mut()
                .find(|summary| summary.id == connection_id)
            {
                summary.connected = false;
                summary.sessions = None;
                summary.status = format!("Disconnected: {reason} (retry in {retry_in:?})");
            }
        }
        ConnectionEvent::Recovering { connection_id } => {
            if let Some(summary) = summaries
                .iter_mut()
                .find(|summary| summary.id == connection_id)
            {
                summary.connected = false;
                summary.sessions = None;
                summary.status = "Recovering…".into();
            }
        }
        ConnectionEvent::PointUpdate { .. } => {}
    }
}

fn main() -> Result<()> {
    // 监控连接目标与 Server 配置同源，避免两处常量漂移。
    let config = load_config("config/server.toml")?;
    let (requested, browse_root, source_args) = parse_args()?;
    let (connection_id, opcua) = match requested.as_deref() {
        Some(id) => (
            id,
            config
                .enabled_opcua_by_id(OpcuaRole::Server, id)
                .with_context(|| format!("未找到启用的 OPC UA Server 连接: {id}"))?,
        ),
        None => config
            .enabled_opcua_connections(OpcuaRole::Server)
            .next()
            .context("未找到启用的 OPC UA Server 配置")?,
    };
    let security = monitor_security(opcua)?;

    // 其他启用的 Server 由监控客户端连接，仅用于汇总状态；
    // 选中实例的实时状态仍由主监控连接展示。
    let mut peer_connections = Vec::new();
    let mut summaries = Vec::new();
    for (peer_id, peer_opcua) in config.enabled_opcua_connections(OpcuaRole::Server) {
        if peer_id == connection_id {
            continue;
        }
        peer_connections.push(ManagedConnection {
            id: peer_id.to_owned(),
            endpoint: peer_opcua.endpoint.clone(),
            namespace_uri: peer_opcua.namespace_uri.clone(),
            subscription: SubscriptionOptions::default(),
            reliability: ReliabilitySettings::default(),
            security: monitor_security(peer_opcua)?,
            // 监控连接的目标是本进程的 Server，无需端点发现。
            discovery: None,
        });
        summaries.push(ServerSummary {
            id: peer_id.to_owned(),
            endpoint: peer_opcua.endpoint.clone(),
            connected: false,
            sessions: None,
            status: "Connecting".into(),
        });
    }

    // 端口被别人占着的话，子进程会在绑定阶段直接退出；提前给出可执行的说明，
    // 省掉「Server process exited → 自己 lsof」这一圈。
    portcheck::ensure_ports_free(&config)?;

    let (mut server, mut server_logs) = launch_server(&source_args)?;
    let mut terminal = TerminalGuard::new()?;
    let (tx, mut keys) = mpsc::unbounded_channel();
    spawn_keyboard(tx);
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let local = LocalSet::new();
    let mut app = App::new();
    // 绿色只在出现外部客户端时显示；仅自身监控连接时为黄色。
    app.server_monitor = true;
    if let Some(root) = browse_root {
        app.log(format!("Browse root: {}", root.label()));
        app.browse_root = root;
    }
    if let Ok(mut peers) = app.peer_servers.lock() {
        *peers = summaries;
    }
    app.log("Server process started; OPC UA monitor uses a local client connection");
    app.log("Session counts exclude this TUI's own monitor connection");
    app.log(format!(
        "Monitoring Server connection {connection_id} ({}); --server <id> selects another",
        opcua.endpoint
    ));
    if !peer_connections.is_empty() {
        app.log(format!(
            "Also monitoring {} peer Server connection(s)",
            peer_connections.len()
        ));
    }

    let peer_servers = app.peer_servers.clone();
    let role = format!("OPC UA SERVER MONITOR [{connection_id}]");
    local.block_on(&runtime, async move {
        let (peer_tx, mut peer_events) = mpsc::unbounded_channel();
        for connection in peer_connections {
            tokio::task::spawn_local(run_managed_connection(connection, peer_tx.clone()));
        }
        drop(peer_tx);
        tokio::task::spawn_local(async move {
            while let Some(event) = peer_events.recv().await {
                apply_peer_event(&peer_servers, event);
            }
        });

        tokio::select! {
            result = run(&opcua.endpoint,&opcua.namespace_uri,&role,&mut app,&mut keys,&mut terminal, SubscriptionOptions::default(), EventOptions::default(), ReliabilitySettings::default(), Some(&mut server_logs), security, opcua.discovery.clone(), None, None, None) => result,
            _ = async { loop { tokio::time::sleep(Duration::from_secs(1)).await; if let Ok(Some(status))=server.child.try_wait() { return status; } } } => Err(anyhow::anyhow!("Server process exited; 若提示端口被占用，先用 lsof 找到旧实例并停止")),
        }
    })
}
