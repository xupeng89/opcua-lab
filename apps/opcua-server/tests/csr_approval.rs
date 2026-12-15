//! 目录式 CSR 审批队列的进程级回归：
//! `--init-ca` → `--csr server` → 投递 `pki/csr-inbox/server.csr` → `--approve-csrs`，
//! 校验自动签发、本机回填、配置写回与审计日志。

mod common;

use anyhow::{Context, Result};
use comm_opcua::{
    client::{browse_objects, read_typed_value, resolve_namespace, write_typed_value},
    security::{
        CertificateSpec, SecurityMode, SecurityPolicy, SecuritySettings, issue_leaf, load_local_ca,
        write_generated,
    },
};
use common::{TempConfig, free_port, spawn_server_with_args, wait_connectable_with};
use std::{fs, path::Path, process::Command};

/// 以临时配置目录为 cwd 运行 opcua-server 二进制。
fn run_cli(dir: &Path, extra: &[&str]) -> Result<(bool, String)> {
    let config_dir = dir.join("config");
    let output = Command::new(env!("CARGO_BIN_EXE_opcua-server"))
        .current_dir(dir)
        .arg("--config")
        .arg(config_dir.join("server.toml"))
        .arg("--points")
        .arg(config_dir.join("points.toml"))
        .args(extra)
        .output()?;
    let mut text = String::from_utf8_lossy(&output.stdout).into_owned();
    text.push_str(&String::from_utf8_lossy(&output.stderr));
    Ok((output.status.success(), text))
}

fn secure_config(port: u16) -> Result<TempConfig> {
    let mut server = common::server_toml(port)
        .replace(
            "security_policy = \"None\"",
            "security_policy = \"Basic256Sha256\"",
        )
        .replace(
            "security_mode = \"None\"",
            "security_mode = \"SignAndEncrypt\"",
        );
    server.push_str(
        "\n[connections.opcua.security]\ncertificate = \"config/pki/server.der\"\nprivate_key = \"config/pki/server.key\"\ntrust_list = \"config/pki/trust-server\"\n\n[[connections.opcua.security.users]]\nusername = \"operator\"\npassword = \"secret\"\nrole = \"operator\"\n",
    );
    TempConfig::write(port, &server, common::BASIC_POINTS)
}

#[test]
fn approve_csrs_signs_backfills_and_audits() -> Result<()> {
    let port = free_port()?;
    let config = secure_config(port)?;
    let dir = config.dir();
    let pki = dir.join("config").join("pki");

    let (ok, text) = run_cli(dir, &["--init-ca"])?;
    assert!(ok, "--init-ca 应成功: {text}");
    assert!(pki.join("ca/ca.der").is_file(), "{text}");

    let (ok, text) = run_cli(dir, &["--csr", "server"])?;
    assert!(ok, "--csr 应成功: {text}");
    assert!(pki.join("server.csr").is_file(), "{text}");
    assert!(pki.join("server.key").is_file(), "{text}");

    let inbox = pki.join("csr-inbox");
    fs::create_dir_all(&inbox)?;
    fs::copy(pki.join("server.csr"), inbox.join("server.csr"))?;

    let (ok, text) = run_cli(dir, &["--approve-csrs"])?;
    assert!(ok, "--approve-csrs 应成功: {text}");
    assert!(text.contains("CSR 已签发: server"), "{text}");
    assert!(text.contains("已自动回填本机证书"), "{text}");

    // 签发结果与归档。
    let issued = pki.join("csr-issued/server.der");
    assert!(issued.is_file(), "{text}");
    assert!(pki.join("csr-processed/server.csr").is_file());
    assert!(!inbox.join("server.csr").exists());

    // 本机回填：配置路径得到 CA 签发的证书与原私钥。
    let certificate = fs::read(pki.join("server.der"))?;
    let private_key = fs::read(pki.join("server.key"))?;
    let info = comm_opcua::security::inspect(&certificate)?;
    assert_eq!(info.issuer_common_name.as_deref(), Some("DTSP Local CA"));
    assert!(!info.self_signed);
    assert!(
        info.application_uris
            .contains(&"urn:dtsp:opcua:server".to_owned()),
        "{:?}",
        info.application_uris
    );
    comm_opcua::security::validate_key_pair(&certificate, &private_key)?;

    // 审计日志。
    let audit = fs::read_to_string(pki.join("csr-audit.log"))?;
    assert!(audit.contains("action=ISSUED stem=server"), "{audit}");
    assert!(audit.contains(&info.sha256_fingerprint), "{audit}");

    // 收件目录为空时再次运行是幂等的、不产生新签发。
    let (ok, text) = run_cli(dir, &["--approve-csrs"])?;
    assert!(ok, "{text}");
    assert!(text.contains("收件目录为空"), "{text}");
    Ok(())
}

#[test]
fn approve_csrs_rejects_unregistered_csr_with_actionable_reason() -> Result<()> {
    let port = free_port()?;
    let config = secure_config(port)?;
    let dir = config.dir();
    let pki = dir.join("config").join("pki");

    let (ok, text) = run_cli(dir, &["--init-ca"])?;
    assert!(ok, "--init-ca 应成功: {text}");

    let inbox = pki.join("csr-inbox");
    fs::create_dir_all(&inbox)?;
    fs::write(inbox.join("stranger.csr"), b"not a csr")?;

    let (ok, text) = run_cli(dir, &["--approve-csrs"])?;
    assert!(ok, "单条被拒不应让命令失败: {text}");
    assert!(text.contains("CSR 被拒: stranger"), "{text}");
    assert!(pki.join("csr-rejected/stranger.csr").is_file());
    let reason = fs::read_to_string(pki.join("csr-rejected/stranger.reason"))?;
    assert!(reason.contains("CSR"), "{reason}");
    assert!(!pki.join("csr-issued/stranger.der").exists());
    let audit = fs::read_to_string(pki.join("csr-audit.log"))?;
    assert!(audit.contains("action=REJECTED stem=stranger"), "{audit}");
    Ok(())
}

/// 联调验收：审批队列产出的证书能真的启动安全 Server，并由独立客户端完成安全连接读写。
#[tokio::test]
async fn approved_csr_lets_server_start_and_secure_client_connect() -> Result<()> {
    let port = free_port()?;
    let endpoint = format!("opc.tcp://127.0.0.1:{port}");
    let config = secure_config(port)?;
    let dir = config.dir();
    let pki = dir.join("config").join("pki");

    let (ok, text) = run_cli(dir, &["--init-ca"])?;
    assert!(ok, "--init-ca 应成功: {text}");
    let (ok, text) = run_cli(dir, &["--csr", "server"])?;
    assert!(ok, "--csr 应成功: {text}");
    fs::create_dir_all(pki.join("csr-inbox"))?;
    fs::copy(pki.join("server.csr"), pki.join("csr-inbox/server.csr"))?;
    let (ok, text) = run_cli(dir, &["--approve-csrs"])?;
    assert!(ok, "--approve-csrs 应成功: {text}");
    assert!(text.contains("已自动回填本机证书"), "{text}");

    // 客户端证书由同一本地 CA 签发（私钥留在客户端侧），模拟外部 CA 给客户端发证。
    let ca = load_local_ca(&pki)?.context("--init-ca 后应能加载本地 CA")?;
    let client_leaf = issue_leaf(&ca, &CertificateSpec::for_client("urn:dtsp:opcua:client"))?;
    let client_certificate = pki.join("client.der");
    let client_key = pki.join("client.key");
    write_generated(&client_certificate, &client_key, &client_leaf, true)?;

    let client_security = SecuritySettings {
        policy: SecurityPolicy::Basic256Sha256,
        mode: SecurityMode::SignAndEncrypt,
        application_uri: "urn:dtsp:opcua:client".into(),
        certificate: Some(client_certificate),
        private_key: Some(client_key),
        trust_list: Some(pki.join("trust-client")),
        username: Some("operator".into()),
        password: Some("secret".into()),
        ..SecuritySettings::default()
    };

    let config_dir = dir.join("config");
    let server_toml = config_dir.join("server.toml");
    let points_toml = config_dir.join("points.toml");
    let server = spawn_server_with_args(
        dir,
        &[
            "--config",
            server_toml.to_str().unwrap(),
            "--points",
            points_toml.to_str().unwrap(),
        ],
    )?;
    let mut server = WatchedChild(Some(server));

    let result = async {
        let client = wait_connectable_with(&endpoint, &client_security).await?;
        let ns = resolve_namespace(&client, "urn:dtsp:opcua:lab").await?;
        let points = browse_objects(&client, ns).await?;
        let temperature = points
            .get("Process.Temperature")
            .context("未找到 Process.Temperature")?
            .clone();
        let initial: f64 = read_typed_value(&client, &temperature).await?.parse()?;
        assert!((initial - 25.0).abs() < 1e-6, "初值应为 25，实际 {initial}");
        write_typed_value(&client, &temperature, "42.5").await?;
        let written: f64 = read_typed_value(&client, &temperature).await?.parse()?;
        assert!((written - 42.5).abs() < 1e-6, "写入未生效: {written}");
        let _ = client.disconnect().await;
        Ok::<(), anyhow::Error>(())
    }
    .await;
    server.stop()?;
    result
}

/// `--approve-csrs --watch` 会在不重启进程的情况下处理后续投递的 CSR。
#[test]
fn watch_mode_polls_inbox_and_signs_new_csr() -> Result<()> {
    let port = free_port()?;
    let config = secure_config(port)?;
    let dir = config.dir();
    let pki = dir.join("config").join("pki");

    let (ok, text) = run_cli(dir, &["--init-ca"])?;
    assert!(ok, "--init-ca 应成功: {text}");
    let (ok, text) = run_cli(dir, &["--csr", "server"])?;
    assert!(ok, "--csr 应成功: {text}");

    let config_dir = dir.join("config");
    let child = Command::new(env!("CARGO_BIN_EXE_opcua-server"))
        .current_dir(dir)
        .arg("--config")
        .arg(config_dir.join("server.toml"))
        .arg("--points")
        .arg(config_dir.join("points.toml"))
        .args(["--approve-csrs", "--watch", "--interval", "1"])
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()?;
    let mut child = WatchedChild(Some(child));

    // 等轮询进程起来后再投递，验证 watch 能拾取后续文件。
    std::thread::sleep(std::time::Duration::from_millis(500));
    let inbox = pki.join("csr-inbox");
    fs::create_dir_all(&inbox)?;
    fs::copy(pki.join("server.csr"), inbox.join("server.csr"))?;

    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(15);
    while !pki.join("csr-issued/server.der").is_file() {
        assert!(
            std::time::Instant::now() < deadline,
            "watch 轮询 15 秒内未签发新投递的 CSR"
        );
        std::thread::sleep(std::time::Duration::from_millis(200));
    }
    // 进程应仍在运行（常驻轮询）。
    if let Some(handle) = child.0.as_mut() {
        assert!(handle.try_wait()?.is_none(), "watch 模式签发后不应自行退出");
    }
    child.stop()?;
    Ok(())
}

/// 保证测试结束时杀掉常驻子进程。
struct WatchedChild(Option<std::process::Child>);

impl WatchedChild {
    fn stop(&mut self) -> Result<()> {
        if let Some(mut child) = self.0.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
        Ok(())
    }
}

impl Drop for WatchedChild {
    fn drop(&mut self) {
        let _ = self.stop();
    }
}

#[test]
fn approve_csrs_fails_without_local_ca() -> Result<()> {
    let port = free_port()?;
    let config = secure_config(port)?;
    let dir = config.dir();

    let (ok, text) = run_cli(dir, &["--approve-csrs"])?;
    assert!(!ok, "未建 CA 时应失败: {text}");
    assert!(text.contains("--init-ca"), "{text}");
    Ok(())
}
