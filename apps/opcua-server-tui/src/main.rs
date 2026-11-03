use anyhow::{Context, Result};
use comm_config::{OpcuaRole, load_config};
use comm_opcua::{
    client_api::SubscriptionOptions, reliability::ReliabilitySettings, security::SecuritySettings,
};
use comm_tui::{input::spawn_keyboard, runtime::run, state::App, terminal::TerminalGuard};
use std::{
    process::{Child, Command, Stdio},
    time::Duration,
};
use tokio::{sync::mpsc, task::LocalSet};
struct ServerProcess(Child);
impl Drop for ServerProcess {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}
fn launch_server() -> Result<ServerProcess> {
    // Prefer the compiled binary; avoids launching Cargo from inside a Cargo-run binary.
    let exe = std::env::current_exe()?;
    let path = exe
        .parent()
        .context("No executable directory")?
        .join("opcua-server");
    let child = Command::new(&path)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .with_context(|| {
            format!(
                "请先执行 cargo build -p opcua-server；启动失败: {}",
                path.display()
            )
        })?;
    Ok(ServerProcess(child))
}
fn main() -> Result<()> {
    // 监控连接目标与 Server 配置同源，避免两处常量漂移。
    let config = load_config("config/server.toml")?;
    let opcua = config
        .enabled_opcua(OpcuaRole::Server)
        .context("未找到启用的 OPC UA Server 配置")?;
    let security = SecuritySettings::from_config(opcua)?;

    let mut server = launch_server()?;
    let mut terminal = TerminalGuard::new()?;
    let (tx, mut keys) = mpsc::unbounded_channel();
    spawn_keyboard(tx);
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let local = LocalSet::new();
    let mut app = App::new();
    app.log("Server process started; OPC UA monitor uses a local client connection");
    app.log("Sessions count includes this monitor's own client connection");

    local.block_on(&runtime, async {
        tokio::select! {
            result = run(&opcua.endpoint,&opcua.namespace_uri,"OPC UA SERVER MONITOR",&mut app,&mut keys,&mut terminal, SubscriptionOptions::default(), ReliabilitySettings::default(), security) => result,
            _ = async { loop { tokio::time::sleep(Duration::from_secs(1)).await; if let Ok(Some(status))=server.0.try_wait() { return status; } } } => Err(anyhow::anyhow!("Server process exited")),
        }
    })
}
