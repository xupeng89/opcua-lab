//! 证书签发/轮换共用的 OpenSSL 调用与临时目录。
//!
//! 项目把 `openssl` 列为开发证书前置依赖；这里不拼 shell，参数直接传给
//! `Command`，临时文件集中在一个 0700 目录里，结束后删除。

use anyhow::{Context, Result, ensure};
use std::{
    ffi::OsString,
    fs,
    path::{Path, PathBuf},
    process::{Command, id},
    time::{SystemTime, UNIX_EPOCH},
};

use crate::security::CertificateSpec;

pub(crate) fn subject(spec: &CertificateSpec) -> String {
    format!(
        "/C={}/O={}/CN={}",
        spec.country, spec.organization, spec.common_name
    )
}

pub(crate) fn san_value(spec: &CertificateSpec) -> String {
    let mut names = Vec::new();
    names.extend(spec.dns_names.iter().map(|dns| format!("DNS:{dns}")));
    names.extend(
        spec.ip_addresses
            .iter()
            .map(|address| format!("IP:{address}")),
    );
    names.push(format!("URI:{}", spec.application_uri));
    names.join(",")
}

pub(crate) fn san_extension(spec: &CertificateSpec) -> String {
    format!(
        "subjectAltName = {}\n\
         basicConstraints = critical,CA:FALSE\n\
         keyUsage = critical,digitalSignature,nonRepudiation,keyEncipherment,dataEncipherment\n\
         extendedKeyUsage = serverAuth,clientAuth\n",
        san_value(spec)
    )
}

/// 执行 openssl；失败时把 stderr 带进错误信息。
pub(crate) fn run(arguments: impl IntoIterator<Item = OsString>) -> Result<std::process::Output> {
    let arguments = arguments.into_iter().collect::<Vec<_>>();
    let output = Command::new("openssl")
        .args(&arguments)
        .output()
        .map_err(|error| {
            anyhow::anyhow!(
                "无法执行 openssl（证书签名/轮换需要它）: {error}；\
                 也可改用 scripts/gen-dev-certs.sh 或 scripts/rotate-server-cert.sh"
            )
        })?;
    ensure!(
        output.status.success(),
        "openssl 执行失败（{}）:\n{}",
        arguments
            .iter()
            .map(|argument| argument.to_string_lossy())
            .collect::<Vec<_>>()
            .join(" "),
        String::from_utf8_lossy(&output.stderr).trim()
    );
    Ok(output)
}

pub(crate) struct TempDir(PathBuf);

impl TempDir {
    pub(crate) fn new() -> Result<Self> {
        let path = std::env::temp_dir().join(format!(
            "opcua-cert-{}-{}",
            id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|elapsed| elapsed.as_nanos())
                .unwrap_or(0)
        ));
        fs::create_dir_all(&path)
            .with_context(|| format!("创建临时证书目录失败: {}", path.display()))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = fs::set_permissions(&path, fs::Permissions::from_mode(0o700));
        }
        Ok(Self(path))
    }

    pub(crate) fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}
