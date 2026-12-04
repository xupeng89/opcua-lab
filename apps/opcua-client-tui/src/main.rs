mod workspace;

use anyhow::{Context, Result};
use comm_config::{OpcuaConfig, OpcuaRole, load_config, validate_config};
use comm_opcua::{
    client::{EventOptions, SubscriptionOptions},
    reliability::ReliabilitySettings,
    security::SecuritySettings,
};
use comm_tui::state::{BrowseRoot, parse_browse_root};
use std::path::PathBuf;
use tokio::task::LocalSet;
use workspace::{ClientSpec, run_workspace};

/// 解析 `--connection`、`--root`、`--project`。
///
/// 不指定 `--connection` 时同时启动 client.toml 里所有启用的 Client 连接。
fn parse_args() -> Result<(Option<String>, Option<BrowseRoot>, PathBuf)> {
    let mut connection = None;
    let mut root = None;
    let mut project = PathBuf::from("config/client_project.toml");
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
        if let Some(value) = arg.strip_prefix("--project=") {
            project = PathBuf::from(value);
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
            "--project" => {
                project = PathBuf::from(args.next().context("--project 缺选取值")?);
            }
            other => anyhow::bail!(
                "未知参数: {other}（可用: --connection <id> / --root <objects|views|i=<n>|s=<名称>> / --project <path>）"
            ),
        }
    }
    Ok((connection, root, project))
}

fn client_spec(
    config: &comm_config::AppConfig,
    connection_id: &str,
    opcua: &OpcuaConfig,
) -> Result<ClientSpec> {
    let subscription_options = SubscriptionOptions::from_config(opcua.subscription.as_ref())?;
    let event_options = opcua
        .events
        .map_or_else(EventOptions::default, |events| EventOptions {
            min_severity: events.min_severity,
            ..EventOptions::default()
        });
    let reliability = ReliabilitySettings::from_config(opcua.reliability.as_ref())?;
    let security = SecuritySettings::from_config(opcua)?;
    let role = match config.connection_group(connection_id) {
        Some(group) => format!("[{group}] OPC UA CLIENT [{connection_id}]"),
        None => format!("OPC UA CLIENT [{connection_id}]"),
    };
    Ok(ClientSpec {
        id: connection_id.to_owned(),
        endpoint: opcua.endpoint.clone(),
        namespace_uri: opcua.namespace_uri.clone(),
        role,
        subscription: subscription_options,
        event_options,
        reliability,
        security,
        discovery: opcua.discovery.clone(),
        scan: opcua
            .discovery
            .as_ref()
            .and_then(|discovery| discovery.scan.clone())
            .filter(|scan| scan.enabled),
        mdns: opcua
            .discovery
            .as_ref()
            .and_then(|discovery| discovery.mdns.clone())
            .filter(|mdns| mdns.enabled),
        lds: opcua
            .discovery
            .as_ref()
            .and_then(|discovery| discovery.lds.clone())
            .filter(|lds| lds.enabled),
    })
}

fn main() -> Result<()> {
    let config = load_config("config/client.toml")?;
    validate_config(&config)?;
    let (requested, browse_root, project_path) = parse_args()?;

    let mut specs = Vec::new();
    match requested.as_deref() {
        Some(id) => {
            let opcua = config
                .enabled_opcua_by_id(OpcuaRole::Client, id)
                .with_context(|| format!("未找到启用的 OPC UA Client 连接: {id}"))?;
            specs.push(client_spec(&config, id, opcua)?);
        }
        None => {
            for (id, opcua) in config.enabled_opcua_connections(OpcuaRole::Client) {
                specs.push(client_spec(&config, id, opcua)?);
            }
        }
    }
    anyhow::ensure!(!specs.is_empty(), "未找到启用的 OPC UA Client 配置");

    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let local = LocalSet::new();
    local.block_on(&runtime, run_workspace(specs, browse_root, project_path))
}
