use anyhow::{Context, Result};
use comm_config::{OpcuaRole, load_config, validate_config};
use comm_opcua::{
    client::{EventOptions, SubscriptionOptions},
    reliability::ReliabilitySettings,
    security::SecuritySettings,
};
use comm_tui::{
    input::spawn_keyboard,
    runtime::run,
    state::{App, BrowseRoot, parse_browse_root},
    terminal::TerminalGuard,
};
use tokio::{sync::mpsc, task::LocalSet};

/// 解析 `--connection <id>`、`--root <objects|views|i=<n>|s=<名称>>`；缺省用第一个启用的连接。
fn parse_args() -> Result<(Option<String>, Option<BrowseRoot>)> {
    let mut connection = None;
    let mut root = None;
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        if let Some(id) = arg.strip_prefix("--connection=") {
            connection = Some(id.to_owned());
            continue;
        }
        if let Some(value) = arg.strip_prefix("--root=") {
            root = Some(parse_browse_root(value).map_err(anyhow::Error::msg)?);
            continue;
        }
        match arg.as_str() {
            "--connection" => {
                connection = Some(args.next().context("--connection 缺少连接 ID")?);
            }
            "--root" => {
                let value = args.next().context("--root 缺选取值")?;
                root = Some(parse_browse_root(&value).map_err(anyhow::Error::msg)?);
            }
            other => anyhow::bail!(
                "未知参数: {other}（可用: --connection <id> / --root <objects|views|i=<n>|s=<名称>>）"
            ),
        }
    }
    Ok((connection, root))
}

fn main() -> Result<()> {
    let config = load_config("config/client.toml")?;
    validate_config(&config)?;
    let (requested, browse_root) = parse_args()?;
    let (connection_id, opcua) = match requested.as_deref() {
        Some(id) => (
            id,
            config
                .enabled_opcua_by_id(OpcuaRole::Client, id)
                .with_context(|| format!("未找到启用的 OPC UA Client 连接: {id}"))?,
        ),
        None => config
            .enabled_opcua_connections(OpcuaRole::Client)
            .next()
            .context("未找到启用的 OPC UA Client 配置")?,
    };
    let subscription_options = SubscriptionOptions::from_config(opcua.subscription.as_ref())?;
    let event_options = opcua
        .events
        .map_or_else(EventOptions::default, |events| EventOptions {
            min_severity: events.min_severity,
            ..EventOptions::default()
        });
    let reliability = ReliabilitySettings::from_config(opcua.reliability.as_ref())?;
    let security = SecuritySettings::from_config(opcua)?;

    let mut terminal = TerminalGuard::new()?;
    let (tx, mut keys) = mpsc::unbounded_channel();
    spawn_keyboard(tx);
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let local = LocalSet::new();
    let mut app = App::new();
    if let Some(root) = browse_root {
        app.browse_root = root;
    }
    // 分组标签显式写在配置里；有分组时顶栏形如 `[车间A] OPC UA CLIENT [id]`。
    let role = match config.connection_group(connection_id) {
        Some(group) => format!("[{group}] OPC UA CLIENT [{connection_id}]"),
        None => format!("OPC UA CLIENT [{connection_id}]"),
    };
    local.block_on(
        &runtime,
        run(
            &opcua.endpoint,
            &opcua.namespace_uri,
            &role,
            &mut app,
            &mut keys,
            &mut terminal,
            subscription_options,
            event_options,
            reliability,
            None,
            security,
            opcua.discovery.clone(),
            opcua
                .discovery
                .as_ref()
                .and_then(|discovery| discovery.scan.clone())
                .filter(|scan| scan.enabled),
            opcua
                .discovery
                .as_ref()
                .and_then(|discovery| discovery.mdns.clone())
                .filter(|mdns| mdns.enabled),
            opcua
                .discovery
                .as_ref()
                .and_then(|discovery| discovery.lds.clone())
                .filter(|lds| lds.enabled),
        ),
    )
}
