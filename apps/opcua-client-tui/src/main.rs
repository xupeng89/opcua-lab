mod security_panel;
mod workspace;

use anyhow::{Context, Result};
use comm_config::{ConnectionConfig, OpcuaConfig, OpcuaRole, load_config, validate_config};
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
        .as_ref()
        .map_or_else(EventOptions::default, |events| EventOptions {
            min_severity: events.min_severity,
            extra_fields: events.extra_fields.clone(),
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
        application_uri: opcua.application_uri.clone(),
        namespace_uris: opcua.namespace_uris.clone(),
        namespace_aliases: opcua.namespace_aliases.clone(),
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

/// 把 `client.toml` 拆成立即启动与待启动两组 Client 连接。
///
/// 默认启动所有启用的连接；`--connection` 只让指定连接立即启动，
/// 其余连接保留在 standby，运行中可按 `N` 加入。
fn split_specs(
    config: &comm_config::AppConfig,
    requested: Option<&str>,
) -> Result<(Vec<ClientSpec>, Vec<ClientSpec>)> {
    let mut active = Vec::new();
    let mut standby = Vec::new();
    for connection in &config.connections {
        let ConnectionConfig::Opcua {
            id,
            role: OpcuaRole::Client,
            enabled,
            opcua,
            ..
        } = connection
        else {
            continue;
        };
        if requested == Some(id.as_str()) {
            anyhow::ensure!(*enabled, "未找到启用的 OPC UA Client 连接: {id}");
            active.push(client_spec(config, id, opcua)?);
        } else if requested.is_none() && *enabled {
            active.push(client_spec(config, id, opcua)?);
        } else {
            standby.push(client_spec(config, id, opcua)?);
        }
    }
    if let Some(id) = requested
        && !active.iter().any(|spec| spec.id == id)
    {
        anyhow::bail!("未找到启用的 OPC UA Client 连接: {id}");
    }
    Ok((active, standby))
}

fn main() -> Result<()> {
    let client_config_path = PathBuf::from("config/client.toml");
    let config = load_config(&client_config_path)?;
    validate_config(&config)?;
    let (requested, browse_root, project_path) = parse_args()?;

    let (specs, standby) = split_specs(&config, requested.as_deref())?;
    anyhow::ensure!(!specs.is_empty(), "未找到启用的 OPC UA Client 配置");

    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let local = LocalSet::new();
    local.block_on(
        &runtime,
        run_workspace(
            specs,
            standby,
            browse_root,
            project_path,
            client_config_path,
        ),
    )
}

#[cfg(test)]
mod tests {
    use super::split_specs;
    use comm_config::AppConfig;

    fn config() -> AppConfig {
        use std::sync::atomic::{AtomicUsize, Ordering};

        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let path = std::env::temp_dir().join(format!(
            "opcua-client-main-test-{}-{}.toml",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let content = r#"
[application]
name = "test"
config_version = 1

[[connections]]
id = "main"
protocol = "opcua"
role = "client"
enabled = true

[connections.opcua]
endpoint = "opc.tcp://127.0.0.1:8840"
application_uri = "urn:test:client"
namespace_uri = "urn:test:lab"
security_policy = "None"
security_mode = "None"

[[connections]]
id = "standby"
protocol = "opcua"
role = "client"
enabled = false

[connections.opcua]
endpoint = "opc.tcp://127.0.0.1:8841"
application_uri = "urn:test:client"
namespace_uri = "urn:test:lab"
security_policy = "None"
security_mode = "None"
"#;
        std::fs::write(&path, content).expect("write test config");
        let config = comm_config::load_config(&path).expect("test config");
        let _ = std::fs::remove_file(&path);
        config
    }

    #[test]
    fn default_starts_enabled_and_keeps_disabled_in_standby() {
        let (active, standby) = split_specs(&config(), None).unwrap();
        assert_eq!(active.len(), 1);
        assert_eq!(active[0].id, "main");
        assert_eq!(standby.len(), 1);
        assert_eq!(standby[0].id, "standby");
    }

    #[test]
    fn connection_filter_leaves_other_configured_servers_in_standby() {
        let (active, standby) = split_specs(&config(), Some("main")).unwrap();
        assert_eq!(active.len(), 1);
        assert_eq!(standby.len(), 1);
        assert_eq!(standby[0].id, "standby");
    }

    #[test]
    fn missing_or_disabled_connection_filter_is_an_error() {
        assert!(split_specs(&config(), Some("missing")).is_err());
        assert!(split_specs(&config(), Some("standby")).is_err());
    }
}
