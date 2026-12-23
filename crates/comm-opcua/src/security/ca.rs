//! 本地根 CA：创建、加载、签发叶子证书与导出 CSR。
//!
//! 布局与 `scripts/gen-dev-certs.sh` 保持一致：`pki/ca/ca.der`、`ca.key`、`ca.pem`。
//! 创建 CA 必须显式调用，绝不覆盖已有文件；签发叶子复用 OpenSSL，私钥写盘 `0600`。

use crate::security::{
    CertificateInfo, CertificateSpec, GeneratedCertificate, inspect, inspect_file,
    validate_application_uri, validate_key_pair, validate_time, write_generated,
};
use anyhow::{Context, Result, bail, ensure};
use std::{
    fs,
    path::{Path, PathBuf},
};

use super::openssl::{self, TempDir};

/// 已加载的本地根 CA。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LocalCa {
    pub certificate_path: PathBuf,
    pub private_key_path: PathBuf,
    pub info: CertificateInfo,
}

/// 一次 CSR 导出结果。
#[derive(Clone, Debug)]
pub struct CsrOutcome {
    pub csr_path: PathBuf,
    pub private_key_path: PathBuf,
    pub spec: CertificateSpec,
}

/// 本地 CA 对 CSR 的签发结果；不包含私钥，私钥始终留在请求方。
#[derive(Clone, Debug)]
pub struct SignedCsrOutcome {
    pub certificate_path: PathBuf,
    pub info: CertificateInfo,
}

/// 加载 `pki/ca` 下的根 CA；不存在时返回 `None`，文件不完整时报错。
pub fn load_local_ca(pki_dir: &Path) -> Result<Option<LocalCa>> {
    let ca_dir = pki_dir.join("ca");
    let certificate = [ca_dir.join("ca.der"), ca_dir.join("ca.pem")]
        .into_iter()
        .find(|path| path.is_file());
    let private_key = [ca_dir.join("ca.key"), ca_dir.join("ca-key.pem")]
        .into_iter()
        .find(|path| path.is_file());

    match (certificate, private_key) {
        (None, None) => Ok(None),
        (Some(certificate), Some(private_key)) => {
            let info = inspect_file(&certificate)
                .with_context(|| format!("根 CA 证书不可用: {}", certificate.display()))?;
            let certificate_bytes = fs::read(&certificate)
                .with_context(|| format!("读取根 CA 证书失败: {}", certificate.display()))?;
            let key_bytes = fs::read(&private_key)
                .with_context(|| format!("读取根 CA 私钥失败: {}", private_key.display()))?;
            validate_key_pair(&certificate_bytes, &key_bytes).context("根 CA 证书与私钥不匹配")?;
            Ok(Some(LocalCa {
                certificate_path: certificate,
                private_key_path: private_key,
                info,
            }))
        }
        _ => bail!(
            "根 CA 文件不完整：{} 下需要同时存在 ca.der/ca.pem 与 ca.key",
            ca_dir.display()
        ),
    }
}

/// 创建本地根 CA（自签名、CA:TRUE）。已存在任一文件时拒绝覆盖。
pub fn create_local_ca(
    pki_dir: &Path,
    common_name: &str,
    organization: &str,
    country: &str,
    validity_days: u16,
) -> Result<LocalCa> {
    ensure!(!common_name.trim().is_empty(), "根 CA 的 CN 不能为空");
    ensure!(
        (1..=3650).contains(&validity_days),
        "根 CA 有效期必须在 1..=3650 天之间"
    );

    let ca_dir = pki_dir.join("ca");
    for path in [
        ca_dir.join("ca.der"),
        ca_dir.join("ca.pem"),
        ca_dir.join("ca.key"),
    ] {
        ensure!(
            !path.exists(),
            "根 CA 文件已存在，拒绝覆盖: {}（如需重建请先手工备份/删除）",
            path.display()
        );
    }

    let workspace = TempDir::new()?;
    let key_path = workspace.path().join("ca.key");
    let pem_path = workspace.path().join("ca.pem");
    let der_path = workspace.path().join("ca.der");
    let subject = format!("/C={country}/O={organization}/CN={common_name}");

    openssl::run([
        "req".into(),
        "-x509".into(),
        "-batch".into(),
        "-newkey".into(),
        "rsa:2048".into(),
        "-nodes".into(),
        "-sha256".into(),
        "-days".into(),
        validity_days.to_string().into(),
        "-keyout".into(),
        key_path.clone().into_os_string(),
        "-out".into(),
        pem_path.clone().into_os_string(),
        "-subj".into(),
        subject.into(),
        "-addext".into(),
        "basicConstraints=critical,CA:TRUE".into(),
        "-addext".into(),
        "keyUsage=critical,keyCertSign,cRLSign".into(),
        "-addext".into(),
        "subjectKeyIdentifier=hash".into(),
    ])?;
    openssl::run([
        "x509".into(),
        "-in".into(),
        pem_path.clone().into_os_string(),
        "-outform".into(),
        "DER".into(),
        "-out".into(),
        der_path.clone().into_os_string(),
    ])?;

    let certificate_der = fs::read(&der_path)
        .with_context(|| format!("读取新根 CA 证书失败: {}", der_path.display()))?;
    let private_key = fs::read(&key_path)
        .with_context(|| format!("读取新根 CA 私钥失败: {}", key_path.display()))?;
    validate_key_pair(&certificate_der, &private_key).context("根 CA 证书与私钥不匹配")?;
    let info = inspect(&certificate_der).context("解析新根 CA 证书失败")?;
    validate_time(&info).context("新根 CA 有效期异常")?;

    write_generated(
        &ca_dir.join("ca.der"),
        &ca_dir.join("ca.key"),
        &GeneratedCertificate {
            certificate_der: certificate_der.clone(),
            private_key,
        },
        false,
    )
    .context("写入根 CA 失败")?;
    fs::copy(&pem_path, ca_dir.join("ca.pem"))
        .with_context(|| format!("写入根 CA PEM 失败: {}", ca_dir.display()))?;

    Ok(LocalCa {
        certificate_path: ca_dir.join("ca.der"),
        private_key_path: ca_dir.join("ca.key"),
        info,
    })
}

/// 给出 `openssl x509 -CA` 可用的 PEM 证书路径。
///
/// macOS 自带的 LibreSSL 不接受 DER 格式的 `-CA`，会报
/// `Expecting: TRUSTED CERTIFICATE`，因此：
/// 1. 同目录 `ca.pem` 存在且指纹与当前 CA 一致时直接复用；
/// 2. 证书本身就是 PEM 时直接用；
/// 3. 否则把 DER 转换成临时 PEM。
///
/// 这样不依赖 Homebrew OpenSSL。
fn ca_certificate_pem(ca: &LocalCa, workspace: &TempDir) -> Result<PathBuf> {
    if let Some(parent) = ca.certificate_path.parent() {
        let sibling = parent.join("ca.pem");
        if sibling.is_file()
            && inspect_file(&sibling)
                .map(|info| info.sha256_fingerprint == ca.info.sha256_fingerprint)
                .unwrap_or(false)
        {
            return Ok(sibling);
        }
    }
    let certificate_bytes = fs::read(&ca.certificate_path)
        .with_context(|| format!("读取根 CA 证书失败: {}", ca.certificate_path.display()))?;
    if certificate_bytes.starts_with(b"-----BEGIN") {
        return Ok(ca.certificate_path.clone());
    }
    let pem_path = workspace.path().join("ca-converted.pem");
    openssl::run([
        "x509".into(),
        "-inform".into(),
        "DER".into(),
        "-in".into(),
        ca.certificate_path.clone().into_os_string(),
        "-out".into(),
        pem_path.clone().into_os_string(),
    ])
    .context("根 CA 证书 DER 转 PEM 失败")?;
    Ok(pem_path)
}

/// 给出 `openssl x509 -CAkey` 可用的 PEM 私钥路径。
///
/// open62541 的 `create_certificate` 在 DER 证书模式下会同时输出 DER 私钥，
/// 而 macOS 自带的 LibreSSL 不会自动识别 DER 私钥（`-keyform DER` 也不生效），
/// 所以不是 PEM 时先转成临时 PEM。
fn ca_private_key_pem(ca: &LocalCa, workspace: &TempDir) -> Result<PathBuf> {
    let key_bytes = fs::read(&ca.private_key_path)
        .with_context(|| format!("读取根 CA 私钥失败: {}", ca.private_key_path.display()))?;
    if key_bytes.starts_with(b"-----BEGIN") {
        return Ok(ca.private_key_path.clone());
    }
    let pem_path = workspace.path().join("ca-key-converted.pem");
    openssl::run([
        "pkey".into(),
        "-inform".into(),
        "DER".into(),
        "-in".into(),
        ca.private_key_path.clone().into_os_string(),
        "-out".into(),
        pem_path.clone().into_os_string(),
    ])
    .context("根 CA 私钥 DER 转 PEM 失败")?;
    Ok(pem_path)
}

/// 用本地 CA 签发一张叶子证书（证书 + 私钥，DER/PEM 混合返回）。
pub fn issue_leaf(ca: &LocalCa, spec: &CertificateSpec) -> Result<GeneratedCertificate> {
    spec.validate()?;
    let workspace = TempDir::new()?;
    let key_path = workspace.path().join("leaf.key");
    let csr_path = workspace.path().join("leaf.csr");
    let ext_path = workspace.path().join("leaf.ext");
    let cert_path = workspace.path().join("leaf.der");

    openssl::run([
        "req".into(),
        "-new".into(),
        "-batch".into(),
        "-newkey".into(),
        format!("rsa:{}", spec.key_bits).into(),
        "-nodes".into(),
        "-keyout".into(),
        key_path.clone().into_os_string(),
        "-out".into(),
        csr_path.clone().into_os_string(),
        "-subj".into(),
        openssl::subject(spec).into(),
        "-sha256".into(),
    ])?;
    fs::write(&ext_path, openssl::san_extension(spec))
        .with_context(|| format!("写入临时 SAN 扩展失败: {}", ext_path.display()))?;

    let ca_certificate = ca_certificate_pem(ca, &workspace)?;
    let ca_private_key = ca_private_key_pem(ca, &workspace)?;
    let ca_dir = ca
        .certificate_path
        .parent()
        .unwrap_or_else(|| Path::new("."));
    let serial_path = ca_dir.join("ca.srl");
    let mut arguments: Vec<std::ffi::OsString> = vec![
        "x509".into(),
        "-req".into(),
        "-in".into(),
        csr_path.into_os_string(),
        "-CA".into(),
        ca_certificate.into_os_string(),
        "-CAkey".into(),
        ca_private_key.into_os_string(),
        "-CAserial".into(),
        serial_path.clone().into_os_string(),
        "-out".into(),
        cert_path.clone().into_os_string(),
        "-outform".into(),
        "DER".into(),
        "-days".into(),
        spec.validity_days.to_string().into(),
        "-sha256".into(),
        "-extfile".into(),
        ext_path.into_os_string(),
    ];
    if !serial_path.is_file() {
        arguments.push("-CAcreateserial".into());
    }
    openssl::run(arguments)?;

    let certificate_der = fs::read(&cert_path)
        .with_context(|| format!("读取新签发证书失败: {}", cert_path.display()))?;
    let private_key =
        fs::read(&key_path).with_context(|| format!("读取新私钥失败: {}", key_path.display()))?;
    validate_key_pair(&certificate_der, &private_key).context("新证书与私钥不匹配，未写盘")?;
    let info = inspect(&certificate_der).context("解析新签发证书失败")?;
    validate_time(&info).context("新签发证书有效期异常")?;

    Ok(GeneratedCertificate {
        certificate_der,
        private_key,
    })
}

/// 生成 CSR 与对应私钥，供外部 CA 签发。存在于目标目录时拒绝覆盖。
pub fn generate_csr(spec: &CertificateSpec, out_dir: &Path, stem: &str) -> Result<CsrOutcome> {
    spec.validate()?;
    ensure!(
        !stem.trim().is_empty()
            && stem.chars().all(
                |character| character.is_ascii_alphanumeric() || matches!(character, '-' | '_')
            ),
        "CSR 文件名只能包含字母、数字、- 和 _"
    );
    let csr_path = out_dir.join(format!("{stem}.csr"));
    let private_key_path = out_dir.join(format!("{stem}.key"));
    for path in [&csr_path, &private_key_path] {
        ensure!(
            !path.exists(),
            "CSR 或私钥已存在，拒绝覆盖: {}",
            path.display()
        );
    }
    fs::create_dir_all(out_dir)
        .with_context(|| format!("创建 CSR 输出目录失败: {}", out_dir.display()))?;

    let workspace = TempDir::new()?;
    let key_path = workspace.path().join("request.key");
    let request_path = workspace.path().join("request.csr");
    openssl::run([
        "req".into(),
        "-new".into(),
        "-batch".into(),
        "-newkey".into(),
        format!("rsa:{}", spec.key_bits).into(),
        "-nodes".into(),
        "-keyout".into(),
        key_path.clone().into_os_string(),
        "-out".into(),
        request_path.clone().into_os_string(),
        "-subj".into(),
        openssl::subject(spec).into(),
        "-sha256".into(),
        "-addext".into(),
        format!("subjectAltName={}", openssl::san_value(spec)).into(),
    ])?;

    let private_key = fs::read(&key_path)
        .with_context(|| format!("读取 CSR 私钥失败: {}", key_path.display()))?;
    fs::write(&private_key_path, &private_key)
        .with_context(|| format!("写入 CSR 私钥失败: {}", private_key_path.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&private_key_path, fs::Permissions::from_mode(0o600))
            .with_context(|| format!("设置 CSR 私钥权限失败: {}", private_key_path.display()))?;
    }
    fs::copy(&request_path, &csr_path)
        .with_context(|| format!("写入 CSR 失败: {}", csr_path.display()))?;

    Ok(CsrOutcome {
        csr_path,
        private_key_path,
        spec: spec.clone(),
    })
}

/// 用本地 CA 给外部 CSR 签发证书，不读取也不生成请求方私钥。
///
/// 最终证书的 SAN 以 `spec` 为准，而不是复制 CSR 自带扩展，避免请求方
/// 在 CSR 里塞入与当前连接配置不一致的 URI/主机名。签发后仍会解析证书，
/// 校验 Application URI、DNS/IP SAN、有效期和 `CA:FALSE`。
pub fn sign_csr(
    ca: &LocalCa,
    csr_path: &Path,
    certificate_path: &Path,
    spec: &CertificateSpec,
    overwrite: bool,
) -> Result<SignedCsrOutcome> {
    spec.validate()?;
    ensure!(csr_path.is_file(), "CSR 文件不存在: {}", csr_path.display());
    ensure!(
        overwrite || !certificate_path.exists(),
        "证书文件已存在，拒绝覆盖: {}（如需覆盖请显式确认）",
        certificate_path.display()
    );
    ensure!(
        !certificate_path.is_dir(),
        "证书输出路径是目录: {}",
        certificate_path.display()
    );

    let workspace = TempDir::new()?;
    let csr_pem = csr_pem_path(csr_path, &workspace)?;
    openssl::run([
        "req".into(),
        "-in".into(),
        csr_pem.as_os_str().to_owned(),
        "-noout".into(),
        "-verify".into(),
    ])
    .context("CSR 签名校验失败")?;

    let ext_path = workspace.path().join("csr.ext");
    let cert_path = workspace.path().join("signed.der");
    fs::write(&ext_path, openssl::san_extension(spec))
        .with_context(|| format!("写入临时 SAN 扩展失败: {}", ext_path.display()))?;

    let ca_certificate = ca_certificate_pem(ca, &workspace)?;
    let ca_private_key = ca_private_key_pem(ca, &workspace)?;
    let ca_dir = ca
        .certificate_path
        .parent()
        .unwrap_or_else(|| Path::new("."));
    let serial_path = ca_dir.join("ca.srl");
    let mut arguments: Vec<std::ffi::OsString> = vec![
        "x509".into(),
        "-req".into(),
        "-in".into(),
        csr_pem.as_os_str().to_owned(),
        "-CA".into(),
        ca_certificate.into_os_string(),
        "-CAkey".into(),
        ca_private_key.into_os_string(),
        "-CAserial".into(),
        serial_path.clone().into_os_string(),
        "-out".into(),
        cert_path.clone().into_os_string(),
        "-outform".into(),
        "DER".into(),
        "-days".into(),
        spec.validity_days.to_string().into(),
        "-sha256".into(),
        "-extfile".into(),
        ext_path.into_os_string(),
    ];
    if !serial_path.is_file() {
        arguments.push("-CAcreateserial".into());
    }
    openssl::run(arguments)?;

    let certificate_der = fs::read(&cert_path)
        .with_context(|| format!("读取签发证书失败: {}", cert_path.display()))?;
    let info = inspect(&certificate_der).context("解析签发证书失败")?;
    validate_time(&info).context("签发证书有效期异常")?;
    ensure!(!info.is_ca, "签发结果不应是 CA 证书");
    validate_application_uri(&info, &spec.application_uri)?;
    for dns in &spec.dns_names {
        ensure!(
            info.dns_names
                .iter()
                .any(|actual| actual.eq_ignore_ascii_case(dns)),
            "签发证书缺少 DNS SAN {dns}（实际: {:?}）",
            info.dns_names
        );
    }
    for ip in &spec.ip_addresses {
        ensure!(
            info.ip_addresses.contains(ip),
            "签发证书缺少 IP SAN {ip}（实际: {:?}）",
            info.ip_addresses
        );
    }

    if certificate_path.exists() {
        let file_name = certificate_path
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("certificate.der");
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|elapsed| elapsed.as_secs())
            .unwrap_or(0);
        let mut backup = certificate_path.with_file_name(format!("{file_name}.bak.{stamp}"));
        if backup.exists() {
            backup = certificate_path
                .with_file_name(format!("{file_name}.bak.{stamp}-{}", std::process::id()));
        }
        fs::copy(certificate_path, &backup).with_context(|| {
            format!(
                "备份旧证书失败: {} -> {}",
                certificate_path.display(),
                backup.display()
            )
        })?;
    }
    if let Some(parent) = certificate_path.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent)
            .with_context(|| format!("创建证书目录失败: {}", parent.display()))?;
    }
    fs::write(certificate_path, &certificate_der)
        .with_context(|| format!("写入签发证书失败: {}", certificate_path.display()))?;

    Ok(SignedCsrOutcome {
        certificate_path: certificate_path.to_path_buf(),
        info,
    })
}

/// 给出 `openssl req/x509` 可用的 PEM CSR 路径。
///
/// macOS 自带 LibreSSL 不会自动识别 DER CSR（`-inform DER` 对 `x509 -req` 也不生效），
/// 所以不是 PEM 时先转成临时 PEM。
fn csr_pem_path(csr_path: &Path, workspace: &TempDir) -> Result<PathBuf> {
    let bytes =
        fs::read(csr_path).with_context(|| format!("读取 CSR 失败: {}", csr_path.display()))?;
    if bytes.starts_with(b"-----BEGIN") {
        return Ok(csr_path.to_path_buf());
    }
    let pem_path = workspace.path().join("csr-converted.pem");
    openssl::run([
        "req".into(),
        "-inform".into(),
        "DER".into(),
        "-in".into(),
        csr_path.as_os_str().to_owned(),
        "-out".into(),
        pem_path.clone().into_os_string(),
    ])
    .context("CSR DER 转 PEM 失败")?;
    Ok(pem_path)
}

/// 为同步测试生成带时间戳的临时目录。
#[cfg(test)]
fn temp_dir(name: &str) -> PathBuf {
    use std::{
        process,
        time::{SystemTime, UNIX_EPOCH},
    };
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("系统时间应晚于 UNIX_EPOCH")
        .as_nanos();
    let path = std::env::temp_dir().join(format!("opcua-ca-{name}-{}-{nanos}", process::id()));
    fs::create_dir_all(&path).expect("创建临时目录失败");
    path
}

#[cfg(test)]
mod tests {
    use super::*;

    fn openssl_available() -> bool {
        std::process::Command::new("openssl")
            .arg("version")
            .output()
            .is_ok_and(|output| output.status.success())
    }

    #[test]
    fn create_and_load_local_ca() {
        if !openssl_available() {
            return;
        }
        let directory = temp_dir("create");
        let ca = create_local_ca(&directory, "Test Root CA", "DTSP", "CN", 365).unwrap();
        assert!(ca.certificate_path.is_file());
        assert!(ca.private_key_path.is_file());
        assert!(directory.join("ca/ca.pem").is_file());
        assert_eq!(ca.info.subject_common_name.as_deref(), Some("Test Root CA"));

        let loaded = load_local_ca(&directory).unwrap().unwrap();
        assert_eq!(loaded.info.sha256_fingerprint, ca.info.sha256_fingerprint);

        let error = create_local_ca(&directory, "Again", "DTSP", "CN", 365).unwrap_err();
        assert!(error.to_string().contains("拒绝覆盖"), "{error}");
        let _ = fs::remove_dir_all(directory);
    }

    #[test]
    fn issue_leaf_is_signed_by_ca_and_matches_key() {
        if !openssl_available() {
            return;
        }
        let directory = temp_dir("issue");
        let ca = create_local_ca(&directory, "Test Root CA", "DTSP", "CN", 365).unwrap();
        let spec = CertificateSpec::for_client("urn:test:client");
        let leaf = issue_leaf(&ca, &spec).unwrap();
        let info = inspect(&leaf.certificate_der).unwrap();
        assert!(!info.self_signed, "CA 签发的叶子不应是自签名");
        assert_eq!(info.issuer_common_name.as_deref(), Some("Test Root CA"));
        validate_key_pair(&leaf.certificate_der, &leaf.private_key).unwrap();
        let _ = fs::remove_dir_all(directory);
    }

    #[test]
    fn sign_csr_issues_certificate_with_configured_identity() {
        if !openssl_available() {
            return;
        }
        let directory = temp_dir("sign-csr");
        let ca = create_local_ca(&directory, "Test Root CA", "DTSP", "CN", 365).unwrap();
        let spec =
            CertificateSpec::for_server("opc.tcp://127.0.0.1:4840", "urn:test:server").unwrap();
        let request = generate_csr(&spec, &directory, "server").unwrap();
        let certificate = directory.join("server-signed.der");
        let outcome = sign_csr(&ca, &request.csr_path, &certificate, &spec, false).unwrap();
        assert_eq!(outcome.certificate_path, certificate);
        assert!(!outcome.info.self_signed);
        assert!(!outcome.info.is_ca);
        assert_eq!(
            outcome.info.issuer_common_name.as_deref(),
            Some("Test Root CA")
        );
        assert!(
            outcome
                .info
                .application_uris
                .contains(&"urn:test:server".to_owned())
        );
        assert!(
            outcome
                .info
                .ip_addresses
                .contains(&"127.0.0.1".parse().unwrap())
        );
        assert!(request.private_key_path.is_file(), "请求方私钥必须保留");

        let foreign_spec = CertificateSpec::for_client("urn:test:foreign");
        let foreign_request = generate_csr(&foreign_spec, &directory, "foreign").unwrap();
        let foreign_certificate = directory.join("foreign-signed.der");
        let foreign = sign_csr(
            &ca,
            &foreign_request.csr_path,
            &foreign_certificate,
            &spec,
            false,
        )
        .unwrap();
        assert!(
            foreign
                .info
                .application_uris
                .contains(&"urn:test:server".to_owned())
        );
        assert!(
            !foreign
                .info
                .application_uris
                .contains(&"urn:test:foreign".to_owned()),
            "签发时不应复制 CSR 自带的 Application URI"
        );

        let error = sign_csr(&ca, &request.csr_path, &certificate, &spec, false).unwrap_err();
        assert!(error.to_string().contains("拒绝覆盖"), "{error}");
        assert!(sign_csr(&ca, &request.csr_path, &certificate, &spec, true).is_ok());
        let _ = fs::remove_dir_all(directory);
    }

    #[test]
    fn sign_csr_accepts_der_request() {
        if !openssl_available() {
            return;
        }
        let directory = temp_dir("sign-csr-der");
        let ca = create_local_ca(&directory, "Test Root CA", "DTSP", "CN", 365).unwrap();
        let spec =
            CertificateSpec::for_server("opc.tcp://127.0.0.1:4840", "urn:test:server").unwrap();
        let request = generate_csr(&spec, &directory, "server").unwrap();
        let der_csr = directory.join("server-der.csr");
        let status = std::process::Command::new("openssl")
            .args([
                "req",
                "-in",
                request.csr_path.to_str().unwrap(),
                "-outform",
                "DER",
                "-out",
                der_csr.to_str().unwrap(),
            ])
            .status()
            .unwrap();
        assert!(status.success(), "转换 DER CSR 失败");
        assert!(!fs::read(&der_csr).unwrap().starts_with(b"-----BEGIN"));

        let certificate = directory.join("server-signed.der");
        let outcome = sign_csr(&ca, &der_csr, &certificate, &spec, false).unwrap();
        assert!(!outcome.info.self_signed);
        assert_eq!(
            outcome.info.issuer_common_name.as_deref(),
            Some("Test Root CA")
        );
        assert!(
            outcome
                .info
                .application_uris
                .contains(&"urn:test:server".to_owned())
        );
        let _ = fs::remove_dir_all(directory);
    }

    #[test]
    fn csr_exports_key_and_request_without_overwrite() {
        if !openssl_available() {
            return;
        }
        let directory = temp_dir("csr");
        let spec = CertificateSpec::for_client("urn:test:client");
        let outcome = generate_csr(&spec, &directory, "client").unwrap();
        assert!(outcome.csr_path.is_file());
        assert!(outcome.private_key_path.is_file());
        let csr = fs::read_to_string(&outcome.csr_path).unwrap();
        assert!(csr.contains("BEGIN CERTIFICATE REQUEST"));

        let error = generate_csr(&spec, &directory, "client").unwrap_err();
        assert!(error.to_string().contains("拒绝覆盖"), "{error}");
        let _ = fs::remove_dir_all(directory);
    }
}
