use anyhow::{Context, Result};
use comm_tui::{input::spawn_keyboard, runtime::run, state::App, terminal::TerminalGuard};
use std::{
    process::{Child, Command, Stdio},
    time::Duration,
};
use tokio::{sync::mpsc, task::LocalSet};
const ENDPOINT: &str = "opc.tcp://127.0.0.1:8840";
const NAMESPACE: &str = "urn:dtsp:opcua:lab";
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
    app.log("Connected status reflects monitor connection, NOT external client count");
    let result = local.block_on(&runtime, async {
        tokio::select! {
            result = run(ENDPOINT,NAMESPACE,"OPC UA SERVER MONITOR",&mut app,&mut keys,&mut terminal) => result,
            _ = async { loop { tokio::time::sleep(Duration::from_secs(1)).await; if let Ok(Some(status))=server.0.try_wait() { return status; } } } => Err(anyhow::anyhow!("Server process exited")),
        }
    });
    result
}
