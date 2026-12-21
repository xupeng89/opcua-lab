//! 服务端安全启动预检。
//!
//! 普通启动仍然只加载证书、不生成任何文件；这里把加载前能检查出的配置错误
//! 汇总成可展示的结果，并给出可执行的下一步（初始化命令或 TUI 初始化入口）。

use super::certificate::is_wildcard_endpoint;
use crate::security::{
    SecuritySettings, inspect_file, trust::list_trusted_certificates, validate_application_uri,
    validate_endpoint_host, validate_time,
};
use comm_config::OpcuaConfig;
use std::{
    fs,
    path::PathBuf,
    time::{SystemTime, UNIX_EPOCH},
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PrecheckSeverity {
    /// 安全模式下无法启动。
    Fatal,
    /// 能启动，但运维上需要关注。
    Warning,
}

impl PrecheckSeverity {
    pub fn label(self) -> &'static str {
        match self {
            Self::Fatal => "错误",
            Self::Warning => "警告",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PrecheckIssue {
    pub severity: PrecheckSeverity,
    pub message: String,
}

impl PrecheckIssue {
    fn fatal(message: impl Into<String>) -> Self {
        Self {
            severity: PrecheckSeverity::Fatal,
            message: message.into(),
        }
    }

    fn warning(message: impl Into<String>) -> Self {
        Self {
            severity: PrecheckSeverity::Warning,
            message: message.into(),
        }
    }
}

/// 单条 Server 连接的安全预检结果。
#[derive(Clone, Debug)]
pub struct ServerSecurityPrecheck {
    pub connection_id: String,
    pub endpoint: String,
    pub policy: String,
    pub mode: String,
    pub issues: Vec<PrecheckIssue>,
    pub certificate_path: Option<PathBuf>,
    pub private_key_path: Option<PathBuf>,
    pub trust_list: Option<PathBuf>,
    pub rejected_dir: Option<PathBuf>,
    pub trusted_files: usize,
    pub rejected_files: usize,
    /// 信任目录中解析成功的证书摘要（含解析失败的占位条目）。
    pub trusts: Vec<crate::security::TrustedCertificate>,
    /// 证书摘要：解析成功时可用于 TUI 安全页展示。
    pub certificate: Option<crate::security::CertificateInfo>,
}

impl ServerSecurityPrecheck {
    pub fn new(connection_id: &str, opcua: &OpcuaConfig) -> Self {
        let mut result = Self {
            connection_id: connection_id.to_owned(),
            endpoint: opcua.endpoint.clone(),
            policy: opcua.security_policy.clone(),
            mode: opcua.security_mode.clone(),
            issues: Vec::new(),
            certificate_path: None,
            private_key_path: None,
            trust_list: None,
            rejected_dir: None,
            trusted_files: 0,
            rejected_files: 0,
            trusts: Vec::new(),
            certificate: None,
        };

        let settings = match SecuritySettings::from_config(opcua) {
            Ok(settings) => settings,
            Err(error) => {
                result
                    .issues
                    .push(PrecheckIssue::fatal(format!("{error:#}")));
                return result;
            }
        };

        result.certificate_path = settings.certificate.clone();
        result.private_key_path = settings.private_key.clone();
        result.trust_list = settings.trust_list.clone();
        result.rejected_dir = settings.rejected_dir.clone();

        if let Err(error) = settings.validate_server_security() {
            result
                .issues
                .push(PrecheckIssue::fatal(format!("{error:#}")));
        }

        if !settings.is_secure() {
            result.issues.push(PrecheckIssue::warning(
                "安全策略为 None：仅用于本机/实验环境，凭据不会加密传输",
            ));
            return result;
        }

        let init_hint = "可执行 `opcua-server --init-security`，或在 Server TUI 预检页按 i 初始化";
        let Some(certificate_path) = settings.certificate.as_deref() else {
            result.issues.push(PrecheckIssue::fatal(format!(
                "未配置 certificate；{init_hint}"
            )));
            return result;
        };
        let Some(private_key_path) = settings.private_key.as_deref() else {
            result.issues.push(PrecheckIssue::fatal(format!(
                "未配置 private_key；{init_hint}"
            )));
            return result;
        };

        if !certificate_path.is_file() {
            result.issues.push(PrecheckIssue::fatal(format!(
                "证书不存在: {}；{init_hint}",
                certificate_path.display()
            )));
        }
        if !private_key_path.is_file() {
            result.issues.push(PrecheckIssue::fatal(format!(
                "私钥不存在: {}；{init_hint}",
                private_key_path.display()
            )));
        }

        if certificate_path.is_file() {
            match inspect_file(certificate_path) {
                Ok(info) => {
                    if let Err(error) = validate_time(&info) {
                        result
                            .issues
                            .push(PrecheckIssue::fatal(format!("证书不可用: {error:#}")));
                    } else if days_until_expiry(&info) < 30 {
                        result.issues.push(PrecheckIssue::warning(format!(
                            "证书将在 {} 天内过期（{}）",
                            days_until_expiry(&info),
                            certificate_path.display()
                        )));
                    }
                    if let Err(error) = validate_application_uri(&info, &settings.application_uri) {
                        result.issues.push(PrecheckIssue::fatal(format!(
                            "证书 Application URI 与连接配置不一致: {error:#}"
                        )));
                    }
                    if !is_wildcard_endpoint(&opcua.endpoint)
                        && let Err(error) = validate_endpoint_host(&info, &opcua.endpoint)
                    {
                        result.issues.push(PrecheckIssue::fatal(format!(
                            "证书 SAN 与 endpoint 不匹配: {error:#}"
                        )));
                    }
                    result.certificate = Some(info);
                }
                Err(error) => result
                    .issues
                    .push(PrecheckIssue::fatal(format!("证书解析失败: {error:#}"))),
            }
        }

        if let Some(trust_list) = settings.trust_list.as_deref() {
            result.trusts = list_trusted_certificates(trust_list);
            result.trusted_files = result.trusts.len();
            if result.trusted_files == 0 && !settings.accept_all {
                result.issues.push(PrecheckIssue::fatal(format!(
                    "信任目录为空或不存在: {}；请放入客户端 CA 或临时配置 accept_all = true（仅实验环境）",
                    trust_list.display()
                )));
            }
            for trusted in &result.trusts {
                let Some(info) = &trusted.info else {
                    result.issues.push(PrecheckIssue::warning(format!(
                        "信任证书解析失败: {}（{}）",
                        trusted.path.display(),
                        trusted.error.as_deref().unwrap_or("未知错误")
                    )));
                    continue;
                };
                if let Err(error) = validate_time(info) {
                    result.issues.push(PrecheckIssue::warning(format!(
                        "信任证书不可用: {}（{error:#}）",
                        trusted.path.display()
                    )));
                } else if days_until_expiry(info) < 30 {
                    result.issues.push(PrecheckIssue::warning(format!(
                        "信任证书将在 {} 天内过期: {}",
                        days_until_expiry(info),
                        trusted.path.display()
                    )));
                }
            }
        } else if !settings.accept_all {
            result.issues.push(PrecheckIssue::fatal(
                "未配置 trust_list，无法校验客户端证书",
            ));
        }

        if let Some(rejected_dir) = settings.rejected_dir.as_deref() {
            match crate::security::trust::list_rejected_certificates(rejected_dir) {
                Ok(entries) => result.rejected_files = entries.len(),
                Err(error) => result.issues.push(PrecheckIssue::warning(format!(
                    "读取 rejected 目录失败: {error:#}"
                ))),
            }
        } else {
            result.issues.push(PrecheckIssue::warning(
                "未配置 rejected_dir：被拒客户端证书不会留痕；在安全页按 c 写回配置路径".to_owned(),
            ));
        }

        result
    }

    pub fn has_fatal(&self) -> bool {
        self.issues
            .iter()
            .any(|issue| issue.severity == PrecheckSeverity::Fatal)
    }

    /// 一行一条的可展示文本；`[错误]` 表示无法启动。
    pub fn lines(&self) -> Vec<String> {
        self.issues
            .iter()
            .map(|issue| format!("[{}] {}", issue.severity.label(), issue.message))
            .collect()
    }
}

fn days_until_expiry(info: &crate::security::CertificateInfo) -> i64 {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_secs() as i64)
        .unwrap_or(0);
    (info.not_after_unix - now).max(0) / 86_400
}

/// 普通启动失败时的快速提示：只对安全连接给出初始化命令。
pub fn startup_hint(opcua: &OpcuaConfig, connection_id: &str) -> Option<String> {
    let precheck = ServerSecurityPrecheck::new(connection_id, opcua);
    if !precheck.has_fatal() {
        return None;
    }
    let lines = precheck.lines().join("\n  ");
    Some(format!(
        "连接 {connection_id} 的安全预检失败:\n  {lines}\n\
         修复后可重新运行 `opcua-server --init-security`（不会在启动时自动生成证书）"
    ))
}

/// 判断路径是否可作为 rejected 目录使用；预检页写回配置时复用。
pub fn default_rejected_dir(config_path: &std::path::Path) -> PathBuf {
    config_path
        .parent()
        .unwrap_or_else(|| std::path::Path::new("."))
        .join("pki")
        .join("rejected")
}

/// 检查目录是否存在且可写（通过创建目录表达意图），用于写回前的提示。
pub fn ensure_dir_ready(path: &std::path::Path) -> std::io::Result<()> {
    fs::create_dir_all(path)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::security::{CertificateSpec, generate_self_signed, write_generated};
    use comm_config::{OpcuaConfig, SecurityConfig, UserConfig};
    use std::{
        process,
        time::{SystemTime, UNIX_EPOCH},
    };

    fn temp_dir(name: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("系统时间应晚于 UNIX_EPOCH")
            .as_nanos();
        let path =
            std::env::temp_dir().join(format!("opcua-precheck-{name}-{}-{nanos}", process::id()));
        fs::create_dir_all(&path).expect("创建临时目录失败");
        path
    }

    fn secure_config(security: SecurityConfig) -> OpcuaConfig {
        OpcuaConfig {
            endpoint: "opc.tcp://127.0.0.1:4840".into(),
            application_uri: "urn:test:server".into(),
            namespace_uris: vec!["urn:test:ns".into()],
            namespace_aliases: Default::default(),
            security_policy: "Basic256Sha256".into(),
            security_mode: "SignAndEncrypt".into(),
            subscription: None,
            reliability: None,
            security: Some(security),
            discovery: None,
            events: None,
            lds_server: None,
            mapping_cache_path: None,
        }
    }

    fn security(paths: &std::path::Path) -> SecurityConfig {
        SecurityConfig {
            certificate: Some(paths.join("server.der").to_string_lossy().into_owned()),
            private_key: Some(paths.join("server.key").to_string_lossy().into_owned()),
            trust_list: Some(paths.join("trust").to_string_lossy().into_owned()),
            rejected_dir: Some(paths.join("rejected").to_string_lossy().into_owned()),
            users: vec![UserConfig {
                username: "operator".into(),
                password: "secret".into(),
                role: "admin".into(),
            }],
            ..SecurityConfig::default()
        }
    }

    #[test]
    fn missing_certificate_is_fatal_with_init_hint() {
        let directory = temp_dir("missing");
        let config = secure_config(security(&directory));
        let report = ServerSecurityPrecheck::new("server-a", &config);
        assert!(report.has_fatal());
        assert!(
            report
                .lines()
                .iter()
                .any(|line| line.contains("--init-security"))
        );
        assert!(
            report
                .lines()
                .iter()
                .any(|line| line.contains("信任目录为空"))
        );
        let _ = fs::remove_dir_all(directory);
    }

    #[test]
    fn generated_certificate_with_trusted_ca_passes() {
        let directory = temp_dir("ready");
        let config = secure_config(security(&directory));
        let spec = CertificateSpec::for_server(&config.endpoint, &config.application_uri).unwrap();
        let generated = generate_self_signed(&spec).unwrap();
        write_generated(
            &directory.join("server.der"),
            &directory.join("server.key"),
            &generated,
            false,
        )
        .unwrap();
        let trust = directory.join("trust");
        fs::create_dir_all(&trust).unwrap();
        fs::write(trust.join("ca.der"), &generated.certificate_der).unwrap();
        fs::create_dir_all(directory.join("rejected")).unwrap();

        let report = ServerSecurityPrecheck::new("server-a", &config);
        assert!(!report.has_fatal(), "{:?}", report.lines());
        assert_eq!(report.trusted_files, 1);
        assert_eq!(report.trusts.len(), 1);
        assert!(report.certificate.is_some());

        let _ = fs::remove_dir_all(directory);
    }

    #[test]
    fn certificate_uri_mismatch_is_fatal() {
        let directory = temp_dir("uri-mismatch");
        let config = secure_config(security(&directory));
        let spec = CertificateSpec::for_server(&config.endpoint, "urn:test:other").unwrap();
        let generated = generate_self_signed(&spec).unwrap();
        write_generated(
            &directory.join("server.der"),
            &directory.join("server.key"),
            &generated,
            false,
        )
        .unwrap();
        let trust = directory.join("trust");
        fs::create_dir_all(&trust).unwrap();
        fs::write(trust.join("ca.der"), &generated.certificate_der).unwrap();
        fs::create_dir_all(directory.join("rejected")).unwrap();

        let report = ServerSecurityPrecheck::new("server-a", &config);
        assert!(report.has_fatal());
        assert!(
            report
                .lines()
                .iter()
                .any(|line| line.contains("Application URI")),
            "{:?}",
            report.lines()
        );
        let _ = fs::remove_dir_all(directory);
    }

    #[test]
    fn certificate_endpoint_san_mismatch_is_fatal() {
        let directory = temp_dir("san-mismatch");
        let config = secure_config(security(&directory));
        let mut spec =
            CertificateSpec::for_server("opc.tcp://192.0.2.10:4840", "urn:test:server").unwrap();
        spec.dns_names.clear();
        spec.ip_addresses = vec![std::net::IpAddr::V4(std::net::Ipv4Addr::new(192, 0, 2, 10))];
        let generated = generate_self_signed(&spec).unwrap();
        write_generated(
            &directory.join("server.der"),
            &directory.join("server.key"),
            &generated,
            false,
        )
        .unwrap();
        let trust = directory.join("trust");
        fs::create_dir_all(&trust).unwrap();
        fs::write(trust.join("ca.der"), &generated.certificate_der).unwrap();
        fs::create_dir_all(directory.join("rejected")).unwrap();

        let report = ServerSecurityPrecheck::new("server-a", &config);
        assert!(report.has_fatal());
        assert!(
            report.lines().iter().any(|line| line.contains("SAN")),
            "{:?}",
            report.lines()
        );
        let _ = fs::remove_dir_all(directory);
    }

    #[test]
    fn insecure_profile_has_only_warning() {
        let directory = temp_dir("insecure");
        let mut config = secure_config(SecurityConfig::default());
        config.security_policy = "None".into();
        config.security_mode = "None".into();
        let report = ServerSecurityPrecheck::new("server-a", &config);
        assert!(!report.has_fatal());
        assert_eq!(report.issues.len(), 1);
        assert!(startup_hint(&config, "server-a").is_none());
        let _ = fs::remove_dir_all(directory);
    }
}
