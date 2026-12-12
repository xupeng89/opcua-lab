//! `--check-security` 的进程级回归：不启动 Server，缺证书时非 0 退出并给出可操作提示。

mod common;

use anyhow::Result;
use common::{TempConfig, free_port};
use std::process::Command;

#[test]
fn missing_certificate_fails_security_check() -> Result<()> {
    let port = free_port()?;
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
        "\n[connections.opcua.security]\ncertificate = \"/tmp/opcua-check-missing.der\"\nprivate_key = \"/tmp/opcua-check-missing.key\"\ntrust_list = \"/tmp/opcua-check-missing-trust\"\n",
    );
    let config = TempConfig::write(port, &server, "")?;

    let output = Command::new(env!("CARGO_BIN_EXE_opcua-server"))
        .arg("--config")
        .arg(config.dir().join("config").join("server.toml"))
        .arg("--points")
        .arg(config.dir().join("config").join("points.toml"))
        .arg("--check-security")
        .output()?;

    assert!(!output.status.success(), "缺失证书时退出码应非 0");
    let mut text = String::from_utf8_lossy(&output.stdout).into_owned();
    text.push_str(&String::from_utf8_lossy(&output.stderr));
    assert!(text.contains("证书不存在"), "{text}");
    assert!(text.contains("安全预检未通过"), "{text}");
    Ok(())
}
