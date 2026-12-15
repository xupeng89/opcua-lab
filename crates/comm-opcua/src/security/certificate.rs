//! 证书生成、解析与写盘。
//!
//! 这里只做“显式生成/检查”，不在配置加载或建连时自动创建证书。
//! 公共 API 通过 `comm_opcua::security` re-export，调用方无需引用本文件。

use anyhow::{Context, Result, ensure};
use open62541::{Certificate, DataType as _, ua};
use std::{
    fs,
    net::IpAddr,
    path::{Path, PathBuf},
    process,
    time::{SystemTime, UNIX_EPOCH},
};
use x509_parser::{
    extensions::GeneralName,
    pem::parse_x509_pem,
    prelude::{FromDer, X509Certificate},
};

/// 生成证书所需的最小描述。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CertificateSpec {
    pub common_name: String,
    pub organization: String,
    pub country: String,
    pub application_uri: String,
    pub dns_names: Vec<String>,
    pub ip_addresses: Vec<IpAddr>,
    pub validity_days: u16,
    pub key_bits: u16,
}

/// 生成结果：证书 DER + 私钥原始字节。
#[derive(Clone, Debug)]
pub struct GeneratedCertificate {
    pub certificate_der: Vec<u8>,
    pub private_key: Vec<u8>,
}

/// 证书只读摘要；SAN/URI 供导入与端点校验使用。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CertificateInfo {
    pub subject_common_name: Option<String>,
    pub issuer_common_name: Option<String>,
    pub not_before_unix: i64,
    pub not_after_unix: i64,
    pub sha256_fingerprint: String,
    pub self_signed: bool,
    /// Subject Alternative Name 中的 URI 条目（OPC UA Application URI）。
    pub application_uris: Vec<String>,
    /// Subject Alternative Name 中的 DNS 条目。
    pub dns_names: Vec<String>,
    /// Subject Alternative Name 中的 IP 条目。
    pub ip_addresses: Vec<IpAddr>,
    /// 是否为 CA 证书。
    pub is_ca: bool,
}

impl CertificateSpec {
    /// 服务端证书：CN 取 Application URI 末段，SAN 覆盖 endpoint 与 Application URI。
    pub fn for_server(endpoint: &str, application_uri: &str) -> Result<Self> {
        let host = endpoint_host(endpoint)?;
        let mut dns_names = vec!["localhost".to_owned()];
        let mut ip_addresses = vec![IpAddr::V4(std::net::Ipv4Addr::LOCALHOST)];

        if host.eq_ignore_ascii_case("localhost") {
            // 已有 localhost DNS；保留回环 IP。
        } else if let Ok(ip) = host.parse::<IpAddr>() {
            if !ip.is_unspecified() && !ip_addresses.contains(&ip) {
                ip_addresses.push(ip);
            }
        } else if is_wildcard_host(&host) {
            // 0.0.0.0 / :: 不能直接进 SAN；补本机非回环地址，跨机时仍建议显式传 IP。
            if let Ok(interfaces) = if_addrs::get_if_addrs() {
                for interface in interfaces {
                    let ip = interface.ip();
                    if !ip.is_loopback() && !ip.is_unspecified() && !ip_addresses.contains(&ip) {
                        ip_addresses.push(ip);
                    }
                }
            }
        } else {
            dns_names.push(host);
        }

        Ok(Self {
            common_name: common_name_from_uri(application_uri),
            organization: "DTSP".to_owned(),
            country: "CN".to_owned(),
            application_uri: application_uri.to_owned(),
            dns_names,
            ip_addresses,
            validity_days: 3650,
            key_bits: 2048,
        })
    }

    /// 客户端证书：默认 localhost/回环地址，Application URI 由调用方提供。
    pub fn for_client(application_uri: &str) -> Self {
        Self {
            common_name: common_name_from_uri(application_uri),
            organization: "DTSP".to_owned(),
            country: "CN".to_owned(),
            application_uri: application_uri.to_owned(),
            dns_names: vec!["localhost".to_owned()],
            ip_addresses: vec![IpAddr::V4(std::net::Ipv4Addr::LOCALHOST)],
            validity_days: 3650,
            key_bits: 2048,
        }
    }

    pub fn validate(&self) -> Result<()> {
        ensure!(!self.common_name.trim().is_empty(), "证书 CN 不能为空");
        ensure!(
            !self.application_uri.trim().is_empty(),
            "证书 Application URI 不能为空"
        );
        ensure!(
            !self.dns_names.is_empty() || !self.ip_addresses.is_empty(),
            "证书至少需要一个 DNS 或 IP SAN"
        );
        ensure!(
            (1024..=4096).contains(&self.key_bits),
            "证书密钥长度必须在 1024..=4096 之间"
        );
        ensure!(
            (1..=3650).contains(&self.validity_days),
            "证书有效期必须在 1..=3650 天之间"
        );
        Ok(())
    }
}

/// 用 open62541 生成自签名 X.509 证书。
pub fn generate_self_signed(spec: &CertificateSpec) -> Result<GeneratedCertificate> {
    spec.validate()?;

    let mut subject = Vec::new();
    for value in [
        format!("C={}", spec.country),
        format!("O={}", spec.organization),
        format!("CN={}", spec.common_name),
    ] {
        subject
            .push(ua::String::new(&value).with_context(|| format!("构造证书主题失败: {value}"))?);
    }

    let mut alt_names = Vec::new();
    for dns in &spec.dns_names {
        alt_names.push(
            ua::String::new(&format!("DNS:{dns}"))
                .with_context(|| format!("构造 DNS SAN 失败: {dns}"))?,
        );
    }
    for ip in &spec.ip_addresses {
        alt_names.push(
            ua::String::new(&format!("IP:{ip}"))
                .with_context(|| format!("构造 IP SAN 失败: {ip}"))?,
        );
    }
    alt_names.push(
        ua::String::new(&format!("URI:{}", spec.application_uri)).context("构造 URI SAN 失败")?,
    );

    let key_size = ua::QualifiedName::new(0, "key-size-bits");
    let expires = ua::QualifiedName::new(0, "expires-in-days");
    let params = ua::KeyValueMap::from_slice(&[
        (
            &key_size,
            &ua::Variant::scalar(ua::UInt16::new(spec.key_bits)),
        ),
        (
            &expires,
            &ua::Variant::scalar(ua::UInt16::new(spec.validity_days)),
        ),
    ]);

    let (certificate, private_key) = open62541::create_certificate(
        &ua::Array::from_slice(&subject),
        &ua::Array::from_slice(&alt_names),
        &ua::CertificateFormat::DER,
        Some(&params),
    )
    .context("open62541 生成自签名证书失败")?;

    Ok(GeneratedCertificate {
        certificate_der: certificate.as_bytes().to_vec(),
        private_key: private_key.as_bytes().to_vec(),
    })
}

/// 解析证书摘要，用于启动前提示和 TUI 展示。
pub fn inspect(certificate_der: &[u8]) -> Result<CertificateInfo> {
    let certificate = Certificate::from_bytes(certificate_der)
        .into_x509()
        .context("证书解析失败（需要 DER 或 PEM）")?;
    let fingerprint = certificate
        .sha256_fingerprint()
        .context("计算证书 SHA-256 指纹失败")?;
    let fingerprint = fingerprint
        .as_ref()
        .iter()
        .map(|byte| format!("{byte:02X}"))
        .collect::<String>();
    let names = inspect_names(certificate_der)?;

    Ok(CertificateInfo {
        subject_common_name: certificate.subject_common_name(),
        issuer_common_name: certificate.issuer_common_name(),
        not_before_unix: certificate.validity_not_before().timestamp(),
        not_after_unix: certificate.validity_not_after().timestamp(),
        sha256_fingerprint: fingerprint,
        self_signed: certificate.subject_is_issuer(),
        application_uris: names.application_uris,
        dns_names: names.dns_names,
        ip_addresses: names.ip_addresses,
        is_ca: names.is_ca,
    })
}

#[derive(Default)]
struct CertificateNames {
    application_uris: Vec<String>,
    dns_names: Vec<String>,
    ip_addresses: Vec<IpAddr>,
    is_ca: bool,
}

fn inspect_names(certificate_bytes: &[u8]) -> Result<CertificateNames> {
    if certificate_bytes.starts_with(b"-----BEGIN") {
        let (_, pem) = parse_x509_pem(certificate_bytes)
            .map_err(|error| anyhow::anyhow!("证书 PEM 解析失败: {error:?}"))?;
        inspect_names_der(&pem.contents)
    } else {
        inspect_names_der(certificate_bytes)
    }
}

fn inspect_names_der(certificate_der: &[u8]) -> Result<CertificateNames> {
    let (_, certificate) = X509Certificate::from_der(certificate_der)
        .map_err(|error| anyhow::anyhow!("证书 DER 解析失败: {error}"))?;
    let mut names = CertificateNames {
        is_ca: certificate.is_ca(),
        ..CertificateNames::default()
    };
    if let Some(san) = certificate
        .subject_alternative_name()
        .context("读取 Subject Alternative Name 失败")?
    {
        for name in &san.value.general_names {
            match name {
                GeneralName::URI(uri) => names.application_uris.push((*uri).to_owned()),
                GeneralName::DNSName(dns) => names.dns_names.push((*dns).to_owned()),
                GeneralName::IPAddress(raw) => {
                    if let Some(ip) = parse_ip_san(raw) {
                        names.ip_addresses.push(ip);
                    }
                }
                _ => {}
            }
        }
    }
    names.application_uris.sort();
    names.application_uris.dedup();
    names.dns_names.sort();
    names.dns_names.dedup();
    Ok(names)
}

fn parse_ip_san(raw: &[u8]) -> Option<IpAddr> {
    match raw.len() {
        4 => <[u8; 4]>::try_from(raw).ok().map(IpAddr::from),
        16 => <[u8; 16]>::try_from(raw).ok().map(IpAddr::from),
        _ => None,
    }
}

/// 校验证书的 URI SAN 是否包含配置的 Application URI。
///
/// OPC UA 规范要求证书 SAN 中的 URI 与 Application URI 一致；导入客户端证书
/// 或检查服务端证书时应先过这一关，避免证书与连接身份不匹配。
pub fn validate_application_uri(info: &CertificateInfo, application_uri: &str) -> Result<()> {
    ensure!(
        !info.application_uris.is_empty(),
        "证书缺少 URI SAN，无法匹配 Application URI {application_uri}"
    );
    ensure!(
        info.application_uris
            .iter()
            .any(|uri| uri == application_uri),
        "证书 URI SAN 不包含 Application URI {application_uri}（实际: {}）",
        info.application_uris.join(", ")
    );
    Ok(())
}

/// 校验证书的 DNS/IP SAN 是否覆盖 endpoint 主机。
pub fn validate_endpoint_host(info: &CertificateInfo, endpoint: &str) -> Result<()> {
    let host = endpoint_host(endpoint)?;
    if let Ok(ip) = host.parse::<IpAddr>() {
        ensure!(
            info.ip_addresses.contains(&ip),
            "证书 IP SAN 不包含 endpoint 主机 {ip}"
        );
        return Ok(());
    }
    ensure!(
        info.dns_names
            .iter()
            .any(|dns| dns_name_matches(dns, &host)),
        "证书 DNS SAN 不包含 endpoint 主机 {host}（实际: {}）",
        info.dns_names.join(", ")
    );
    Ok(())
}

pub(crate) fn dns_name_matches(pattern: &str, host: &str) -> bool {
    if pattern.eq_ignore_ascii_case(host) {
        return true;
    }
    pattern.strip_prefix("*.").is_some_and(|suffix| {
        host.len() > suffix.len()
            && host.ends_with(suffix)
            && host.as_bytes()[host.len() - suffix.len() - 1] == b'.'
    })
}

/// 校验证书与私钥是否匹配。
///
/// 直接复用 open62541 的 `UA_CertificateUtils_checkKeyPair`，DER/PEM 均可；
/// 导入已有证书或轮换后写盘前都应先过这一关，避免把不匹配的一对写进配置。
pub fn validate_key_pair(certificate: &[u8], private_key: &[u8]) -> Result<()> {
    ensure!(!certificate.is_empty(), "证书为空，无法校验密钥匹配");
    ensure!(!private_key.is_empty(), "私钥为空，无法校验密钥匹配");
    let mut certificate = ua::ByteString::new(certificate);
    let mut private_key = ua::ByteString::new(private_key);
    // SAFETY: 两个 ByteString 在调用期间保持有效；函数只读且不接管所有权。
    let status = unsafe {
        open62541_sys::UA_CertificateUtils_checkKeyPair(
            certificate.as_mut_ptr(),
            private_key.as_mut_ptr(),
        )
    };
    ensure!(
        status == open62541_sys::UA_STATUSCODE_GOOD,
        "证书与私钥不匹配（status={status}）"
    );
    Ok(())
}

/// 检查证书当前是否在有效期内。
pub fn validate_time(info: &CertificateInfo) -> Result<()> {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .context("系统时间早于 UNIX_EPOCH")?
        .as_secs() as i64;
    ensure!(
        now >= info.not_before_unix,
        "证书尚未生效（notBefore={}）",
        info.not_before_unix
    );
    ensure!(
        now <= info.not_after_unix,
        "证书已过期（notAfter={}）",
        info.not_after_unix
    );
    Ok(())
}

/// 把 Unix 秒格式化为 UTC 日期 `YYYY-MM-DD`（证书有效期展示用，不引入日期库）。
pub fn format_unix_utc_date(seconds: i64) -> String {
    let days = seconds.div_euclid(86_400);
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let day_of_era = z - era * 146_097;
    let year_of_era =
        (day_of_era - day_of_era / 1_460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let mut year = year_of_era + era * 400;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let month_prime = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * month_prime + 2) / 5 + 1;
    let month = month_prime + if month_prime < 10 { 3 } else { -9 };
    if month <= 2 {
        year += 1;
    }
    format!("{year:04}-{month:02}-{day:02}")
}

/// 原子写入证书与私钥；默认拒绝覆盖已有文件。
pub fn write_generated(
    certificate_path: &Path,
    private_key_path: &Path,
    generated: &GeneratedCertificate,
    overwrite: bool,
) -> Result<()> {
    ensure!(
        !generated.certificate_der.is_empty(),
        "生成的证书为空，拒绝写盘"
    );
    ensure!(
        !generated.private_key.is_empty(),
        "生成的私钥为空，拒绝写盘"
    );

    for path in [certificate_path, private_key_path] {
        ensure!(
            overwrite || !path.exists(),
            "证书文件已存在，拒绝覆盖: {}（如需轮换请显式确认）",
            path.display()
        );
    }

    write_atomic(certificate_path, &generated.certificate_der)?;
    write_atomic(private_key_path, &generated.private_key)?;

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(private_key_path, fs::Permissions::from_mode(0o600))
            .with_context(|| format!("设置私钥权限失败: {}", private_key_path.display()))?;
    }

    Ok(())
}

fn write_atomic(path: &Path, contents: &[u8]) -> Result<()> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent)
            .with_context(|| format!("创建证书目录失败: {}", parent.display()))?;
    }
    let temporary = temporary_path(path);
    fs::write(&temporary, contents)
        .with_context(|| format!("写入临时证书失败: {}", temporary.display()))?;
    #[cfg(windows)]
    if path.exists() {
        fs::remove_file(path).with_context(|| format!("移除旧证书失败: {}", path.display()))?;
    }
    if let Err(error) = fs::rename(&temporary, path) {
        let _ = fs::remove_file(&temporary);
        return Err(error).with_context(|| format!("替换证书失败: {}", path.display()));
    }
    Ok(())
}

fn temporary_path(path: &Path) -> PathBuf {
    let file_name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("certificate");
    path.with_file_name(format!(".{file_name}.tmp.{}", process::id()))
}

pub(crate) fn is_wildcard_endpoint(endpoint: &str) -> bool {
    endpoint_host(endpoint).is_ok_and(|host| matches!(host.as_str(), "0.0.0.0" | "::" | "*"))
}

pub(crate) fn endpoint_host(endpoint: &str) -> Result<String> {
    let rest = endpoint
        .split_once("://")
        .map(|(_, rest)| rest)
        .unwrap_or(endpoint);
    let authority = rest.split('/').next().unwrap_or(rest);
    if let Some(rest) = authority.strip_prefix('[') {
        return rest
            .split_once(']')
            .map(|(host, _)| host.to_owned())
            .context("IPv6 endpoint 缺少 ]");
    }
    let host = authority
        .rsplit_once(':')
        .map(|(host, port)| {
            if port.chars().all(|value| value.is_ascii_digit()) {
                host
            } else {
                authority
            }
        })
        .unwrap_or(authority);
    ensure!(!host.is_empty(), "endpoint 缺少主机名: {endpoint}");
    Ok(host.to_owned())
}

fn is_wildcard_host(host: &str) -> bool {
    matches!(host, "0.0.0.0" | "::" | "*")
}

fn common_name_from_uri(application_uri: &str) -> String {
    let tail = application_uri
        .rsplit([':', '/', '#'])
        .find(|segment| !segment.is_empty())
        .unwrap_or("opcua");
    let normalized: String = tail
        .chars()
        .map(|value| {
            if value.is_ascii_alphanumeric() || matches!(value, '-' | '_' | '.') {
                value
            } else {
                '-'
            }
        })
        .collect();
    if normalized.is_empty() {
        "opcua".to_owned()
    } else {
        normalized
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn unix_dates_are_formatted_as_utc_days() {
        assert_eq!(super::format_unix_utc_date(0), "1970-01-01");
        assert_eq!(super::format_unix_utc_date(1_709_164_800), "2024-02-29");
        assert_eq!(super::format_unix_utc_date(1_735_689_599), "2024-12-31");
    }

    use super::{
        CertificateSpec, generate_self_signed, inspect, validate_application_uri,
        validate_endpoint_host, validate_time, write_generated,
    };
    use std::net::IpAddr;
    use std::path::PathBuf;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn temp_dir(name: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("系统时间应晚于 UNIX_EPOCH")
            .as_nanos();
        let path =
            std::env::temp_dir().join(format!("opcua-cert-{name}-{}-{nanos}", std::process::id()));
        std::fs::create_dir_all(&path).expect("创建临时目录失败");
        path
    }

    #[test]
    fn server_spec_uses_endpoint_host_and_application_uri() {
        let spec = CertificateSpec::for_server("opc.tcp://127.0.0.1:8840", "urn:dtsp:opcua:server")
            .expect("构造服务端证书描述失败");
        assert_eq!(spec.common_name, "server");
        assert!(spec.dns_names.contains(&"localhost".to_owned()));
        assert!(
            spec.ip_addresses
                .contains(&IpAddr::V4(std::net::Ipv4Addr::LOCALHOST))
        );
        assert_eq!(spec.application_uri, "urn:dtsp:opcua:server");
    }

    #[test]
    fn generated_certificate_is_parseable_and_time_valid() {
        let spec = CertificateSpec::for_client("urn:dtsp:opcua:client");
        let generated = generate_self_signed(&spec).expect("生成自签名证书失败");
        let info = inspect(&generated.certificate_der).expect("解析生成的证书失败");
        assert_eq!(info.subject_common_name.as_deref(), Some("client"));
        assert!(info.self_signed);
        validate_time(&info).expect("新证书应在有效期内");
        assert_eq!(info.sha256_fingerprint.len(), 64);
        assert_eq!(info.application_uris, vec!["urn:dtsp:opcua:client"]);
        assert!(info.dns_names.contains(&"localhost".to_owned()));
        validate_application_uri(&info, "urn:dtsp:opcua:client").expect("URI SAN 应匹配");
    }

    #[test]
    fn application_uri_and_endpoint_host_are_validated_from_san() {
        let spec = CertificateSpec::for_server("opc.tcp://127.0.0.1:8840", "urn:dtsp:opcua:server")
            .expect("构造服务端证书描述失败");
        let generated = generate_self_signed(&spec).expect("生成自签名证书失败");
        let info = inspect(&generated.certificate_der).expect("解析生成的证书失败");

        validate_application_uri(&info, "urn:dtsp:opcua:server").expect("URI SAN 应匹配");
        validate_endpoint_host(&info, "opc.tcp://127.0.0.1:8840").expect("IP SAN 应匹配");
        validate_endpoint_host(&info, "opc.tcp://localhost:8840").expect("DNS SAN 应匹配");

        let uri_error = validate_application_uri(&info, "urn:dtsp:opcua:other")
            .expect_err("不同 Application URI 应被拒绝");
        assert!(uri_error.to_string().contains("不包含 Application URI"));
        validate_endpoint_host(&info, "opc.tcp://192.0.2.10:8840")
            .expect_err("未覆盖的 endpoint IP 应被拒绝");
    }

    #[test]
    fn write_refuses_existing_files_without_overwrite() {
        let directory = temp_dir("write");
        let certificate = directory.join("client.der");
        let private_key = directory.join("client.key");
        let generated = generate_self_signed(&CertificateSpec::for_client("urn:dtsp:opcua:client"))
            .expect("生成自签名证书失败");

        write_generated(&certificate, &private_key, &generated, false).expect("首次写入应成功");
        let error = write_generated(&certificate, &private_key, &generated, false)
            .expect_err("重复写入应被拒绝");
        assert!(error.to_string().contains("拒绝覆盖"), "{error}");

        write_generated(&certificate, &private_key, &generated, true).expect("显式覆盖应成功");
        let _ = std::fs::remove_dir_all(directory);
    }
}
