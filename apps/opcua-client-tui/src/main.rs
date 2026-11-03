use anyhow::{Context, Result};
use comm_config::{OpcuaRole, load_config, validate_config};
use comm_opcua::{
    client_api::SubscriptionOptions, reliability::ReliabilitySettings, security::SecuritySettings,
};
use comm_tui::{input::spawn_keyboard, runtime::run, state::App, terminal::TerminalGuard};
use tokio::{sync::mpsc, task::LocalSet};

fn main() -> Result<()> {
    let config = load_config("config/client.toml")?;
    validate_config(&config)?;
    let opcua = config
        .enabled_opcua(OpcuaRole::Client)
        .context("未找到启用的 OPC UA Client 配置")?;
    let subscription_options = SubscriptionOptions::from_config(opcua.subscription.as_ref())?;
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
    local.block_on(
        &runtime,
        run(
            &opcua.endpoint,
            &opcua.namespace_uri,
            "OPC UA CLIENT",
            &mut app,
            &mut keys,
            &mut terminal,
            subscription_options,
            reliability,
            security,
        ),
    )
}
