use anyhow::Result;
use comm_tui::{input::spawn_keyboard, runtime::run, state::App, terminal::TerminalGuard};
use tokio::{sync::mpsc, task::LocalSet};
const ENDPOINT: &str = "opc.tcp://127.0.0.1:8840";
const NAMESPACE: &str = "urn:dtsp:opcua:lab";
fn main() -> Result<()> {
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
            ENDPOINT,
            NAMESPACE,
            "OPC UA CLIENT",
            &mut app,
            &mut keys,
            &mut terminal,
        ),
    )
}
