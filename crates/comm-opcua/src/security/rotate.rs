//! 服务端叶子证书轮换。
//!
//! 只换叶子证书，不动根 CA 与 `trust_list`：有 `pki/ca/ca.der` + `ca.key` 时用
//! OpenSSL 以现有 CA 签发新叶子（客户端信任链不变）；没有 CA 时退回自签名，
//! 并明确提示客户端需要重新信任新证书。旧证书/私钥先备份，写盘失败自动恢复。

use super::ca::{LocalCa, issue_leaf, load_local_ca};
use crate::security::{
    CertificateInfo, CertificateSpec, GeneratedCertificate, SecuritySettings, generate_self_signed,
    inspect, inspect_file, validate_time, write_generated,
};
use anyhow::{Context, Result, ensure};
use std::{
    fs,
    path::{Path, PathBuf},
    process::id,
    time::{SystemTime, UNIX_EPOCH},
};

/// 轮换方式。
#[derive(Clone, Debug, PartialEq)]
pub enum RotationMode {
    /// 用现有根 CA 签发新叶子，客户端信任链不变。
    ///
    /// `LocalCa` 内含 `CertificateInfo`（体积明显大于 `SelfSigned` 单元变体），
    /// 装箱避免整个 `RotationMode`（以及持有它的 `RotationPlan`/`RotationOutcome`）
    /// 按最大变体分配。
    CaSigned { ca: Box<LocalCa> },
    /// 没有根 CA 时生成自签名叶子；客户端需要重新信任新证书。
    SelfSigned,
}

impl RotationMode {
    pub fn label(&self) -> &'static str {
        match self {
            Self::CaSigned { .. } => "根 CA 签发（信任链不变）",
            Self::SelfSigned => "自签名（客户端需重新信任）",
        }
    }
}

/// 一次轮换的计划：目标路径、方式和证书描述。
#[derive(Clone, Debug)]
pub struct RotationPlan {
    pub certificate_path: PathBuf,
    pub private_key_path: PathBuf,
    pub mode: RotationMode,
    pub spec: CertificateSpec,
}

/// 轮换结果；备份路径可用于回滚。
#[derive(Clone, Debug)]
pub struct RotationOutcome {
    pub mode: RotationMode,
    pub certificate_path: PathBuf,
    pub private_key_path: PathBuf,
    pub certificate_backup: PathBuf,
    pub private_key_backup: PathBuf,
    pub new_info: CertificateInfo,
}

/// 规划服务端叶子轮换：优先使用 `pki/ca/` 下的根 CA。
pub fn plan_server_rotation(
    security: &SecuritySettings,
    endpoint: &str,
    application_uri: &str,
) -> Result<RotationPlan> {
    ensure!(
        security.is_secure(),
        "安全策略为 None，不存在需要轮换的叶子证书"
    );
    let certificate_path = security
        .certificate
        .as_deref()
        .context("未配置 security.certificate，无法轮换")?;
    let private_key_path = security
        .private_key
        .as_deref()
        .context("未配置 security.private_key，无法轮换")?;
    ensure!(
        certificate_path.is_file(),
        "当前证书不存在: {}；请先初始化",
        certificate_path.display()
    );
    ensure!(
        private_key_path.is_file(),
        "当前私钥不存在: {}；请先初始化",
        private_key_path.display()
    );

    let current = inspect_file(certificate_path)
        .with_context(|| format!("读取当前证书失败: {}", certificate_path.display()))?;
    let mut spec =
        CertificateSpec::for_server(endpoint, application_uri).context("构造轮换证书描述失败")?;
    if let Some(common_name) = current
        .subject_common_name
        .as_deref()
        .filter(|name| !name.trim().is_empty())
    {
        spec.common_name = common_name.to_owned();
    }

    let pki_dir = certificate_path.parent().unwrap_or_else(|| Path::new("."));
    let mode = match load_local_ca(pki_dir)? {
        Some(ca) => RotationMode::CaSigned { ca: Box::new(ca) },
        None => RotationMode::SelfSigned,
    };

    Ok(RotationPlan {
        certificate_path: certificate_path.to_path_buf(),
        private_key_path: private_key_path.to_path_buf(),
        mode,
        spec,
    })
}

/// 执行轮换：先备份旧文件，再生成并原子替换；失败时恢复原文件。
pub fn rotate_server_leaf(plan: &RotationPlan) -> Result<RotationOutcome> {
    let generated = generate_new_leaf(plan)?;
    let new_info = inspect(&generated.certificate_der).context("解析轮换后的证书失败")?;
    validate_time(&new_info).context("轮换后的证书有效期异常")?;

    let certificate_backup = backup_file(&plan.certificate_path)?;
    let private_key_backup = backup_file(&plan.private_key_path)?;

    if let Err(error) = write_generated(
        &plan.certificate_path,
        &plan.private_key_path,
        &generated,
        true,
    ) {
        // 证书可能已经替换、私钥还没写；两份都从备份恢复，避免留下不匹配的一对。
        let restore_certificate = fs::copy(&certificate_backup, &plan.certificate_path);
        let restore_key = fs::copy(&private_key_backup, &plan.private_key_path);
        if restore_certificate.is_err() || restore_key.is_err() {
            return Err(error).context(format!(
                "轮换写盘失败，且恢复失败；请手动用备份恢复: {} / {}",
                certificate_backup.display(),
                private_key_backup.display()
            ));
        }
        return Err(error).context("轮换写盘失败，已恢复原证书与私钥");
    }

    Ok(RotationOutcome {
        mode: plan.mode.clone(),
        certificate_path: plan.certificate_path.clone(),
        private_key_path: plan.private_key_path.clone(),
        certificate_backup,
        private_key_backup,
        new_info,
    })
}

fn generate_new_leaf(plan: &RotationPlan) -> Result<GeneratedCertificate> {
    match &plan.mode {
        RotationMode::SelfSigned => {
            generate_self_signed(&plan.spec).context("生成自签名轮换证书失败")
        }
        RotationMode::CaSigned { ca } => issue_leaf(ca, &plan.spec),
    }
}

fn backup_file(path: &Path) -> Result<PathBuf> {
    ensure!(path.is_file(), "备份目标不存在: {}", path.display());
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
    Ok(backup)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::security::{CertificateSpec, generate_self_signed, write_generated};
    use std::{
        process::Command,
        time::{SystemTime, UNIX_EPOCH},
    };

    fn temp_dir(name: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("系统时间应晚于 UNIX_EPOCH")
            .as_nanos();
        let path = std::env::temp_dir().join(format!("opcua-rotate-{name}-{}-{nanos}", id()));
        fs::create_dir_all(&path).expect("创建临时目录失败");
        path
    }

    fn openssl_available() -> bool {
        Command::new("openssl")
            .arg("version")
            .output()
            .is_ok_and(|output| output.status.success())
    }

    fn security_at(directory: &Path, policy: &str) -> SecuritySettings {
        SecuritySettings {
            policy: crate::security::SecurityPolicy::parse(policy).unwrap(),
            mode: crate::security::SecurityMode::SignAndEncrypt,
            certificate: Some(directory.join("server.der")),
            private_key: Some(directory.join("server.key")),
            ..SecuritySettings::default()
        }
    }

    fn write_current(directory: &Path) -> CertificateInfo {
        let spec =
            CertificateSpec::for_server("opc.tcp://127.0.0.1:4840", "urn:test:server").unwrap();
        let generated = generate_self_signed(&spec).unwrap();
        write_generated(
            &directory.join("server.der"),
            &directory.join("server.key"),
            &generated,
            false,
        )
        .unwrap();
        inspect(&generated.certificate_der).unwrap()
    }

    #[test]
    fn self_signed_rotation_backs_up_and_changes_certificate() {
        let directory = temp_dir("self");
        let before = write_current(&directory);
        let plan = plan_server_rotation(
            &security_at(&directory, "Basic256Sha256"),
            "opc.tcp://127.0.0.1:4840",
            "urn:test:server",
        )
        .unwrap();
        assert_eq!(plan.mode, RotationMode::SelfSigned);

        let outcome = rotate_server_leaf(&plan).unwrap();
        assert!(outcome.certificate_backup.is_file());
        assert!(outcome.private_key_backup.is_file());
        assert_ne!(
            outcome.new_info.sha256_fingerprint,
            before.sha256_fingerprint
        );
        let current = inspect_file(&directory.join("server.der")).unwrap();
        assert_eq!(
            current.sha256_fingerprint,
            outcome.new_info.sha256_fingerprint
        );

        let _ = fs::remove_dir_all(directory);
    }

    #[test]
    fn incomplete_ca_files_are_rejected_instead_of_falling_back() {
        let directory = temp_dir("incomplete-ca");
        write_current(&directory);
        let ca_dir = directory.join("ca");
        fs::create_dir_all(&ca_dir).unwrap();
        fs::write(ca_dir.join("ca.der"), b"placeholder").unwrap();

        let error = plan_server_rotation(
            &security_at(&directory, "Basic256Sha256"),
            "opc.tcp://127.0.0.1:4840",
            "urn:test:server",
        )
        .unwrap_err();
        assert!(error.to_string().contains("根 CA 文件不完整"), "{error}");
        let _ = fs::remove_dir_all(directory);
    }

    #[test]
    fn ca_signed_rotation_keeps_issuer_when_openssl_available() {
        if !openssl_available() {
            return;
        }
        let directory = temp_dir("ca");
        write_current(&directory);
        let ca_dir = directory.join("ca");
        fs::create_dir_all(&ca_dir).unwrap();
        let mut ca_spec = CertificateSpec::for_client("urn:test:ca");
        ca_spec.common_name = "ca".into();
        let ca = generate_self_signed(&ca_spec).unwrap();
        fs::write(ca_dir.join("ca.der"), &ca.certificate_der).unwrap();
        fs::write(ca_dir.join("ca.key"), &ca.private_key).unwrap();

        let plan = plan_server_rotation(
            &security_at(&directory, "Basic256Sha256"),
            "opc.tcp://127.0.0.1:4840",
            "urn:test:server",
        )
        .unwrap();
        assert!(
            matches!(plan.mode, RotationMode::CaSigned { .. }),
            "{:?}",
            plan.mode
        );

        let outcome = rotate_server_leaf(&plan).unwrap();
        assert!(!outcome.new_info.self_signed, "轮换后应为 CA 签发");
        assert_eq!(outcome.new_info.issuer_common_name.as_deref(), Some("ca"));
        let current = inspect(&fs::read(directory.join("server.der")).unwrap()).unwrap();
        assert_eq!(
            current.sha256_fingerprint,
            outcome.new_info.sha256_fingerprint
        );

        let _ = fs::remove_dir_all(directory);
    }
}
