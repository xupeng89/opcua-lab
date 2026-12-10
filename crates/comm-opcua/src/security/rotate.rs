//! 服务端叶子证书轮换。
//!
//! 只换叶子证书，不动根 CA 与 `trust_list`：有 `pki/ca/ca.der` + `ca.key` 时用
//! OpenSSL 以现有 CA 签发新叶子（客户端信任链不变）；没有 CA 时退回自签名，
//! 并明确提示客户端需要重新信任新证书。旧证书/私钥先备份，写盘失败自动恢复。

use crate::security::{
    CertificateInfo, CertificateSpec, GeneratedCertificate, SecuritySettings, generate_self_signed,
    inspect, inspect_file, validate_time, write_generated,
};
use anyhow::{Context, Result, bail, ensure};
use std::{
    ffi::OsString,
    fs,
    path::{Path, PathBuf},
    process::{Command, id},
    time::{SystemTime, UNIX_EPOCH},
};

/// 轮换方式。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RotationMode {
    /// 用现有根 CA 签发新叶子，客户端信任链不变。
    CaSigned {
        ca_certificate: PathBuf,
        ca_private_key: PathBuf,
    },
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
    let ca_dir = pki_dir.join("ca");
    let ca_certificate = [ca_dir.join("ca.der"), ca_dir.join("ca.pem")]
        .into_iter()
        .find(|path| path.is_file());
    let ca_private_key = [ca_dir.join("ca.key"), ca_dir.join("ca-key.pem")]
        .into_iter()
        .find(|path| path.is_file());

    let mode = match (ca_certificate, ca_private_key) {
        (Some(ca_certificate), Some(ca_private_key)) => {
            // 先确认 CA 证书能解析，避免签发到一半才发现文件是坏的。
            inspect_file(&ca_certificate)
                .with_context(|| format!("根 CA 证书不可用: {}", ca_certificate.display()))?;
            RotationMode::CaSigned {
                ca_certificate,
                ca_private_key,
            }
        }
        (None, None) => RotationMode::SelfSigned,
        _ => bail!(
            "根 CA 文件不完整：{} 下需要同时存在 ca.der/ca.pem 与 ca.key；\
             修复后再轮换，或删除 CA 文件改为自签名轮换",
            ca_dir.display()
        ),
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
        RotationMode::CaSigned {
            ca_certificate,
            ca_private_key,
        } => generate_ca_signed(plan, ca_certificate, ca_private_key),
    }
}

/// 用 OpenSSL 生成新私钥/CSR，并由现有 CA 签发 DER 叶子证书。
///
/// 项目本身已把 `openssl` 列为开发证书前置依赖；这里不拼 shell，参数直接传给
/// `Command`，临时文件集中在一个 0700 临时目录里，结束后删除。
fn generate_ca_signed(
    plan: &RotationPlan,
    ca_certificate: &Path,
    ca_private_key: &Path,
) -> Result<GeneratedCertificate> {
    let workspace = TempDir::new()?;
    let key_path = workspace.path().join("leaf.key");
    let csr_path = workspace.path().join("leaf.csr");
    let ext_path = workspace.path().join("leaf.ext");
    let cert_path = workspace.path().join("leaf.der");

    let subject = format!(
        "/C={}/O={}/CN={}",
        plan.spec.country, plan.spec.organization, plan.spec.common_name
    );
    run_openssl([
        "req".into(),
        "-new".into(),
        "-batch".into(),
        "-newkey".into(),
        format!("rsa:{}", plan.spec.key_bits).into(),
        "-nodes".into(),
        "-keyout".into(),
        key_path.clone().into_os_string(),
        "-out".into(),
        csr_path.clone().into_os_string(),
        "-subj".into(),
        subject.into(),
        "-sha256".into(),
    ])?;

    fs::write(&ext_path, san_extension(&plan.spec))
        .with_context(|| format!("写入临时 SAN 扩展失败: {}", ext_path.display()))?;

    let ca_dir = ca_certificate.parent().unwrap_or_else(|| Path::new("."));
    let serial_path = ca_dir.join("ca.srl");
    let mut arguments: Vec<OsString> = vec![
        "x509".into(),
        "-req".into(),
        "-in".into(),
        csr_path.into_os_string(),
        "-CA".into(),
        ca_certificate.to_path_buf().into_os_string(),
        "-CAkey".into(),
        ca_private_key.to_path_buf().into_os_string(),
        "-CAserial".into(),
        serial_path.clone().into_os_string(),
        "-out".into(),
        cert_path.clone().into_os_string(),
        "-outform".into(),
        "DER".into(),
        "-days".into(),
        plan.spec.validity_days.to_string().into(),
        "-sha256".into(),
        "-extfile".into(),
        ext_path.into_os_string(),
    ];
    if !serial_path.is_file() {
        arguments.push("-CAcreateserial".into());
    }
    run_openssl(arguments)?;

    let certificate_der = fs::read(&cert_path)
        .with_context(|| format!("读取新签发证书失败: {}", cert_path.display()))?;
    let private_key =
        fs::read(&key_path).with_context(|| format!("读取新私钥失败: {}", key_path.display()))?;

    let certificate_public = run_openssl([
        "x509".into(),
        "-inform".into(),
        "DER".into(),
        "-in".into(),
        cert_path.into_os_string(),
        "-noout".into(),
        "-pubkey".into(),
    ])?;
    let private_public = run_openssl([
        "pkey".into(),
        "-in".into(),
        key_path.into_os_string(),
        "-pubout".into(),
    ])?;
    ensure!(
        certificate_public.stdout == private_public.stdout,
        "新证书与私钥不匹配，未覆盖现有文件"
    );

    Ok(GeneratedCertificate {
        certificate_der,
        private_key,
    })
}

fn san_extension(spec: &CertificateSpec) -> String {
    let mut names = Vec::new();
    names.extend(spec.dns_names.iter().map(|dns| format!("DNS:{dns}")));
    names.extend(
        spec.ip_addresses
            .iter()
            .map(|address| format!("IP:{address}")),
    );
    names.push(format!("URI:{}", spec.application_uri));
    format!(
        "subjectAltName = {}\n\
         basicConstraints = critical,CA:FALSE\n\
         keyUsage = critical,digitalSignature,nonRepudiation,keyEncipherment,dataEncipherment\n\
         extendedKeyUsage = serverAuth,clientAuth\n",
        names.join(",")
    )
}

fn run_openssl(arguments: impl IntoIterator<Item = OsString>) -> Result<std::process::Output> {
    let arguments = arguments.into_iter().collect::<Vec<_>>();
    let output = Command::new("openssl")
        .args(&arguments)
        .output()
        .map_err(|error| {
            anyhow::anyhow!(
                "无法执行 openssl（根 CA 签发轮换证书需要它）: {error}；\
                 也可改用 scripts/rotate-server-cert.sh"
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

struct TempDir(PathBuf);

impl TempDir {
    fn new() -> Result<Self> {
        let path = std::env::temp_dir().join(format!(
            "opcua-rotate-{}-{}",
            id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|elapsed| elapsed.as_nanos())
                .unwrap_or(0)
        ));
        fs::create_dir_all(&path)
            .with_context(|| format!("创建轮换临时目录失败: {}", path.display()))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = fs::set_permissions(&path, fs::Permissions::from_mode(0o700));
        }
        Ok(Self(path))
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::security::{CertificateSpec, generate_self_signed, write_generated};
    use std::time::{SystemTime, UNIX_EPOCH};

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
