//! 互操作性测试：与第三方 asyncua（纯 Python OPC UA 栈）双向交互。
//!
//! 需要先安装 asyncua，并用 `ASYNCUA_PYTHON` 指向该解释器：
//!
//! ```sh
//! python3 -m venv /tmp/opcua-lab-asyncua
//! /tmp/opcua-lab-asyncua/bin/pip install asyncua
//! ASYNCUA_PYTHON=/tmp/opcua-lab-asyncua/bin/python \
//!   cargo test -p opcua-server --test interop -- --ignored --nocapture
//! ```
//!
//! 未安装时两个测试会失败并给出手动配置提示；默认 `cargo test` 不会运行它们。

mod common;

use anyhow::{Context, Result, bail, ensure};
use comm_opcua::client_api::{
    SubscriptionOptions, SubscriptionSession, browse_objects, read_typed_value, resolve_namespace,
    write_typed_value,
};
use common::{TempConfig, free_port, server_toml, spawn_server, wait_connectable};
use std::{
    process::{Child, Command, Stdio},
    time::{Duration, Instant},
};
use tokio::{sync::mpsc, task::LocalSet, time::timeout};

const NAMESPACE_URI: &str = "urn:dtsp:opcua:lab";
const SCRIPT: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../../scripts/interop_asyncua.py"
);

/// 静态点位：订阅初始值即可验证通知；写入校验不会被模拟更新干扰。
const INTEROP_POINTS: &str = r#"[[objects]]
id = "Process"
browse_name = "Process"
display_name = "Interop Process"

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
"#;

fn python() -> String {
    std::env::var("ASYNCUA_PYTHON").unwrap_or_else(|_| "python3".into())
}

fn missing_asyncua_hint() -> String {
    format!(
        "请先安装 asyncua 并设置 ASYNCUA_PYTHON，例如：\n\
         python3 -m venv /tmp/opcua-lab-asyncua\n\
         /tmp/opcua-lab-asyncua/bin/pip install asyncua\n\
         当前解释器: {}",
        python()
    )
}

/// python server 子进程，失败路径也会被 kill，避免遗留。
struct PythonServer(Child);

impl Drop for PythonServer {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[tokio::test]
#[ignore = "需要 asyncua：见 README 互操作性测试"]
async fn asyncua_client_against_our_server() -> Result<()> {
    let port = free_port()?;
    let endpoint = format!("opc.tcp://127.0.0.1:{port}");
    let config = TempConfig::write(port, &server_toml(port), INTEROP_POINTS)?;
    let mut server = spawn_server(config.dir())?;

    // 等待服务端真正可用，再交给第三方客户端。
    let probe = wait_connectable(&endpoint).await?;
    probe.disconnect().await;

    let output = Command::new(python())
        .arg(SCRIPT)
        .arg("client")
        .arg(&endpoint)
        .env("PYTHONUNBUFFERED", "1")
        .output()
        .context("启动 asyncua 客户端失败")?;

    println!("{}", String::from_utf8_lossy(&output.stdout));
    if !output.status.success() {
        bail!(
            "asyncua 客户端失败：{}\n{}",
            String::from_utf8_lossy(&output.stderr),
            missing_asyncua_hint()
        );
    }
    ensure!(
        String::from_utf8_lossy(&output.stdout).contains("CLIENT_OK"),
        "asyncua 客户端未输出 CLIENT_OK"
    );

    let _ = server.kill();
    let _ = server.wait();
    Ok(())
}

#[tokio::test]
#[ignore = "需要 asyncua：见 README 互操作性测试"]
async fn our_client_against_asyncua_server() -> Result<()> {
    let port = free_port()?;
    let endpoint = format!("opc.tcp://127.0.0.1:{port}");
    let ready = std::env::temp_dir().join(format!(
        "opcua-lab-asyncua-ready-{}-{port}",
        std::process::id()
    ));
    let _ = std::fs::remove_file(&ready);

    let mut server = PythonServer(
        Command::new(python())
            .arg(SCRIPT)
            .arg("server")
            .arg(&endpoint)
            .env("INTEROP_READY_FILE", &ready)
            .env("PYTHONUNBUFFERED", "1")
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .with_context(|| format!("启动 asyncua server 失败；{}", missing_asyncua_hint()))?,
    );

    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        if ready.exists() {
            break;
        }
        if let Some(status) = server.0.try_wait()? {
            bail!(
                "asyncua server 提前退出: {status}；{}",
                missing_asyncua_hint()
            );
        }
        if Instant::now() > deadline {
            bail!("等待 asyncua server 就绪超时；{}", missing_asyncua_hint());
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }

    let client = wait_connectable(&endpoint).await?;
    let ns = resolve_namespace(&client, NAMESPACE_URI).await?;
    let discovered = browse_objects(&client, ns).await?;

    let temperature = discovered
        .get("Process.Temperature")
        .context("第三方 Server 中未发现 Process.Temperature")?
        .clone();
    let pressure = discovered
        .get("Process.Pressure")
        .context("第三方 Server 中未发现 Process.Pressure")?
        .clone();

    let value = read_typed_value(&client, &temperature).await?;
    let value: f64 = value.parse().context("Temperature 不是数值")?;
    ensure!(
        (0.0..=100.0).contains(&value),
        "Temperature 超出模拟范围: {value}"
    );

    write_typed_value(&client, &pressure, "22.5").await?;
    ensure!(
        read_typed_value(&client, &pressure).await? == "22.500",
        "对第三方 Server 的写入未生效"
    );

    // asyncua Server 每次更新 Temperature，订阅应持续收到通知。
    let local = LocalSet::new();
    local
        .run_until(async {
            let (tx, mut rx) = mpsc::unbounded_channel();
            let subscription = SubscriptionSession::start(
                &client,
                &[("Process.Temperature".into(), temperature.clone())],
                tx,
                SubscriptionOptions::default(),
            )
            .await?;

            let update = timeout(Duration::from_secs(10), rx.recv())
                .await
                .context("等待第三方 Server 订阅通知超时")?
                .context("订阅通道已关闭")?;
            ensure!(update.value.is_some(), "订阅通知缺少值");
            drop(subscription);
            Ok::<_, anyhow::Error>(())
        })
        .await?;

    let _ = timeout(Duration::from_secs(5), client.disconnect()).await;
    drop(server);
    let _ = std::fs::remove_file(&ready);
    Ok(())
}
