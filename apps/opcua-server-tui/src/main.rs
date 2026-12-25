mod portcheck;
mod precheck_ui;
mod security_panel;

use anyhow::{Context, Result};
use comm_config::{
    DEFAULT_STARTUP_CONFIG, OpcuaConfig, OpcuaRole, TuiConfig, load_config, load_startup_config,
    resolve_startup_paths,
};
use comm_opcua::{
    client::{EventOptions, SubscriptionOptions},
    managed::{ConnectionEvent, ManagedConnection, run_managed_connection},
    reliability::ReliabilitySettings,
    security::{ADMIN_ROLE, CertificateInfo, SecuritySettings},
};
use comm_tui::{
    input::spawn_keyboard,
    runtime::{SessionUi, is_noisy_server_log, run},
    state::{
        App, BrowseMode, BrowseRoot, LdsServiceSummary, ServerPage, ServerSummary,
        parse_browse_root,
    },
    terminal::TerminalGuard,
    view,
};
use crossterm::event::KeyCode;
use ratatui::Frame;
use std::{
    collections::VecDeque,
    io::{BufRead, BufReader, Read},
    net::IpAddr,
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::Duration,
};
use tokio::{sync::mpsc, task::LocalSet};
struct ServerProcess {
    child: Child,
    /// 保持日志 channel 存活：读取线程结束后 recv 会挂起而不是立即返回 None。
    _log_tx: mpsc::UnboundedSender<String>,
}

struct LaunchedServer {
    process: ServerProcess,
    log_rx: mpsc::UnboundedReceiver<String>,
    recent_logs: Arc<Mutex<VecDeque<String>>>,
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
    use std::time::Instant;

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

const SERVER_LOG_TAIL_LINES: usize = 8;

fn record_recent_log(recent: &Arc<Mutex<VecDeque<String>>>, line: &str) {
    let mut tail = recent.lock().unwrap_or_else(|error| error.into_inner());
    if tail.len() == SERVER_LOG_TAIL_LINES {
        tail.pop_front();
    }
    tail.push_back(line.to_owned());
}

fn forward_server_logs<R: Read + Send + 'static>(
    reader: R,
    tx: mpsc::UnboundedSender<String>,
    recent: Arc<Mutex<VecDeque<String>>>,
) {
    thread::spawn(move || {
        for line in BufReader::new(reader).lines() {
            let Ok(line) = line else { break };
            if is_noisy_server_log(&line) {
                continue;
            }
            record_recent_log(&recent, &line);
            if tx.send(line).is_err() {
                break;
            }
        }
    });
}

/// 安全页叠加在 comm-tui 的普通帧之上；面板关闭时渲染结果与原来一致。
struct SecurityUi<'a> {
    terminal: &'a mut TerminalGuard,
    panel: Arc<Mutex<security_panel::SecurityPanel>>,
    /// comm-tui 正在输入文本（输入框/Point page）时置位，避免 `S` 等字符误触安全页热键。
    capture_keys: Arc<AtomicBool>,
}

impl SessionUi for SecurityUi<'_> {
    fn draw(&mut self, app: &App, endpoint: &str, role: &str) -> Result<()> {
        self.capture_keys.store(
            app.point_page.open || app.input.is_some(),
            Ordering::Relaxed,
        );
        let panel = self
            .panel
            .lock()
            .map_err(|error| anyhow::anyhow!("{error}"))?;
        self.terminal.draw(|frame: &mut Frame<'_>| {
            view::draw(frame, app, endpoint, role);
            panel.draw(frame);
        })
    }
}

fn launch_server(
    source_args: &[String],
    config_path: &Path,
    points_path: &Path,
) -> Result<LaunchedServer> {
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
    let mut command = Command::new(&path);
    command
        .arg("--config")
        .arg(config_path)
        .arg("--points")
        .arg(points_path)
        .args(source_args);
    let mut child = command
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
    let recent = Arc::new(Mutex::new(VecDeque::with_capacity(SERVER_LOG_TAIL_LINES)));
    forward_server_logs(stdout, log_tx.clone(), Arc::clone(&recent));
    forward_server_logs(stderr, log_tx.clone(), Arc::clone(&recent));

    Ok(LaunchedServer {
        process: ServerProcess {
            child,
            _log_tx: log_tx,
        },
        log_rx,
        recent_logs: recent,
    })
}
/// Server TUI 的启动参数：监控目标、浏览根、数据源，以及可切换的配置/点表。
struct Args {
    requested: Option<String>,
    browse_root: Option<BrowseRoot>,
    source_args: Vec<String>,
    profile: Option<String>,
    config: Option<PathBuf>,
    points: Option<PathBuf>,
}

/// 解析 `--server <id>`、`--root <取值>`、`--source <...>`、`--profile <name>`、
/// `--config <path>`、`--points <path>`。
/// `--server` 只决定监控目标；配置解析结果和 `--source` 原样透传给 opcua-server 子进程。
fn parse_args() -> Result<Args> {
    parse_args_from(std::env::args().skip(1))
}

fn parse_args_from(args: impl Iterator<Item = String>) -> Result<Args> {
    let mut requested = None;
    let mut browse_root = None;
    let mut source_args = Vec::new();
    let mut profile = None;
    let mut config = None;
    let mut points = None;
    let mut args = args;
    while let Some(arg) = args.next() {
        if let Some(id) = arg.strip_prefix("--server=") {
            requested = Some(id.to_owned());
            continue;
        }
        if let Some(value) = arg.strip_prefix("--root=") {
            browse_root = Some(parse_browse_root(value).map_err(anyhow::Error::msg)?);
            continue;
        }
        if let Some(value) = arg.strip_prefix("--profile=") {
            profile = Some(value.to_owned());
            continue;
        }
        if let Some(value) = arg.strip_prefix("--config=") {
            config = Some(PathBuf::from(value));
            continue;
        }
        if let Some(value) = arg.strip_prefix("--points=") {
            points = Some(PathBuf::from(value));
            continue;
        }
        match arg.as_str() {
            "--server" => {
                requested = Some(args.next().context("--server 缺少连接 ID")?);
            }
            "--root" => {
                let value = args.next().context("--root 缺选取值")?;
                browse_root = Some(parse_browse_root(&value).map_err(anyhow::Error::msg)?);
            }
            "--source" => {
                let kind = args
                    .next()
                    .context("--source 缺少取值（simulation|static|modbus|dtsp）")?;
                source_args = vec!["--source".to_owned(), kind];
            }
            "--profile" => {
                profile = Some(args.next().context("--profile 缺少配置档名")?);
            }
            "--config" => {
                config = Some(PathBuf::from(
                    args.next().context("--config 缺少配置文件路径")?,
                ));
            }
            "--points" => {
                points = Some(PathBuf::from(
                    args.next().context("--points 缺少点表文件路径")?,
                ));
            }
            other => anyhow::bail!(
                "未知参数: {other}（可用: --server <id> / --root <objects|views|i=<n>|s=<名称>> / \
                 --source <simulation|static|modbus|dtsp> / --profile secure_8840|secure_8841|no_security / \
                 --config <server.toml> / --points <points.toml>）"
            ),
        }
    }
    Ok(Args {
        requested,
        browse_root,
        source_args,
        profile,
        config,
        points,
    })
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

/// Server TUI 本机监控连接用的 endpoint。
///
/// 配置里的 endpoint 是监听地址（如 `opc.tcp://0.0.0.0:8840`），而带用户名认证的安全连接
/// 会拿 endpoint URL 的主机名校验服务端证书 SAN；开发用服务端证书按 CTT 要求不含
/// `localhost` / `127.0.0.1` / `0.0.0.0`，只有局域网 IP 与 Application URI，直接用监听
/// 通配地址去连会一直“Reconnecting”。通配主机在这里换成服务端证书 SAN 里本机可用的地址。
fn monitor_endpoint(opcua: &OpcuaConfig) -> String {
    let endpoint = opcua.endpoint.trim();
    if !endpoint_host(endpoint).is_some_and(is_wildcard_host) {
        return endpoint.to_owned();
    }
    let host = monitor_host_from_cert(opcua).unwrap_or_else(|| "127.0.0.1".to_owned());
    replace_endpoint_host(endpoint, &host)
}

/// endpoint 的主机部分（去掉 scheme、端口、路径与 IPv6 方括号）。
fn endpoint_host(endpoint: &str) -> Option<&str> {
    let rest = endpoint.split_once("://")?.1;
    let authority = rest.split('/').next().unwrap_or(rest);
    if let Some(stripped) = authority.strip_prefix('[') {
        Some(stripped.split(']').next().unwrap_or(stripped))
    } else {
        Some(authority.split(':').next().unwrap_or(authority))
    }
}

fn is_wildcard_host(host: &str) -> bool {
    matches!(host, "0.0.0.0" | "::" | "[::]")
}

/// 替换 endpoint 的主机部分，保留 scheme、端口与路径。
fn replace_endpoint_host(endpoint: &str, host: &str) -> String {
    let Some((scheme, rest)) = endpoint.split_once("://") else {
        return endpoint.to_owned();
    };
    let (authority, path) = match rest.find('/') {
        Some(index) => rest.split_at(index),
        None => (rest, ""),
    };
    let port_suffix = if let Some(stripped) = authority.strip_prefix('[') {
        stripped
            .find(']')
            .map(|index| &stripped[index + 1..])
            .unwrap_or("")
    } else {
        authority
            .find(':')
            .map(|index| &authority[index..])
            .unwrap_or("")
    };
    let host = if host.contains(':') && !host.starts_with('[') {
        format!("[{host}]")
    } else {
        host.to_owned()
    };
    format!("{scheme}://{host}{port_suffix}{path}")
}

/// 从服务端证书 SAN 里选本机监控连接的主机：优先本机当前 IPv4，其次回环，再退到首个条目。
fn monitor_host_from_cert(opcua: &OpcuaConfig) -> Option<String> {
    if opcua.security_policy.eq_ignore_ascii_case("none") {
        return None;
    }
    let path = opcua.security.as_ref()?.certificate.as_deref()?;
    let bytes = std::fs::read(path).ok()?;
    let info = comm_opcua::security::inspect(&bytes).ok()?;
    let local = comm_opcua::client::local_ipv4().map(IpAddr::V4);
    select_monitor_host(&info, local)
}

fn select_monitor_host(info: &CertificateInfo, local: Option<IpAddr>) -> Option<String> {
    if let Some(local) = local
        && info.ip_addresses.contains(&local)
    {
        return Some(local.to_string());
    }
    if info
        .ip_addresses
        .contains(&IpAddr::V4(std::net::Ipv4Addr::LOCALHOST))
    {
        return Some("127.0.0.1".to_owned());
    }
    if let Some(ip) = info.ip_addresses.iter().find(|ip| !ip.is_unspecified()) {
        return Some(ip.to_string());
    }
    if info
        .dns_names
        .iter()
        .any(|name| name.eq_ignore_ascii_case("localhost"))
    {
        return Some("localhost".to_owned());
    }
    info.dns_names.first().cloned()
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

/// 读取 TUI 展示设置：显式 `--config` + `--points` 成对给出时不读 `active.toml`，
/// 与 `resolve_startup_paths` 的约定保持一致，避免损坏的启动入口阻断显式启动。
fn load_tui_config(
    startup_path: &Path,
    config_explicit: bool,
    points_explicit: bool,
) -> Result<TuiConfig> {
    if (config_explicit && points_explicit) || !startup_path.exists() {
        return Ok(TuiConfig::default());
    }
    Ok(load_startup_config(startup_path)?.tui)
}

fn main() -> Result<()> {
    // 监控连接目标与 Server 配置同源，避免两处常量漂移。
    let Args {
        requested,
        browse_root,
        source_args,
        profile,
        config,
        points,
    } = parse_args()?;
    let startup_path = Path::new(DEFAULT_STARTUP_CONFIG);
    let tui_config = load_tui_config(startup_path, config.is_some(), points.is_some())?;
    let startup = resolve_startup_paths(
        startup_path,
        profile.as_deref(),
        config.as_deref(),
        points.as_deref(),
    )?;
    let config_path = startup.server;
    let points_path = startup.points;
    let mut config = load_config(&config_path)?;
    let connection_id = match requested.as_deref() {
        Some(id) => {
            config
                .enabled_opcua_by_id(OpcuaRole::Server, id)
                .with_context(|| format!("未找到启用的 OPC UA Server 连接: {id}"))?;
            id.to_owned()
        }
        None => config
            .enabled_opcua_connections(OpcuaRole::Server)
            .next()
            .context("未找到启用的 OPC UA Server 配置")?
            .0
            .to_owned(),
    };

    // async-opcua 0.20.1 没有内嵌 LDS Server，配置开启时在进入 TUI / 拉起子进程前就明确报错。
    portcheck::ensure_supported_lds(&config)?;

    // 安全预检在拉起子进程之前；致命问题时停在预检页，按 i 才写盘初始化。
    let mut terminal = TerminalGuard::new()?;
    match precheck_ui::run_precheck(&mut terminal, &config_path, &connection_id, &mut config)? {
        precheck_ui::PrecheckAction::Quit => return Ok(()),
        precheck_ui::PrecheckAction::Continue => {}
    }
    let config = load_config(&config_path)?;
    let opcua = config
        .enabled_opcua_by_id(OpcuaRole::Server, &connection_id)
        .with_context(|| format!("未找到启用的 OPC UA Server 连接: {connection_id}"))?;
    let security_lines =
        comm_opcua::security::ServerSecurityPrecheck::new(&connection_id, opcua).lines();
    let endpoint = opcua.endpoint.clone();
    let connect_endpoint = monitor_endpoint(opcua);
    let application_uri = opcua.application_uri.clone();
    let namespace_uris = opcua.namespace_uris.clone();
    let namespace_aliases = opcua.namespace_aliases.clone();
    let discovery = opcua.discovery.clone();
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
            endpoint: monitor_endpoint(peer_opcua),
            namespace_uris: peer_opcua.namespace_uris.clone(),
            namespace_aliases: peer_opcua.namespace_aliases.clone(),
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

    let LaunchedServer {
        process: mut server,
        log_rx: mut server_logs,
        recent_logs: server_recent_logs,
    } = launch_server(&source_args, &config_path, &points_path)?;
    // 键盘先经过安全页：面板打开时方向键/t/y 等不会误触普通 TUI 操作。
    let (raw_tx, raw_rx) = mpsc::unbounded_channel();
    spawn_keyboard(raw_tx);
    let (keys_tx, keys_rx) = mpsc::unbounded_channel();
    let panel = Arc::new(Mutex::new(security_panel::SecurityPanel::new(
        &config_path,
        &connection_id,
        &endpoint,
        &application_uri,
        &security,
    )));
    let capture_keys = Arc::new(AtomicBool::new(false));
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let local = LocalSet::new();
    let mut app = App::new();
    // 日志面板保留条数来自 active.toml 的 [tui].log_lines，默认 20。
    app.set_log_capacity(tui_config.log_lines);
    // 绿色只在出现外部客户端时显示；仅自身监控连接时为黄色。
    app.server_monitor = true;
    app.server_id = Some(connection_id.to_owned());
    // 首页只读配置摘要：启动快照，运行期不可编辑（改配置走文件；历史/纯 DTSP 映射自动热更新，其余需重启）。
    let source_label = source_args
        .last()
        .map(String::as_str)
        .unwrap_or("simulation");
    let security_label = if opcua.security_policy == "none" {
        "None (no encryption)".to_owned()
    } else {
        format!("{} / {}", opcua.security_policy, opcua.security_mode)
    };
    let user_label = opcua
        .security
        .as_ref()
        .and_then(|sec| sec.username.clone())
        .map(|name| format!("username ({name})"))
        .unwrap_or_else(|| "anonymous".to_owned());
    let cert_label = opcua
        .security
        .as_ref()
        .and_then(|sec| sec.certificate.clone())
        .unwrap_or_else(|| "(auto-created)".to_owned());
    // 内置 LDS 与 opcua-server 启动逻辑同源：任一启用的 Server 连接打开 lds_server 即展示。
    let builtin_lds = config
        .enabled_opcua_connections(OpcuaRole::Server)
        .filter_map(|(_, opcua)| opcua.lds_server.as_ref())
        .find(|lds| lds.enabled)
        .map(|lds| {
            (
                format!("opc.tcp://127.0.0.1:{}", lds.port()),
                lds.cleanup_timeout_secs(),
            )
        });
    let mut server_config = vec![
        (
            "Profile".into(),
            profile.clone().unwrap_or_else(|| "default".into()),
        ),
        ("Connection".into(), connection_id.clone()),
        ("Config".into(), config_path.display().to_string()),
        ("Points".into(), points_path.display().to_string()),
        ("Source".into(), source_label.to_owned()),
        ("Security".into(), security_label),
        ("User auth".into(), user_label),
        ("Certificate".into(), cert_label),
    ];
    if let Some((lds_endpoint, ttl)) = &builtin_lds {
        server_config.push((
            "LDS".into(),
            format!("built-in · {lds_endpoint} · TTL {ttl}s"),
        ));
    }
    app.server_config = server_config;
    if let Some((lds_endpoint, _)) = &builtin_lds {
        app.lds_server_endpoint = Some(lds_endpoint.clone());
    }
    // 默认停在 F1 Overview 首页：连接摘要 + 只读配置 + 实例 + 大幅日志；
    // F2 组服务端 View，F3 切 View 看实时数据。
    app.set_server_page(ServerPage::Overview);
    if let Some(root) = browse_root {
        app.log(format!("Browse root: {}", root.label()));
        app.browse_mode = match &root {
            BrowseRoot::Standard(87) | BrowseRoot::Local(_) => BrowseMode::Views,
            _ => BrowseMode::Objects,
        };
        app.browse_root = root;
    }
    if let Ok(mut peers) = app.peer_servers.lock() {
        *peers = summaries;
    }
    app.attach_points_config(points_path.clone());
    if app.points_config.is_some() {
        app.log(format!(
            "Point page: i inspects/edits {} (marked * fields write back)",
            points_path.display()
        ));
    }
    app.log("Server process started; OPC UA monitor uses a local client connection");
    app.log("Session counts exclude this TUI's own monitor connection");
    app.log(format!(
        "Monitoring Server connection {connection_id} ({connect_endpoint}); --server <id> selects another"
    ));
    app.log("Security page: S opens certificate / rejected list");
    for line in &security_lines {
        app.log(format!("[Security] {line}"));
    }
    if !peer_connections.is_empty() {
        app.log(format!(
            "Also monitoring {} peer Server connection(s)",
            peer_connections.len()
        ));
    }
    if let Some((lds_endpoint, ttl)) = &builtin_lds {
        app.log(format!(
            "Built-in LDS enabled: {lds_endpoint} (TTL {ttl}s); services shown on F1"
        ));
    }

    let peer_servers = app.peer_servers.clone();
    let role = format!("OPC UA SERVER MONITOR [{connection_id}]");
    local.block_on(&runtime, async move {
        let panel_for_keys = Arc::clone(&panel);
        let capture_for_keys = Arc::clone(&capture_keys);
        let mut keys_rx = keys_rx;
        tokio::spawn(async move {
            let mut raw_rx = raw_rx;
            // 输入框开启时 S 是普通字符，不能把它当成安全页开关。
            let mut typing = false;
            while let Some(key) = raw_rx.recv().await {
                let code = key.code;
                // 切页（F1/F2/F3）复位输入启发式，避免首页残留 typing 态挡住 S 安全页。
                if matches!(code, KeyCode::F(1) | KeyCode::F(2) | KeyCode::F(3)) {
                    typing = false;
                }
                let panel_open = panel_for_keys.lock().is_ok_and(|panel| panel.is_open());
                let consumed = if panel_open {
                    panel_for_keys
                        .lock()
                        .map(|mut panel| panel.handle_key(key))
                        .unwrap_or(false)
                } else if capture_for_keys.load(Ordering::Relaxed) {
                    // comm-tui 正在输入（输入框或 Point page）：所有键原样交给普通 TUI。
                    false
                } else if typing {
                    if matches!(code, KeyCode::Enter | KeyCode::Esc) {
                        typing = false;
                    }
                    false
                } else {
                    let result = panel_for_keys
                        .lock()
                        .map(|mut panel| panel.handle_key(key))
                        .unwrap_or(false);
                    if !result && !panel_for_keys.lock().is_ok_and(|panel| panel.is_open()) {
                        typing = matches!(code, KeyCode::Char('/' | 'w' | 'c'));
                    }
                    result
                };
                if !consumed && keys_tx.send(key).is_err() {
                    break;
                }
            }
        });

        let (peer_tx, mut peer_events) = mpsc::channel(1024);
        for connection in peer_connections {
            tokio::task::spawn_local(run_managed_connection(connection, peer_tx.clone()));
        }
        drop(peer_tx);
        tokio::task::spawn_local(async move {
            while let Some(event) = peer_events.recv().await {
                apply_peer_event(&peer_servers, event);
            }
        });

        // 内置 LDS 服务列表：单一后台任务周期查询，不随重连/切页重复开启。
        if let Some(lds_endpoint) = app.lds_server_endpoint.clone() {
            let services = app.lds_services.clone();
            tokio::task::spawn_local(async move {
                // 给子进程一点启动时间，避免首帧就报一次连接失败。
                tokio::time::sleep(Duration::from_millis(800)).await;
                loop {
                    let url = lds_endpoint.clone();
                    let result = tokio::task::spawn_blocking(move || {
                        comm_opcua::lds::find_servers(&url, Duration::from_millis(1500))
                    })
                    .await;
                    if let Ok(mut snapshot) = services.lock() {
                        match result {
                            Ok(Ok(servers)) => {
                                snapshot.services = servers
                                    .into_iter()
                                    // FindServers 会带上 LDS 自身（DiscoveryServer），F1 只展示登记的业务服务。
                                    .filter(|server| server.application_type != "DiscoveryServer")
                                    .map(|server| LdsServiceSummary {
                                        name: server.display_name().to_owned(),
                                        application_type: server.application_type,
                                        server_uri: server.server_uri,
                                        discovery_urls: server.discovery_urls,
                                    })
                                    .collect();
                                snapshot.error = None;
                                snapshot.loaded = true;
                            }
                            Ok(Err(error)) => snapshot.error = Some(format!("{error:#}")),
                            Err(error) => {
                                snapshot.error = Some(format!("LDS query task failed: {error}"));
                            }
                        }
                    }
                    tokio::time::sleep(Duration::from_secs(2)).await;
                }
            });
        }

        let mut ui = SecurityUi {
            terminal: &mut terminal,
            panel,
            capture_keys,
        };
        tokio::select! {
            result = run(&connect_endpoint, &namespace_uris, &namespace_aliases, &role, &mut app, &mut keys_rx, &mut ui, SubscriptionOptions::default(), EventOptions::default(), ReliabilitySettings::default(), Some(&mut server_logs), security, discovery, None, None, None) => result,
            status = async { loop { tokio::time::sleep(Duration::from_secs(1)).await; if let Ok(Some(status))=server.child.try_wait() { return status; } } } => {
                // 子进程退出后给日志读取线程一点收尾时间，把最后几行带给用户，
                // 避免只剩一句误导性的 “Server process exited”。
                tokio::time::sleep(Duration::from_millis(150)).await;
                let tail = server_recent_logs
                    .lock()
                    .map(|lines| lines.iter().cloned().collect::<Vec<_>>())
                    .unwrap_or_default();
                let mut message = format!("Server process exited ({status})");
                if tail.is_empty() {
                    message.push_str("；未捕获到服务端日志，请直接运行 opcua-server --config <server.toml> --points <points.toml> 查看详细错误");
                } else {
                    message.push_str("；最近服务端日志：");
                    for line in tail {
                        message.push_str("\n  ");
                        message.push_str(&line);
                    }
                }
                Err(anyhow::anyhow!(message))
            },
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn explicit_config_and_points_do_not_read_active_toml() {
        let path = std::env::temp_dir().join(format!(
            "opcua_tui_active_parse_error_{}.toml",
            std::process::id()
        ));
        std::fs::write(&path, "profile = [not valid toml").unwrap();

        // 显式成对路径：跳过 active.toml，解析失败也不影响启动并回退默认展示设置。
        let tui = load_tui_config(&path, true, true).unwrap();
        assert_eq!(tui.log_lines, comm_config::DEFAULT_LOG_LINES);

        // 其他启动方式仍需读取 active.toml，损坏时应报错。
        assert!(load_tui_config(&path, false, false).is_err());
        assert!(load_tui_config(&path, true, false).is_err());

        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn dtsp_source_args_are_passed_through() {
        let args = parse_args_from(["--source", "dtsp"].into_iter().map(String::from)).unwrap();
        assert_eq!(
            args.source_args,
            vec!["--source".to_owned(), "dtsp".to_owned()]
        );
        assert_eq!(args.requested, None);
    }

    fn cert_info(ips: &[&str], dns: &[&str]) -> CertificateInfo {
        CertificateInfo {
            subject_common_name: Some("server".into()),
            issuer_common_name: Some("ca".into()),
            not_before_unix: 0,
            not_after_unix: 0,
            sha256_fingerprint: String::new(),
            self_signed: false,
            application_uris: vec!["urn:dtsp:opcua:server:main".into()],
            dns_names: dns.iter().map(|name| (*name).to_owned()).collect(),
            ip_addresses: ips.iter().map(|ip| ip.parse::<IpAddr>().unwrap()).collect(),
            is_ca: false,
        }
    }

    #[test]
    fn monitor_endpoint_replaces_wildcard_host_and_keeps_rest() {
        assert_eq!(endpoint_host("opc.tcp://0.0.0.0:8840"), Some("0.0.0.0"));
        assert!(is_wildcard_host("0.0.0.0"));
        assert!(is_wildcard_host("::"));
        assert!(!is_wildcard_host("127.0.0.1"));
        assert_eq!(
            replace_endpoint_host("opc.tcp://0.0.0.0:8840", "192.0.2.10"),
            "opc.tcp://192.0.2.10:8840"
        );
        assert_eq!(
            replace_endpoint_host("opc.tcp://0.0.0.0:8840/opcua-lab", "192.0.2.10"),
            "opc.tcp://192.0.2.10:8840/opcua-lab"
        );
        assert_eq!(
            replace_endpoint_host("opc.tcp://[::]:8840/x", "::1"),
            "opc.tcp://[::1]:8840/x"
        );
    }

    #[test]
    fn select_monitor_host_prefers_local_ip_then_loopback_then_first_san() {
        let local: IpAddr = "192.0.2.10".parse().unwrap();
        let info = cert_info(&["198.51.100.7", "192.0.2.10"], &["localhost"]);
        assert_eq!(
            select_monitor_host(&info, Some(local)),
            Some("192.0.2.10".into())
        );

        let other_local: IpAddr = "203.0.113.1".parse().unwrap();
        assert_eq!(
            select_monitor_host(&info, Some(other_local)),
            Some("198.51.100.7".into())
        );

        let with_loopback = cert_info(&["198.51.100.7", "127.0.0.1"], &[]);
        assert_eq!(
            select_monitor_host(&with_loopback, Some(other_local)),
            Some("127.0.0.1".into())
        );

        let dns_only = cert_info(&[], &["opcua.example", "localhost"]);
        assert_eq!(
            select_monitor_host(&dns_only, Some(other_local)),
            Some("localhost".into())
        );

        let empty = cert_info(&[], &[]);
        assert_eq!(select_monitor_host(&empty, Some(other_local)), None);
    }
}
