//! 外部 CA 签发后的证书回填。
//!
//! 典型流程：`--csr <name>` 导出 CSR 与私钥，交给外部 CA 签发，再用
//! `--import-cert <cert> --import-key <key>` 校验证书身份并写回配置路径。
//! 本模块只做校验、备份和原子写入，不生成证书，也不修改信任目录。

use super::certificate::{CertificateInfo, CertificateSpec, GeneratedCertificate};
use crate::security::{
    inspect, validate_application_uri, validate_endpoint_host, validate_key_pair, validate_time,
    write_generated,
};
use anyhow::{Context, Result, ensure};
use std::{
    fs,
    path::{Path, PathBuf},
    process::id,
    time::{SystemTime, UNIX_EPOCH},
};

/// 一次证书回填结果；备份路径用于人工回滚。
#[derive(Clone, Debug)]
pub struct ImportOutcome {
    pub certificate_path: PathBuf,
    pub private_key_path: PathBuf,
    pub certificate_backup: Option<PathBuf>,
    pub private_key_backup: Option<PathBuf>,
    pub info: CertificateInfo,
}

/// 校验外部签发的叶子证书并回填到目标路径。
///
/// `certificate_source` / `private_key_source` 可以与目标路径相同；写入前会先
/// 备份目标文件，写盘失败时恢复。endpoint 为通配监听地址时跳过主机 SAN 校验，
/// 因为 `0.0.0.0`/`::` 本来就不应出现在证书 SAN 中。
pub fn import_signed_certificate(
    certificate_source: &Path,
    private_key_source: &Path,
    certificate_path: &Path,
    private_key_path: &Path,
    spec: &CertificateSpec,
    endpoint: &str,
) -> Result<ImportOutcome> {
    let certificate = fs::read(certificate_source)
        .with_context(|| format!("读取待导入证书失败: {}", certificate_source.display()))?;
    let private_key = fs::read(private_key_source)
        .with_context(|| format!("读取待导入私钥失败: {}", private_key_source.display()))?;

    let info = inspect(&certificate).context("解析待导入证书失败")?;
    ensure!(!info.is_ca, "待导入证书是 CA 证书，不能作为服务端叶子证书");
    validate_time(&info).context("待导入证书有效期异常")?;
    validate_application_uri(&info, &spec.application_uri)
        .context("待导入证书 Application URI 与配置不一致")?;
    if !endpoint_is_wildcard(endpoint) {
        validate_endpoint_host(&info, endpoint).context("待导入证书 SAN 与 endpoint 不匹配")?;
    }
    validate_key_pair(&certificate, &private_key).context("待导入证书与私钥不匹配")?;

    let certificate_backup = backup_existing(certificate_path)?;
    let private_key_backup = backup_existing(private_key_path)?;
    if let Err(error) = write_generated(
        certificate_path,
        private_key_path,
        &GeneratedCertificate {
            certificate_der: certificate,
            private_key,
        },
        true,
    ) {
        restore(&certificate_backup, certificate_path);
        restore(&private_key_backup, private_key_path);
        return Err(error).context("证书回填写盘失败，已恢复原文件");
    }

    Ok(ImportOutcome {
        certificate_path: certificate_path.to_path_buf(),
        private_key_path: private_key_path.to_path_buf(),
        certificate_backup,
        private_key_backup,
        info,
    })
}

fn endpoint_is_wildcard(endpoint: &str) -> bool {
    let rest = endpoint
        .split_once("://")
        .map(|(_, rest)| rest)
        .unwrap_or(endpoint);
    let authority = rest.split('/').next().unwrap_or(rest);
    let host = if let Some(rest) = authority.strip_prefix('[') {
        rest.split_once(']').map(|(host, _)| host).unwrap_or(rest)
    } else {
        authority
            .rsplit_once(':')
            .map(|(host, port)| {
                if port.chars().all(|value| value.is_ascii_digit()) {
                    host
                } else {
                    authority
                }
            })
            .unwrap_or(authority)
    };
    matches!(host, "0.0.0.0" | "::" | "*")
}

fn backup_existing(path: &Path) -> Result<Option<PathBuf>> {
    if !path.exists() {
        return Ok(None);
    }
    let file_name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("certificate");
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_secs())
        .unwrap_or(0);
    let mut backup = path.with_file_name(format!("{file_name}.bak.{stamp}"));
    if backup.exists() {
        backup = path.with_file_name(format!("{file_name}.bak.{stamp}-{}", id()));
    }
    fs::copy(path, &backup)
        .with_context(|| format!("备份失败: {} -> {}", path.display(), backup.display()))?;
    Ok(Some(backup))
}

fn restore(backup: &Option<PathBuf>, target: &Path) {
    if let Some(backup) = backup {
        let _ = fs::copy(backup, target);
    } else {
        let _ = fs::remove_file(target);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::security::{CertificateSpec, generate_self_signed};
    use std::time::{SystemTime, UNIX_EPOCH};

    fn temp_dir(name: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("系统时间应晚于 UNIX_EPOCH")
            .as_nanos();
        let path = std::env::temp_dir().join(format!("opcua-import-{name}-{}-{nanos}", id()));
        fs::create_dir_all(&path).expect("创建临时目录失败");
        path
    }

    #[test]
    fn signed_certificate_is_validated_and_imported_with_backup() {
        let directory = temp_dir("ok");
        let source_certificate = directory.join("signed.der");
        let source_key = directory.join("signed.key");
        let target_certificate = directory.join("server.der");
        let target_key = directory.join("server.key");
        let spec =
            CertificateSpec::for_server("opc.tcp://127.0.0.1:4840", "urn:test:server").unwrap();
        let generated = generate_self_signed(&spec).unwrap();
        fs::write(&source_certificate, &generated.certificate_der).unwrap();
        fs::write(&source_key, &generated.private_key).unwrap();
        fs::write(&target_certificate, b"old-cert").unwrap();
        fs::write(&target_key, b"old-key").unwrap();

        let outcome = import_signed_certificate(
            &source_certificate,
            &source_key,
            &target_certificate,
            &target_key,
            &spec,
            "opc.tcp://127.0.0.1:4840",
        )
        .unwrap();

        assert_eq!(
            fs::read(&target_certificate).unwrap(),
            generated.certificate_der
        );
        assert_eq!(fs::read(&target_key).unwrap(), generated.private_key);
        assert!(outcome.certificate_backup.is_some());
        assert!(outcome.private_key_backup.is_some());
        assert_eq!(outcome.info.application_uris, vec!["urn:test:server"]);
        let _ = fs::remove_dir_all(directory);
    }

    #[test]
    fn mismatched_application_uri_does_not_overwrite_target() {
        let directory = temp_dir("uri");
        let source_certificate = directory.join("other.der");
        let source_key = directory.join("other.key");
        let target_certificate = directory.join("server.der");
        let target_key = directory.join("server.key");
        let spec =
            CertificateSpec::for_server("opc.tcp://127.0.0.1:4840", "urn:test:server").unwrap();
        let other =
            CertificateSpec::for_server("opc.tcp://127.0.0.1:4840", "urn:test:other").unwrap();
        let generated = generate_self_signed(&other).unwrap();
        fs::write(&source_certificate, &generated.certificate_der).unwrap();
        fs::write(&source_key, &generated.private_key).unwrap();
        fs::write(&target_certificate, b"old-cert").unwrap();
        fs::write(&target_key, b"old-key").unwrap();

        let error = import_signed_certificate(
            &source_certificate,
            &source_key,
            &target_certificate,
            &target_key,
            &spec,
            "opc.tcp://127.0.0.1:4840",
        )
        .unwrap_err();

        assert!(format!("{error:#}").contains("Application URI"));
        assert_eq!(fs::read(&target_certificate).unwrap(), b"old-cert");
        assert_eq!(fs::read(&target_key).unwrap(), b"old-key");
        let _ = fs::remove_dir_all(directory);
    }
}
