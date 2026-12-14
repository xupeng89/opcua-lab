//! 证书运维 CLI：无 TUI 环境下列出被拒证书并把信任提升进 trust_list。
//!
//! rejected 目录只是运维线索，不自动信任；这里验证 `--list-rejected` 的展示，
//! 以及 `--trust` 的 auto / issuer / 幂等三条路径，并确认 rejected 原文件保留。

mod common;

use anyhow::{Context, Result};
use common::{free_port, make_certificate, prepare_secure_config_with_rejected};
use std::{
    fs,
    path::{Path, PathBuf},
    process::Command,
};

const POINTS: &str = r#"[[objects]]
id = "Process"
browse_name = "Process"
display_name = "CLI Process"

[[points]]
id = "Temperature"
parent = "Process"
browse_name = "Temperature"
display_name = "Temperature"
data_type = "double"
initial_value = 25.0
access = "read_write"
"#;

fn run_server(cwd: &Path, args: &[&str]) -> Result<(bool, String)> {
    let output = Command::new(env!("CARGO_BIN_EXE_opcua-server"))
        .current_dir(cwd)
        .args(args)
        .output()
        .context("执行 opcua-server 失败")?;
    let mut text = String::from_utf8_lossy(&output.stdout).into_owned();
    text.push_str(&String::from_utf8_lossy(&output.stderr));
    Ok((output.status.success(), text))
}

fn certificate_files(dir: &Path) -> Result<Vec<PathBuf>> {
    let mut files = fs::read_dir(dir)
        .with_context(|| format!("读取目录失败: {}", dir.display()))?
        .filter_map(|entry| entry.ok().map(|entry| entry.path()))
        .filter(|path| {
            path.extension()
                .and_then(|extension| extension.to_str())
                .is_some_and(|extension| extension.eq_ignore_ascii_case("der"))
        })
        .collect::<Vec<_>>();
    files.sort();
    Ok(files)
}

#[test]
fn rejected_certificates_can_be_listed_and_trusted_from_cli() -> Result<()> {
    let port = free_port()?;
    let (config, _settings, rejected) =
        prepare_secure_config_with_rejected(port, &[("operator", "secret", "operator")], POINTS)?;
    let pki = config.dir().join("pki");
    let (certificate, _key) = make_certificate(&pki, "uaexpert", "urn:dtsp:opcua:client")?;
    let rejected_file = rejected.join("UaExpert[TEST].der");
    fs::copy(&certificate, &rejected_file)?;
    let trust_dir = config.dir().join("trust-server");

    let (ok, output) = run_server(config.dir(), &["--list-rejected"])?;
    assert!(ok, "列出 rejected 失败:\n{output}");
    assert!(output.contains("UaExpert[TEST].der"), "{output}");
    assert!(output.contains("CN=uaexpert"), "{output}");
    assert!(output.contains("共 1 张"), "{output}");

    // 自签名证书没有独立签发 CA：issuer 模式必须给出可执行错误，且不动信任目录。
    let path = rejected_file.to_string_lossy().into_owned();
    let (ok, output) = run_server(config.dir(), &["--trust", &path, "--trust-mode", "issuer"])?;
    assert!(!ok, "issuer 模式应失败:\n{output}");
    assert!(output.contains("找不到"), "{output}");
    assert_eq!(certificate_files(&trust_dir)?.len(), 1);

    // 默认 auto：找不到签发 CA 时退回叶子信任。
    let (ok, output) = run_server(config.dir(), &["--trust", &path])?;
    assert!(ok, "提升信任失败:\n{output}");
    assert!(output.contains("已信任叶子证书"), "{output}");
    assert!(rejected_file.is_file(), "rejected 原文件应保留");
    assert_eq!(
        certificate_files(&trust_dir)?.len(),
        2,
        "trust_list 应新增一张证书"
    );

    // 重复执行幂等：不重复写盘，只提示已在信任目录。
    let (ok, output) = run_server(config.dir(), &["--trust", &path])?;
    assert!(ok, "{output}");
    assert!(output.contains("已在信任目录"), "{output}");
    assert_eq!(certificate_files(&trust_dir)?.len(), 2);

    Ok(())
}
