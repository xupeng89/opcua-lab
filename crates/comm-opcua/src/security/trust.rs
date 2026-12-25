//! rejected 目录读取与信任提升。
//!
//! 被拒证书是运维线索，不自动信任、不删除原文件。把证书放进 `trust_list` 是一次
//! 显式操作：优先提升签发 CA（签发者与候选证书主题一致），找不到时只能信任单张
//! 叶子证书。写盘复用原子替换，避免半张证书被服务端热重载读到。

use crate::security::{CertificateInfo, inspect, validate_time};
use anyhow::{Context, Result, ensure};
use opcua::crypto::X509;
use std::{
    fs,
    path::{Path, PathBuf},
    process,
};
use x509_parser::{
    pem::parse_x509_pem,
    prelude::{FromDer, X509Certificate},
};

/// 信任一张被拒证书的方式。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TrustMode {
    /// 把签发 CA 放进信任目录；找不到 CA 时不可用。
    Issuer,
    /// 只信任这张叶子证书；证书轮换后需要重新信任。
    Leaf,
}

impl TrustMode {
    pub fn label(self) -> &'static str {
        match self {
            Self::Issuer => "签发 CA",
            Self::Leaf => "叶子证书",
        }
    }
}

/// rejected 目录里的一张证书。解析失败的条目也保留，避免静默丢掉线索。
#[derive(Clone, Debug)]
pub struct RejectedCertificate {
    pub path: PathBuf,
    pub file_name: String,
    pub info: Option<CertificateInfo>,
    pub error: Option<String>,
}

impl RejectedCertificate {
    /// 展示用的 CN；无法解析时退回文件名。
    pub fn display_name(&self) -> &str {
        self.info
            .as_ref()
            .and_then(|info| info.subject_common_name.as_deref())
            .filter(|name| !name.is_empty())
            .unwrap_or(&self.file_name)
    }
}

/// 列出 rejected 目录中所有证书文件，按文件名排序。目录不存在视为空。
pub fn list_rejected_certificates(dir: &Path) -> Result<Vec<RejectedCertificate>> {
    if !dir.exists() {
        return Ok(Vec::new());
    }
    let entries =
        fs::read_dir(dir).with_context(|| format!("读取 rejected 目录失败: {}", dir.display()))?;
    let mut paths = entries
        .filter_map(|entry| entry.ok().map(|entry| entry.path()))
        .filter(|path| path.is_file() && is_certificate_file(path))
        .collect::<Vec<_>>();
    paths.sort();

    Ok(paths
        .into_iter()
        .map(|path| {
            let file_name = path
                .file_name()
                .and_then(|name| name.to_str())
                .unwrap_or("certificate")
                .to_owned();
            match inspect_file_der(&path) {
                Ok(info) => RejectedCertificate {
                    path,
                    file_name,
                    info: Some(info),
                    error: None,
                },
                Err(error) => RejectedCertificate {
                    path,
                    file_name,
                    info: None,
                    error: Some(format!("{error:#}")),
                },
            }
        })
        .collect())
}

/// 信任目录中的一张证书；解析失败也保留条目，供预检提示。
#[derive(Clone, Debug)]
pub struct TrustedCertificate {
    pub path: PathBuf,
    pub info: Option<CertificateInfo>,
    pub error: Option<String>,
}

impl TrustedCertificate {
    pub fn display_name(&self) -> &str {
        self.info
            .as_ref()
            .and_then(|info| info.subject_common_name.as_deref())
            .filter(|name| !name.is_empty())
            .unwrap_or_else(|| {
                self.path
                    .file_name()
                    .and_then(|name| name.to_str())
                    .unwrap_or("certificate")
            })
    }
}

/// 列出信任目录中的证书；目录不存在返回空。
pub fn list_trusted_certificates(dir: &Path) -> Vec<TrustedCertificate> {
    trust_dir_files(dir)
        .into_iter()
        .map(|path| match inspect_file_der(&path) {
            Ok(info) => TrustedCertificate {
                path,
                info: Some(info),
                error: None,
            },
            Err(error) => TrustedCertificate {
                path,
                info: None,
                error: Some(format!("{error:#}")),
            },
        })
        .collect()
}

/// 判断证书是否被 `trust_dir` 直接或通过签发 CA 信任。
///
/// 只做链上“叶子 -> 信任目录中的 CA”一层校验；当前工程要求信任目录放根 CA，
/// 中间 CA 也可以作为信任锚直接放入。自签名证书只有与信任目录中的某个文件
/// 指纹一致时才算受信，避免仅凭 CN 相同误判。
pub fn is_certificate_trusted(certificate: &[u8], trust_dir: &Path) -> Result<bool> {
    let leaf_der = certificate_der(certificate)?;
    let (_, leaf) = X509Certificate::from_der(&leaf_der)
        .map_err(|error| anyhow::anyhow!("证书 DER 解析失败: {error}"))?;
    let leaf_fingerprint = inspect(&leaf_der)?.sha256_fingerprint;

    for path in trust_dir_files(trust_dir) {
        let Ok(candidate_der) = der_bytes(&path) else {
            continue;
        };
        let Ok(candidate_info) = inspect(&candidate_der) else {
            continue;
        };
        if candidate_info.sha256_fingerprint == leaf_fingerprint {
            return Ok(true);
        }
        let Ok((_, candidate)) = X509Certificate::from_der(&candidate_der) else {
            continue;
        };
        if candidate.is_ca()
            && leaf.issuer() == candidate.subject()
            && leaf
                .verify_signature(Some(&candidate.tbs_certificate.subject_pki))
                .is_ok()
        {
            return Ok(true);
        }
    }
    Ok(false)
}

/// 目录中的证书文件数；目录不存在返回 0。
pub fn count_certificate_files(dir: &Path) -> usize {
    fs::read_dir(dir)
        .map(|entries| {
            entries
                .flatten()
                .filter(|entry| entry.path().is_file() && is_certificate_file(&entry.path()))
                .count()
        })
        .unwrap_or(0)
}

/// 在候选目录里找真正签发 `leaf_certificate` 的 CA 证书。
///
/// 典型布局是 `config/pki/ca/ca.der` 或已经放进信任目录的 CA。只按 CN 同名匹配
/// 会把同名的无关证书误当成签发者（例如客户端证书与 UaExpert 证书都叫 `client`），
/// 因此候选必须同时满足：是 CA、主题等于叶子的签发者、且能用其公钥验过叶子签名。
/// 自签证书也排除指纹相同的那张——被拒证书自己不能当自己的签发 CA。
pub fn find_issuer_certificate(
    leaf_certificate: &[u8],
    search_dirs: &[PathBuf],
) -> Option<(PathBuf, CertificateInfo)> {
    let leaf_der = certificate_der(leaf_certificate).ok()?;
    let info = inspect(&leaf_der).ok()?;
    let (_, leaf) = X509Certificate::from_der(&leaf_der).ok()?;

    for dir in search_dirs {
        let Ok(entries) = fs::read_dir(dir) else {
            continue;
        };
        let mut paths = entries
            .filter_map(|entry| entry.ok().map(|entry| entry.path()))
            .filter(|path| path.is_file() && is_certificate_file(path))
            .collect::<Vec<_>>();
        paths.sort();
        for path in paths {
            let Ok(candidate_der) = der_bytes(&path) else {
                continue;
            };
            let Ok(candidate_info) = inspect(&candidate_der) else {
                continue;
            };
            if candidate_info.sha256_fingerprint == info.sha256_fingerprint {
                continue;
            }
            let Ok((_, candidate)) = X509Certificate::from_der(&candidate_der) else {
                continue;
            };
            if candidate.is_ca()
                && leaf.issuer() == candidate.subject()
                && leaf
                    .verify_signature(Some(&candidate.tbs_certificate.subject_pki))
                    .is_ok()
            {
                return Some((path, candidate_info));
            }
        }
    }
    None
}

/// 一次信任提升的结果。
#[derive(Clone, Debug)]
pub struct TrustPromotion {
    pub source: PathBuf,
    pub destination: PathBuf,
    pub info: CertificateInfo,
    pub mode: TrustMode,
    /// 信任目录里已有同一张证书时只返回已有路径，不重复写盘。
    pub already_trusted: bool,
}

/// 服务端信任提升结果：始终包含叶子证书，找到签发 CA 时额外包含 CA。
#[derive(Clone, Debug)]
pub struct ServerTrustPromotion {
    pub leaf: TrustPromotion,
    pub issuer: Option<TrustPromotion>,
}

/// 把 `source` 复制到 `trust_dir`，返回写入路径。
///
/// `mode` 只影响文件名前缀和提示文案，不改变证书内容；调用方应在 `Issuer` 模式下
/// 传入 CA 证书路径。原文件（rejected 目录里的证书）始终保留。
pub fn trust_certificate(
    source: &Path,
    trust_dir: &Path,
    mode: TrustMode,
) -> Result<TrustPromotion> {
    ensure!(source.is_file(), "证书文件不存在: {}", source.display());
    let der = der_bytes(source)?;
    let info = inspect(&der).with_context(|| format!("解析证书失败: {}", source.display()))?;
    validate_time(&info).with_context(|| format!("证书不可用: {}", source.display()))?;

    fs::create_dir_all(trust_dir)
        .with_context(|| format!("创建信任目录失败: {}", trust_dir.display()))?;

    for path in trust_dir_files(trust_dir) {
        let Ok(bytes) = fs::read(&path) else { continue };
        let Ok(existing) = inspect(&bytes) else {
            continue;
        };
        if existing.sha256_fingerprint == info.sha256_fingerprint {
            return Ok(TrustPromotion {
                source: source.to_path_buf(),
                destination: path,
                info,
                mode,
                already_trusted: true,
            });
        }
    }

    let prefix = match mode {
        TrustMode::Issuer => "issuer",
        TrustMode::Leaf => "trusted",
    };
    let name = info.subject_common_name.as_deref().unwrap_or("certificate");
    let name = sanitize_file_stem(name);
    let short_fingerprint = info.sha256_fingerprint.chars().take(12).collect::<String>();
    let destination = trust_dir.join(format!("{prefix}-{name}[{short_fingerprint}].der"));

    let temporary = trust_dir.join(format!(
        ".{}.tmp.{}",
        destination
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("certificate"),
        process::id()
    ));
    fs::write(&temporary, &der)
        .with_context(|| format!("写入临时信任证书失败: {}", temporary.display()))?;
    if let Err(error) = fs::rename(&temporary, &destination) {
        let _ = fs::remove_file(&temporary);
        return Err(error).with_context(|| format!("写入信任证书失败: {}", destination.display()));
    }

    Ok(TrustPromotion {
        source: source.to_path_buf(),
        destination,
        info,
        mode,
        already_trusted: false,
    })
}

/// 服务端信任提升：async-opcua 0.20.1 服务端只按叶子证书规范指纹文件匹配，
/// 仅放签发 CA 不能放行客户端，因此必须把叶子证书写入 `trust_dir`；`issuer`
/// 存在时同时写入 CA，便于审计与后续客户端链校验，但不能替代叶子证书。
pub fn trust_server_certificate(
    leaf: &Path,
    trust_dir: &Path,
    issuer: Option<&Path>,
) -> Result<ServerTrustPromotion> {
    let leaf_promotion = trust_certificate(leaf, trust_dir, TrustMode::Leaf)?;
    let issuer_promotion = match issuer {
        Some(issuer) => Some(trust_certificate(issuer, trust_dir, TrustMode::Issuer)?),
        None => None,
    };
    Ok(ServerTrustPromotion {
        leaf: leaf_promotion,
        issuer: issuer_promotion,
    })
}

/// 供 TUI 展示的提升建议：有签发 CA 时用 `Issuer`，否则只能 `Leaf`。
pub fn suggested_trust_mode(
    leaf_certificate: &[u8],
    search_dirs: &[PathBuf],
) -> (TrustMode, Option<(PathBuf, CertificateInfo)>) {
    match find_issuer_certificate(leaf_certificate, search_dirs) {
        Some(candidate) => (TrustMode::Issuer, Some(candidate)),
        None => (TrustMode::Leaf, None),
    }
}

fn trust_dir_files(dir: &Path) -> Vec<PathBuf> {
    let Ok(entries) = fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut paths = entries
        .filter_map(|entry| entry.ok().map(|entry| entry.path()))
        .filter(|path| path.is_file() && is_certificate_file(path))
        .collect::<Vec<_>>();
    paths.sort();
    paths
}

fn is_certificate_file(path: &Path) -> bool {
    path.extension()
        .and_then(|extension| extension.to_str())
        .is_some_and(|extension| {
            extension.eq_ignore_ascii_case("der") || extension.eq_ignore_ascii_case("pem")
        })
}

fn inspect_file_der(path: &Path) -> Result<CertificateInfo> {
    let der = der_bytes(path)?;
    inspect(&der).with_context(|| format!("解析证书失败: {}", path.display()))
}

fn certificate_der(bytes: &[u8]) -> Result<Vec<u8>> {
    ensure!(!bytes.is_empty(), "证书为空");
    if bytes.starts_with(b"-----BEGIN") {
        let (_, pem) = parse_x509_pem(bytes)
            .map_err(|error| anyhow::anyhow!("证书 PEM 解析失败: {error:?}"))?;
        return Ok(pem.contents);
    }
    Ok(bytes.to_vec())
}

fn der_bytes(path: &Path) -> Result<Vec<u8>> {
    let bytes = fs::read(path).with_context(|| format!("读取证书失败: {}", path.display()))?;
    ensure!(!bytes.is_empty(), "证书文件为空: {}", path.display());
    if bytes.starts_with(b"-----BEGIN") {
        let x509 = X509::from_pem(&bytes).map_err(|_| anyhow::anyhow!("解析 PEM 证书失败"))?;
        let der = x509
            .to_der()
            .map_err(|_| anyhow::anyhow!("转换 PEM 证书为 DER 失败"))?;
        return Ok(der);
    }
    Ok(bytes)
}

/// 文件名安全化：保留 ASCII 字母数字、`_`、`-`，其余替换为 `_`，最长 48 字符。
fn sanitize_file_stem(name: &str) -> String {
    let mut out = String::new();
    for ch in name.chars().take(48) {
        if ch.is_ascii_alphanumeric() || ch == '_' || ch == '-' {
            out.push(ch);
        } else {
            out.push('_');
        }
    }
    if out.is_empty() {
        "certificate".to_owned()
    } else {
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::security::{
        CertificateSpec, GeneratedCertificate, create_local_ca, generate_self_signed, issue_leaf,
    };
    use std::time::{SystemTime, UNIX_EPOCH};

    fn temp_dir(name: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("系统时间应晚于 UNIX_EPOCH")
            .as_nanos();
        let path =
            std::env::temp_dir().join(format!("opcua-trust-{name}-{}-{nanos}", process::id()));
        fs::create_dir_all(&path).expect("创建临时目录失败");
        path
    }

    fn generated(cn: &str) -> GeneratedCertificate {
        let mut spec = CertificateSpec::for_client(&format!("urn:test:{cn}"));
        spec.common_name = cn.to_owned();
        generate_self_signed(&spec).expect("生成测试证书失败")
    }

    #[test]
    fn rejected_list_includes_unparsable_entries() {
        let directory = temp_dir("rejected");
        fs::write(directory.join("bad.der"), b"not a certificate").unwrap();
        let certificate = generated("client");
        fs::write(
            directory.join("client[ABC].der"),
            &certificate.certificate_der,
        )
        .unwrap();
        fs::write(directory.join("notes.txt"), b"ignore").unwrap();

        let entries = list_rejected_certificates(&directory).unwrap();
        assert_eq!(entries.len(), 2);
        assert!(
            entries
                .iter()
                .all(|entry| entry.error.is_some() || entry.info.is_some())
        );
        let parsed = entries.iter().find(|entry| entry.info.is_some()).unwrap();
        assert_eq!(parsed.display_name(), "client");

        let _ = fs::remove_dir_all(directory);
    }

    #[test]
    fn trusted_list_keeps_unparsable_entries() {
        let directory = temp_dir("trusted-list");
        let certificate = generated("trusted");
        fs::write(directory.join("trusted.der"), &certificate.certificate_der).unwrap();
        fs::write(directory.join("bad.der"), b"not a certificate").unwrap();
        fs::write(directory.join("notes.txt"), b"ignore").unwrap();

        let entries = list_trusted_certificates(&directory);
        assert_eq!(entries.len(), 2);
        assert!(entries.iter().any(|entry| entry.info.is_some()));
        assert!(entries.iter().any(|entry| entry.error.is_some()));
        let parsed = entries.iter().find(|entry| entry.info.is_some()).unwrap();
        assert_eq!(parsed.display_name(), "trusted");

        let _ = fs::remove_dir_all(directory);
    }

    #[test]
    fn trust_check_accepts_ca_signed_and_directly_trusted_leaf() {
        if std::process::Command::new("openssl")
            .arg("version")
            .output()
            .is_err()
        {
            return;
        }
        let directory = temp_dir("trust-check");
        let pki = directory.join("pki");
        let trust = directory.join("trust");
        fs::create_dir_all(&trust).unwrap();
        let ca = create_local_ca(&pki, "Trust Test CA", "DTSP", "CN", 365).unwrap();
        let leaf = issue_leaf(&ca, &CertificateSpec::for_client("urn:test:leaf")).unwrap();
        fs::copy(&ca.certificate_path, trust.join("ca.der")).unwrap();
        assert!(is_certificate_trusted(&leaf.certificate_der, &trust).unwrap());

        let other = generated("other");
        assert!(!is_certificate_trusted(&other.certificate_der, &trust).unwrap());

        let direct = directory.join("direct");
        fs::create_dir_all(&direct).unwrap();
        fs::write(direct.join("leaf.der"), &other.certificate_der).unwrap();
        assert!(is_certificate_trusted(&other.certificate_der, &direct).unwrap());
        assert!(!is_certificate_trusted(&leaf.certificate_der, &direct).unwrap());

        let _ = fs::remove_dir_all(directory);
    }

    #[test]
    fn promotion_writes_der_and_keeps_source() {
        let directory = temp_dir("promotion");
        let trust = directory.join("trust");
        let rejected = directory.join("client.der");
        let certificate = generated("client");
        fs::write(&rejected, &certificate.certificate_der).unwrap();

        let promotion = trust_certificate(&rejected, &trust, TrustMode::Leaf).unwrap();
        assert!(!promotion.already_trusted);
        assert_eq!(
            fs::read(&promotion.destination).unwrap(),
            certificate.certificate_der
        );
        assert!(
            promotion
                .destination
                .file_name()
                .unwrap()
                .to_string_lossy()
                .starts_with("trusted-")
        );
        assert!(rejected.is_file(), "rejected 原文件必须保留");

        let again = trust_certificate(&rejected, &trust, TrustMode::Leaf).unwrap();
        assert!(again.already_trusted);
        assert_eq!(again.destination, promotion.destination);

        let _ = fs::remove_dir_all(directory);
    }

    #[test]
    fn server_trust_writes_leaf_and_optional_issuer() {
        if std::process::Command::new("openssl")
            .arg("version")
            .output()
            .is_err()
        {
            return;
        }
        let directory = temp_dir("server-promotion");
        let pki = directory.join("pki");
        let trust = directory.join("trust");
        let ca = create_local_ca(&pki, "Server Trust CA", "DTSP", "CN", 365).unwrap();
        let leaf = issue_leaf(&ca, &CertificateSpec::for_client("urn:test:server-client")).unwrap();
        let leaf_path = directory.join("client.der");
        fs::write(&leaf_path, &leaf.certificate_der).unwrap();

        let promotion =
            trust_server_certificate(&leaf_path, &trust, Some(&ca.certificate_path)).unwrap();
        assert!(promotion.leaf.destination.is_file());
        let issuer = promotion.issuer.as_ref().expect("应同时写入签发 CA");
        assert!(issuer.destination.is_file());
        assert_ne!(promotion.leaf.destination, issuer.destination);
        assert!(
            trust_certificate(&leaf_path, &trust, TrustMode::Leaf)
                .unwrap()
                .already_trusted
        );
        assert!(
            trust_certificate(&ca.certificate_path, &trust, TrustMode::Issuer)
                .unwrap()
                .already_trusted
        );

        let leaf_only = trust_server_certificate(&leaf_path, &trust, None).unwrap();
        assert!(leaf_only.leaf.already_trusted);
        assert!(leaf_only.issuer.is_none());

        let _ = fs::remove_dir_all(directory);
    }

    #[test]
    fn issuer_candidate_requires_valid_signature_not_just_same_cn() {
        if std::process::Command::new("openssl")
            .arg("version")
            .output()
            .is_err()
        {
            return;
        }
        let directory = temp_dir("issuer");
        let pki = directory.join("pki");
        let ca = create_local_ca(&pki, "Issuer Test CA", "DTSP", "CN", 365).unwrap();
        let leaf = issue_leaf(&ca, &CertificateSpec::for_client("urn:test:leaf")).unwrap();

        // 一张与签发 CA 同名、但不是真正签发者的自签证书：只按 CN 匹配会误选它。
        let mut fake_spec = CertificateSpec::for_client("urn:test:fake");
        fake_spec.common_name = "Issuer Test CA".into();
        let fake = generate_self_signed(&fake_spec).unwrap();

        let candidates_dir = directory.join("candidates");
        fs::create_dir_all(&candidates_dir).unwrap();
        let fake_path = candidates_dir.join("a-fake.der");
        fs::write(&fake_path, &fake.certificate_der).unwrap();
        let ca_path = candidates_dir.join("z-ca.der");
        fs::copy(&ca.certificate_path, &ca_path).unwrap();

        let candidates = vec![candidates_dir.clone()];
        let (mode, found) = suggested_trust_mode(&leaf.certificate_der, &candidates);
        assert_eq!(mode, TrustMode::Issuer);
        assert_eq!(found.expect("应找到真正签发 CA").0, ca_path);

        // 只有同名假证书时不能认定为签发 CA，必须退回叶子信任。
        fs::remove_file(&ca_path).unwrap();
        let (mode, found) = suggested_trust_mode(&leaf.certificate_der, &candidates);
        assert_eq!(mode, TrustMode::Leaf);
        assert!(found.is_none());

        let promotion = trust_certificate(
            &ca.certificate_path,
            &directory.join("trust"),
            TrustMode::Issuer,
        )
        .unwrap();
        assert_eq!(
            promotion.info.subject_common_name.as_deref(),
            Some("Issuer Test CA")
        );

        let _ = fs::remove_dir_all(directory);
    }

    #[test]
    fn missing_rejected_dir_is_empty() {
        let directory = temp_dir("missing");
        assert!(
            list_rejected_certificates(&directory.join("none"))
                .unwrap()
                .is_empty()
        );
        assert_eq!(count_certificate_files(&directory.join("none")), 0);
        let _ = fs::remove_dir_all(directory);
    }
}
