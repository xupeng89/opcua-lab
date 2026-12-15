//! 目录式 CSR 审批队列：收件目录里的 CSR 自动校验、签发、归档与审计。
//!
//! 流程：请求方把 CSR 放进 `pki/csr-inbox/`，调用方用配置里已登记的连接身份
//! 调用 [`approve_pending_csrs`]。校验通过后用本地 CA 签发到 `pki/csr-issued/`，
//! 原件归档到 `pki/csr-processed/`；被拒的移到 `pki/csr-rejected/` 并写 `.reason`。
//! 每次处理都会向 `pki/csr-audit.log` 追加一行。

use crate::security::certificate::{dns_name_matches, endpoint_host, is_wildcard_endpoint};
use crate::security::{CertificateInfo, CertificateSpec, LocalCa, sign_csr};
use anyhow::{Context, Result, bail, ensure};
use std::{
    fs,
    net::IpAddr,
    path::{Path, PathBuf},
    time::{SystemTime, UNIX_EPOCH},
};
use x509_parser::{
    certification_request::X509CertificationRequest,
    extensions::{GeneralName, ParsedExtension},
    pem::parse_x509_pem,
    prelude::FromDer,
    public_key::PublicKey,
};

/// 配置里已登记、允许被本地 CA 签发的连接身份。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RegisteredIdentity {
    pub id: String,
    pub application_uri: String,
    /// 例如 `opc.tcp://127.0.0.1:4840`。
    pub endpoint: String,
}

/// 审批选项。
#[derive(Clone, Debug, Default)]
pub struct ApprovalOptions {
    /// 允许覆盖已存在的未过期证书。
    pub force: bool,
}

/// 收件/签发/归档目录与审计日志路径。
#[derive(Clone, Debug)]
pub struct ApprovalPaths {
    pub inbox: PathBuf,
    pub issued: PathBuf,
    pub processed: PathBuf,
    pub rejected: PathBuf,
    pub audit_log: PathBuf,
}

impl ApprovalPaths {
    /// 按现有 `pki/` 布局推导目录。
    pub fn for_pki(pki_dir: &Path) -> Self {
        Self {
            inbox: pki_dir.join("csr-inbox"),
            issued: pki_dir.join("csr-issued"),
            processed: pki_dir.join("csr-processed"),
            rejected: pki_dir.join("csr-rejected"),
            audit_log: pki_dir.join("csr-audit.log"),
        }
    }
}

/// 单个 CSR 的处理结果。
#[derive(Clone, Debug)]
pub enum ApprovalResult {
    Issued {
        identity_id: String,
        certificate_path: PathBuf,
        info: CertificateInfo,
    },
    Rejected {
        reason: String,
    },
}

/// 一次审批中某个 CSR 的结局。
#[derive(Clone, Debug)]
pub struct ApprovalOutcome {
    pub stem: String,
    pub csr_path: PathBuf,
    pub result: ApprovalResult,
}

/// 一次收件目录审批的汇总。
#[derive(Clone, Debug, Default)]
pub struct ApprovalReport {
    pub outcomes: Vec<ApprovalOutcome>,
}

/// 处理收件目录里全部 `.csr`：通过则签发，否则归档到 rejected 并写原因。
///
/// 单个 CSR 失败不会中断其余文件；只有收件目录本身不可用时才返回错误。
pub fn approve_pending_csrs(
    ca: &LocalCa,
    pki_dir: &Path,
    identities: &[RegisteredIdentity],
    options: &ApprovalOptions,
) -> Result<ApprovalReport> {
    let paths = ApprovalPaths::for_pki(pki_dir);
    fs::create_dir_all(&paths.inbox)
        .with_context(|| format!("创建 CSR 收件目录失败: {}", paths.inbox.display()))?;

    let mut entries = fs::read_dir(&paths.inbox)
        .with_context(|| format!("读取 CSR 收件目录失败: {}", paths.inbox.display()))?
        .filter_map(|entry| entry.ok().map(|entry| entry.path()))
        .filter(|path| {
            path.is_file()
                && path
                    .extension()
                    .and_then(|ext| ext.to_str())
                    .is_some_and(|ext| ext.eq_ignore_ascii_case("csr"))
        })
        .collect::<Vec<_>>();
    entries.sort();

    let mut report = ApprovalReport::default();
    for csr_path in entries {
        let stem = csr_path
            .file_stem()
            .and_then(|stem| stem.to_str())
            .unwrap_or("csr")
            .to_owned();
        let outcome = match process_csr(ca, &paths, &stem, &csr_path, identities, options) {
            Ok((identity_id, certificate_path, info)) => {
                let _ = move_into(&csr_path, &paths.processed.join(format!("{stem}.csr")));
                let _ = append_audit(
                    &paths.audit_log,
                    &format!(
                        "ts={} action=ISSUED stem={stem} identity={identity_id} cn=\"{}\" uri=\"{}\" sha256={}",
                        unix_now(),
                        quote_value(info.subject_common_name.as_deref().unwrap_or("")),
                        quote_value(&info.application_uris.join(",")),
                        info.sha256_fingerprint
                    ),
                );
                ApprovalOutcome {
                    stem: stem.clone(),
                    csr_path: csr_path.clone(),
                    result: ApprovalResult::Issued {
                        identity_id,
                        certificate_path,
                        info,
                    },
                }
            }
            Err(error) => {
                let reason = format!("{error:#}");
                let _ = move_into(&csr_path, &paths.rejected.join(format!("{stem}.csr")));
                let _ = fs::create_dir_all(&paths.rejected);
                let _ = fs::write(paths.rejected.join(format!("{stem}.reason")), &reason);
                let _ = append_audit(
                    &paths.audit_log,
                    &format!(
                        "ts={} action=REJECTED stem={stem} reason=\"{}\"",
                        unix_now(),
                        quote_value(&reason)
                    ),
                );
                ApprovalOutcome {
                    stem: stem.clone(),
                    csr_path: csr_path.clone(),
                    result: ApprovalResult::Rejected { reason },
                }
            }
        };
        report.outcomes.push(outcome);
    }
    Ok(report)
}

/// 单个 CSR 的校验与签发；错误字符串即为拒绝原因。
fn process_csr(
    ca: &LocalCa,
    paths: &ApprovalPaths,
    stem: &str,
    csr_path: &Path,
    identities: &[RegisteredIdentity],
    options: &ApprovalOptions,
) -> Result<(String, PathBuf, CertificateInfo)> {
    let bytes =
        fs::read(csr_path).with_context(|| format!("读取 CSR 失败: {}", csr_path.display()))?;
    let facts = inspect_csr(&bytes)?;
    let identity = match_identity(stem, &facts, identities)?;
    ensure!(
        facts
            .application_uris
            .iter()
            .any(|uri| uri == &identity.application_uri),
        "CSR SAN 不包含已登记连接的 ApplicationURI {}（实际: {}）",
        identity.application_uri,
        if facts.application_uris.is_empty() {
            "<无>".to_owned()
        } else {
            facts.application_uris.join(", ")
        }
    );
    ensure!(
        !facts.requests_ca,
        "CSR 请求 basicConstraints CA:TRUE，审批队列只签发叶子证书"
    );
    ensure_endpoint_host(&facts, &identity.endpoint)?;

    let spec = CertificateSpec::for_server(&identity.endpoint, &identity.application_uri)?;
    let target = paths.issued.join(format!("{stem}.der"));
    fs::create_dir_all(&paths.issued)
        .with_context(|| format!("创建签发目录失败: {}", paths.issued.display()))?;
    let existing_valid = existing_certificate_is_current(&target);
    ensure!(
        !existing_valid || options.force,
        "目标证书已存在且未过期: {}（如需覆盖请显式加 --force）",
        target.display()
    );
    let outcome = sign_csr(
        ca,
        csr_path,
        &target,
        &spec,
        options.force || !existing_valid,
    )?;
    Ok((identity.id.clone(), outcome.certificate_path, outcome.info))
}

/// CSR 摘要：解析 + 自签验签后能拿到的全部事实。
struct CsrFacts {
    application_uris: Vec<String>,
    dns_names: Vec<String>,
    ip_addresses: Vec<IpAddr>,
    requests_ca: bool,
    key_bits: usize,
    key_kind: &'static str,
}

fn inspect_csr(bytes: &[u8]) -> Result<CsrFacts> {
    let owned;
    let der: &[u8] = if bytes.starts_with(b"-----BEGIN") {
        let (_, pem) = parse_x509_pem(bytes)
            .map_err(|error| anyhow::anyhow!("CSR PEM 解析失败: {error:?}"))?;
        ensure!(
            pem.label.contains("CERTIFICATE REQUEST"),
            "PEM 标签不是 CERTIFICATE REQUEST: {}",
            pem.label
        );
        owned = pem.contents;
        &owned
    } else {
        bytes
    };

    let (_, csr) = X509CertificationRequest::from_der(der)
        .map_err(|error| anyhow::anyhow!("CSR DER 解析失败: {error}"))?;

    let mut facts = CsrFacts {
        application_uris: Vec::new(),
        dns_names: Vec::new(),
        ip_addresses: Vec::new(),
        requests_ca: false,
        key_bits: 0,
        key_kind: "unknown",
    };

    if let Some(extensions) = csr.requested_extensions() {
        for extension in extensions {
            match extension {
                ParsedExtension::SubjectAlternativeName(san) => {
                    for name in &san.general_names {
                        match name {
                            GeneralName::URI(uri) => facts.application_uris.push((*uri).to_owned()),
                            GeneralName::DNSName(dns) => facts.dns_names.push((*dns).to_owned()),
                            GeneralName::IPAddress(raw) => {
                                if let Some(ip) = parse_ip_san(raw) {
                                    facts.ip_addresses.push(ip);
                                }
                            }
                            _ => {}
                        }
                    }
                }
                ParsedExtension::BasicConstraints(constraints) if constraints.ca => {
                    facts.requests_ca = true;
                }
                _ => {}
            }
        }
    }
    facts.application_uris.sort();
    facts.application_uris.dedup();

    let key = csr
        .certification_request_info
        .subject_pki
        .parsed()
        .context("解析 CSR 公钥失败")?;
    facts.key_bits = key.key_size();
    facts.key_kind = match key {
        PublicKey::RSA(_) => "RSA",
        PublicKey::EC(_) => "EC",
        _ => "unsupported",
    };
    // 先查公钥强度再验签：弱密钥（如 RSA 1024）在验签库中会直接失败，
    // 提前拒绝能给出明确原因。
    ensure!(
        facts.key_kind != "unsupported",
        "CSR 使用了不受支持的公钥算法"
    );
    let minimum_bits = match facts.key_kind {
        "RSA" => 2048,
        "EC" => 256,
        _ => usize::MAX,
    };
    ensure!(
        facts.key_bits >= minimum_bits,
        "CSR 公钥过弱: {} {} 位，要求至少 {minimum_bits} 位",
        facts.key_kind,
        facts.key_bits
    );
    csr.verify_signature().context("CSR 自签名校验失败")?;
    Ok(facts)
}

fn parse_ip_san(raw: &[u8]) -> Option<IpAddr> {
    match raw.len() {
        4 => <[u8; 4]>::try_from(raw).ok().map(IpAddr::from),
        16 => <[u8; 16]>::try_from(raw).ok().map(IpAddr::from),
        _ => None,
    }
}

/// 身份绑定：stem 等于连接 id 时用该连接；否则按 ApplicationURI 唯一匹配。
fn match_identity<'a>(
    stem: &str,
    facts: &CsrFacts,
    identities: &'a [RegisteredIdentity],
) -> Result<&'a RegisteredIdentity> {
    if let Some(identity) = identities.iter().find(|identity| identity.id == stem) {
        return Ok(identity);
    }
    let candidates = identities
        .iter()
        .filter(|identity| facts.application_uris.contains(&identity.application_uri))
        .collect::<Vec<_>>();
    match candidates.as_slice() {
        [] => {
            if facts.application_uris.is_empty() {
                bail!("CSR 缺少 URI SAN，无法匹配已登记连接（stem={stem}）");
            }
            bail!(
                "CSR 的 ApplicationURI 未登记: {}（把 CSR 改名为 <连接ID>.csr 或补登记）",
                facts.application_uris.join(", ")
            );
        }
        [identity] => Ok(identity),
        many => {
            let ids = many
                .iter()
                .map(|identity| identity.id.as_str())
                .collect::<Vec<_>>()
                .join(", ");
            bail!("ApplicationURI 匹配到多个已登记连接（{ids}），请把 CSR 改名为 <连接ID>.csr")
        }
    }
}

/// 目标路径上是否已有一张仍在有效期内的证书。
///
/// 文件不存在、无法解析或已过期都视为“可覆盖”，无需 `--force`。
fn existing_certificate_is_current(path: &Path) -> bool {
    if !path.is_file() {
        return false;
    }
    let Ok(bytes) = fs::read(path) else {
        return false;
    };
    match crate::security::inspect(&bytes) {
        Ok(info) => crate::security::validate_time(&info).is_ok(),
        Err(_) => false,
    }
}

/// endpoint 不是通配地址时，CSR 的 DNS/IP SAN 必须能覆盖该主机。
fn ensure_endpoint_host(facts: &CsrFacts, endpoint: &str) -> Result<()> {
    if is_wildcard_endpoint(endpoint) {
        return Ok(());
    }
    let host = endpoint_host(endpoint)?;
    if let Ok(ip) = host.parse::<IpAddr>() {
        ensure!(
            facts.ip_addresses.contains(&ip),
            "CSR IP SAN 不包含 endpoint 主机 {ip}（实际: {:?}）",
            facts.ip_addresses
        );
        return Ok(());
    }
    ensure!(
        facts
            .dns_names
            .iter()
            .any(|dns| dns_name_matches(dns, &host)),
        "CSR DNS SAN 不包含 endpoint 主机 {host}（实际: {}）",
        facts.dns_names.join(", ")
    );
    Ok(())
}

fn move_into(source: &Path, destination: &Path) -> Result<()> {
    if let Some(parent) = destination.parent() {
        fs::create_dir_all(parent)
            .with_context(|| format!("创建归档目录失败: {}", parent.display()))?;
    }
    if fs::rename(source, destination).is_err() {
        fs::copy(source, destination).with_context(|| {
            format!(
                "归档 CSR 失败: {} -> {}",
                source.display(),
                destination.display()
            )
        })?;
        fs::remove_file(source)
            .with_context(|| format!("删除已归档 CSR 失败: {}", source.display()))?;
    }
    Ok(())
}

fn append_audit(log_path: &Path, line: &str) -> Result<()> {
    use std::io::Write;
    if let Some(parent) = log_path.parent() {
        fs::create_dir_all(parent)?;
    }
    let mut file = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(log_path)
        .with_context(|| format!("打开审计日志失败: {}", log_path.display()))?;
    writeln!(file, "{line}")?;
    Ok(())
}

fn quote_value(value: &str) -> String {
    value
        .chars()
        .map(|character| match character {
            '"' => '\'',
            '\n' | '\r' | '\t' => ' ',
            other => other,
        })
        .collect()
}

fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_secs())
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::security::{create_local_ca, generate_csr, inspect};
    use std::time::{SystemTime, UNIX_EPOCH};

    fn temp_dir(name: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("系统时间应晚于 UNIX_EPOCH")
            .as_nanos();
        let path = std::env::temp_dir().join(format!(
            "opcua-approval-{name}-{}-{nanos}",
            std::process::id()
        ));
        fs::create_dir_all(&path).expect("创建临时目录失败");
        path
    }

    fn openssl_available() -> bool {
        std::process::Command::new("openssl")
            .arg("version")
            .output()
            .is_ok_and(|output| output.status.success())
    }

    fn identity(id: &str, endpoint: &str, uri: &str) -> RegisteredIdentity {
        RegisteredIdentity {
            id: id.to_owned(),
            application_uri: uri.to_owned(),
            endpoint: endpoint.to_owned(),
        }
    }

    /// 生成 CSR 并放入收件目录，返回 (临时目录, pki 目录, CA, CSR 路径)。
    fn setup(name: &str, stem: &str, endpoint: &str, uri: &str) -> (PathBuf, LocalCa, PathBuf) {
        let directory = temp_dir(name);
        let pki = directory.join("pki");
        fs::create_dir_all(&pki).unwrap();
        let ca = create_local_ca(&pki, "Test Root CA", "DTSP", "CN", 365).unwrap();
        let spec = CertificateSpec::for_server(endpoint, uri).unwrap();
        let request = generate_csr(&spec, &directory, stem).unwrap();
        let inbox = ApprovalPaths::for_pki(&pki).inbox;
        fs::create_dir_all(&inbox).unwrap();
        let queued = inbox.join(format!("{stem}.csr"));
        fs::copy(&request.csr_path, &queued).unwrap();
        (directory, ca, queued)
    }

    #[test]
    fn approves_registered_csr_and_archives_it() {
        if !openssl_available() {
            return;
        }
        let (directory, ca, queued) = setup(
            "approve",
            "server",
            "opc.tcp://127.0.0.1:4840",
            "urn:test:server",
        );
        let pki = directory.join("pki");
        let identities = [identity(
            "server",
            "opc.tcp://127.0.0.1:4840",
            "urn:test:server",
        )];
        let report =
            approve_pending_csrs(&ca, &pki, &identities, &ApprovalOptions::default()).unwrap();

        assert_eq!(report.outcomes.len(), 1);
        let outcome = &report.outcomes[0];
        assert_eq!(outcome.stem, "server");
        let ApprovalResult::Issued {
            identity_id,
            certificate_path,
            info,
        } = &outcome.result
        else {
            panic!("应当签发成功，实际: {:?}", outcome.result);
        };
        assert_eq!(identity_id, "server");
        assert_eq!(*certificate_path, pki.join("csr-issued/server.der"));
        assert!(certificate_path.is_file());
        let parsed = inspect(&fs::read(certificate_path).unwrap()).unwrap();
        assert_eq!(parsed, *info);
        assert_eq!(info.issuer_common_name.as_deref(), Some("Test Root CA"));
        assert!(!info.self_signed);

        assert!(!queued.exists(), "原件应移出收件目录");
        assert!(pki.join("csr-processed/server.csr").is_file());
        assert!(!pki.join("csr-rejected/server.csr").exists());

        let audit = fs::read_to_string(pki.join("csr-audit.log")).unwrap();
        let line = audit.lines().last().unwrap();
        assert!(line.contains("action=ISSUED"), "{line}");
        assert!(line.contains("stem=server"), "{line}");
        assert!(line.contains("identity=server"), "{line}");
        assert!(line.contains("uri=\"urn:test:server\""), "{line}");
        assert!(
            line.contains(&format!("sha256={}", info.sha256_fingerprint)),
            "{line}"
        );

        let _ = fs::remove_dir_all(directory);
    }

    fn single_result(report: &ApprovalReport) -> &ApprovalOutcome {
        assert_eq!(report.outcomes.len(), 1, "一次只处理一个 CSR");
        &report.outcomes[0]
    }

    fn rejection_reason(outcome: &ApprovalOutcome) -> &str {
        match &outcome.result {
            ApprovalResult::Rejected { reason } => reason,
            other => panic!("应当被拒，实际: {other:?}"),
        }
    }

    #[test]
    fn rejects_unregistered_csr_and_records_reason_file() {
        if !openssl_available() {
            return;
        }
        let (directory, ca, _) = setup(
            "unregistered",
            "stranger",
            "opc.tcp://127.0.0.1:4840",
            "urn:test:stranger",
        );
        let pki = directory.join("pki");
        let identities = [identity(
            "server",
            "opc.tcp://127.0.0.1:4840",
            "urn:test:server",
        )];
        let report =
            approve_pending_csrs(&ca, &pki, &identities, &ApprovalOptions::default()).unwrap();
        let outcome = single_result(&report);
        let reason = rejection_reason(outcome);
        assert!(reason.contains("未登记"), "{reason}");
        assert!(!pki.join("csr-issued/stranger.der").exists());
        assert!(pki.join("csr-rejected/stranger.csr").is_file());
        let saved = fs::read_to_string(pki.join("csr-rejected/stranger.reason")).unwrap();
        assert_eq!(saved.trim(), reason);
        assert!(!pki.join("csr-inbox/stranger.csr").exists());
        let audit = fs::read_to_string(pki.join("csr-audit.log")).unwrap();
        assert!(audit.contains("action=REJECTED stem=stranger"), "{audit}");
        let _ = fs::remove_dir_all(directory);
    }

    #[test]
    fn rejects_csr_whose_uri_does_not_match_registered_identity() {
        if !openssl_available() {
            return;
        }
        // stem 等于连接 id，但 CSR 的 SAN URI 是另一个值。
        let (directory, ca, _) = setup(
            "uri-mismatch",
            "server",
            "opc.tcp://127.0.0.1:4840",
            "urn:test:impostor",
        );
        let pki = directory.join("pki");
        let identities = [identity(
            "server",
            "opc.tcp://127.0.0.1:4840",
            "urn:test:server",
        )];
        let report =
            approve_pending_csrs(&ca, &pki, &identities, &ApprovalOptions::default()).unwrap();
        let reason = rejection_reason(single_result(&report));
        assert!(reason.contains("urn:test:server"), "{reason}");
        assert!(!pki.join("csr-issued/server.der").exists());
        let _ = fs::remove_dir_all(directory);
    }

    #[test]
    fn rejects_csr_requesting_ca_certificate() {
        if !openssl_available() {
            return;
        }
        let directory = temp_dir("ca-request");
        let pki = directory.join("pki");
        fs::create_dir_all(&pki).unwrap();
        let ca = create_local_ca(&pki, "Test Root CA", "DTSP", "CN", 365).unwrap();
        let inbox = ApprovalPaths::for_pki(&pki).inbox;
        fs::create_dir_all(&inbox).unwrap();

        let key_path = directory.join("ca-req.key");
        let csr_path = directory.join("ca-req.csr");
        let status = std::process::Command::new("openssl")
            .args([
                "req",
                "-new",
                "-batch",
                "-newkey",
                "rsa:2048",
                "-nodes",
                "-keyout",
                key_path.to_str().unwrap(),
                "-out",
                csr_path.to_str().unwrap(),
                "-subj",
                "/C=CN/O=DTSP/CN=server",
                "-addext",
                "subjectAltName=URI:urn:test:server",
                "-addext",
                "basicConstraints=critical,CA:TRUE",
            ])
            .status()
            .unwrap();
        assert!(status.success(), "生成 CA 请求 CSR 失败");
        fs::copy(&csr_path, inbox.join("server.csr")).unwrap();

        let identities = [identity(
            "server",
            "opc.tcp://127.0.0.1:4840",
            "urn:test:server",
        )];
        let report =
            approve_pending_csrs(&ca, &pki, &identities, &ApprovalOptions::default()).unwrap();
        let reason = rejection_reason(single_result(&report));
        assert!(reason.contains("CA"), "{reason}");
        assert!(!pki.join("csr-issued/server.der").exists());
        let _ = fs::remove_dir_all(directory);
    }

    #[test]
    fn rejects_weak_rsa_key() {
        if !openssl_available() {
            return;
        }
        let directory = temp_dir("weak-key");
        let pki = directory.join("pki");
        fs::create_dir_all(&pki).unwrap();
        let ca = create_local_ca(&pki, "Test Root CA", "DTSP", "CN", 365).unwrap();
        let mut spec =
            CertificateSpec::for_server("opc.tcp://127.0.0.1:4840", "urn:test:server").unwrap();
        spec.key_bits = 1024;
        let request = generate_csr(&spec, &directory, "server").unwrap();
        let inbox = ApprovalPaths::for_pki(&pki).inbox;
        fs::create_dir_all(&inbox).unwrap();
        fs::copy(&request.csr_path, inbox.join("server.csr")).unwrap();

        let identities = [identity(
            "server",
            "opc.tcp://127.0.0.1:4840",
            "urn:test:server",
        )];
        let report =
            approve_pending_csrs(&ca, &pki, &identities, &ApprovalOptions::default()).unwrap();
        let reason = rejection_reason(single_result(&report));
        assert!(reason.contains("1024"), "{reason}");
        assert!(!pki.join("csr-issued/server.der").exists());
        let _ = fs::remove_dir_all(directory);
    }

    #[test]
    fn rejects_csr_whose_san_does_not_cover_endpoint_host() {
        if !openssl_available() {
            return;
        }
        let (directory, ca, _) = setup(
            "host-mismatch",
            "server",
            "opc.tcp://127.0.0.1:4840",
            "urn:test:server",
        );
        let pki = directory.join("pki");
        let identities = [identity(
            "server",
            "opc.tcp://plc.example:4840",
            "urn:test:server",
        )];
        let report =
            approve_pending_csrs(&ca, &pki, &identities, &ApprovalOptions::default()).unwrap();
        let reason = rejection_reason(single_result(&report));
        assert!(reason.contains("plc.example"), "{reason}");
        assert!(!pki.join("csr-issued/server.der").exists());
        let _ = fs::remove_dir_all(directory);
    }

    #[test]
    fn rejects_corrupted_csr() {
        let directory = temp_dir("corrupted");
        let pki = directory.join("pki");
        fs::create_dir_all(&pki).unwrap();
        let ca = create_local_ca(&pki, "Test Root CA", "DTSP", "CN", 365).unwrap();
        let inbox = ApprovalPaths::for_pki(&pki).inbox;
        fs::create_dir_all(&inbox).unwrap();
        fs::write(inbox.join("server.csr"), b"not a csr").unwrap();
        let identities = [identity(
            "server",
            "opc.tcp://127.0.0.1:4840",
            "urn:test:server",
        )];
        let report =
            approve_pending_csrs(&ca, &pki, &identities, &ApprovalOptions::default()).unwrap();
        let reason = rejection_reason(single_result(&report));
        assert!(reason.contains("CSR"), "{reason}");
        assert!(pki.join("csr-rejected/server.csr").is_file());
        let _ = fs::remove_dir_all(directory);
    }

    #[test]
    fn rejects_duplicate_valid_certificate_unless_forced() {
        if !openssl_available() {
            return;
        }
        let (directory, ca, queued) = setup(
            "duplicate",
            "server",
            "opc.tcp://127.0.0.1:4840",
            "urn:test:server",
        );
        let pki = directory.join("pki");
        let identities = [identity(
            "server",
            "opc.tcp://127.0.0.1:4840",
            "urn:test:server",
        )];
        let report =
            approve_pending_csrs(&ca, &pki, &identities, &ApprovalOptions::default()).unwrap();
        assert!(matches!(
            single_result(&report).result,
            ApprovalResult::Issued { .. }
        ));
        let first_fingerprint = inspect(&fs::read(pki.join("csr-issued/server.der")).unwrap())
            .unwrap()
            .sha256_fingerprint;

        // 再次投递同一 CSR：目标证书未过期，拒绝。
        fs::copy(pki.join("csr-processed/server.csr"), &queued).unwrap();
        let report =
            approve_pending_csrs(&ca, &pki, &identities, &ApprovalOptions::default()).unwrap();
        let reason = rejection_reason(single_result(&report));
        assert!(reason.contains("已存在"), "{reason}");
        assert_eq!(
            inspect(&fs::read(pki.join("csr-issued/server.der")).unwrap())
                .unwrap()
                .sha256_fingerprint,
            first_fingerprint,
            "拒绝时不应改动已有证书"
        );

        // --force 允许覆盖。
        fs::copy(pki.join("csr-processed/server.csr"), &queued).unwrap();
        let report =
            approve_pending_csrs(&ca, &pki, &identities, &ApprovalOptions { force: true }).unwrap();
        assert!(matches!(
            single_result(&report).result,
            ApprovalResult::Issued { .. }
        ));
        assert!(pki.join("csr-processed/server.csr").is_file());
        let _ = fs::remove_dir_all(directory);
    }

    #[test]
    fn overwrites_unusable_existing_certificate_without_force() {
        if !openssl_available() {
            return;
        }
        let (directory, ca, _) = setup(
            "stale-file",
            "server",
            "opc.tcp://127.0.0.1:4840",
            "urn:test:server",
        );
        let pki = directory.join("pki");
        let issued_dir = pki.join("csr-issued");
        fs::create_dir_all(&issued_dir).unwrap();
        fs::write(issued_dir.join("server.der"), b"stale").unwrap();

        let identities = [identity(
            "server",
            "opc.tcp://127.0.0.1:4840",
            "urn:test:server",
        )];
        let report =
            approve_pending_csrs(&ca, &pki, &identities, &ApprovalOptions::default()).unwrap();
        assert!(matches!(
            single_result(&report).result,
            ApprovalResult::Issued { .. }
        ));
        let info = inspect(&fs::read(issued_dir.join("server.der")).unwrap()).unwrap();
        assert_eq!(info.issuer_common_name.as_deref(), Some("Test Root CA"));
        let _ = fs::remove_dir_all(directory);
    }

    #[test]
    fn rejects_ambiguous_uri_and_accepts_der_and_continues_batch() {
        if !openssl_available() {
            return;
        }
        let directory = temp_dir("batch");
        let pki = directory.join("pki");
        fs::create_dir_all(&pki).unwrap();
        let ca = create_local_ca(&pki, "Test Root CA", "DTSP", "CN", 365).unwrap();
        let inbox = ApprovalPaths::for_pki(&pki).inbox;
        fs::create_dir_all(&inbox).unwrap();

        // 两个连接共用同一 ApplicationURI：按 URI 匹配有歧义，必须按 stem 命名。
        let shared =
            CertificateSpec::for_server("opc.tcp://127.0.0.1:4840", "urn:test:shared").unwrap();
        let shared_request = generate_csr(&shared, &directory, "rename-me").unwrap();
        fs::copy(&shared_request.csr_path, inbox.join("rename-me.csr")).unwrap();

        // 正常 CSR 转成 DER 后投递，验证 DER 也被接受且不影响同批其它文件。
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
        fs::copy(&der_csr, inbox.join("server.csr")).unwrap();

        let identities = [
            identity("server", "opc.tcp://127.0.0.1:4840", "urn:test:server"),
            identity("a", "opc.tcp://127.0.0.1:4841", "urn:test:shared"),
            identity("b", "opc.tcp://127.0.0.1:4842", "urn:test:shared"),
        ];
        let report =
            approve_pending_csrs(&ca, &pki, &identities, &ApprovalOptions::default()).unwrap();
        assert_eq!(report.outcomes.len(), 2);
        assert_eq!(report.outcomes[0].stem, "rename-me");
        let reason = rejection_reason(&report.outcomes[0]);
        assert!(reason.contains("多个"), "{reason}");
        assert_eq!(report.outcomes[1].stem, "server");
        assert!(matches!(
            report.outcomes[1].result,
            ApprovalResult::Issued { .. }
        ));
        assert!(pki.join("csr-issued/server.der").is_file());
        let _ = fs::remove_dir_all(directory);
    }
}
