//! OPC UA 安全策略、证书与用户认证配置。
//!
//! 支持 Basic256Sha256（以及 Aes128/Aes256 变体）与用户名密码登录；
//! 不含已废弃的 Basic128Rsa15/Basic256；服务端证书/私钥变更由 `server` 模块自动重载。

use anyhow::{Context, Result};
use comm_config::OpcuaConfig;
use open62541::{Certificate, DataType as _, PrivateKey, ua};
use std::{
    collections::HashSet,
    fs,
    path::{Path, PathBuf},
    time::UNIX_EPOCH,
};

mod certificate;
pub use certificate::{
    CertificateInfo, CertificateSpec, GeneratedCertificate, format_unix_utc_date,
    generate_self_signed, inspect, validate_application_uri, validate_endpoint_host,
    validate_key_pair, validate_time, write_generated,
};

mod initialize;
pub use initialize::{CertificateInitOutcome, initialize_server_certificates, inspect_file};

mod import;
pub use import::{ImportOutcome, import_signed_certificate};

mod precheck;
pub use precheck::{
    PrecheckIssue, PrecheckSeverity, ServerSecurityPrecheck, default_rejected_dir,
    ensure_dir_ready, startup_hint,
};

pub mod trust;
pub use trust::{
    RejectedCertificate, TrustMode, TrustPromotion, TrustedCertificate, count_certificate_files,
    find_issuer_certificate, is_certificate_trusted, list_rejected_certificates,
    list_trusted_certificates, suggested_trust_mode, trust_certificate,
};

pub mod ca;
mod openssl;
pub use ca::{
    CsrOutcome, LocalCa, SignedCsrOutcome, create_local_ca, generate_csr, issue_leaf,
    load_local_ca, sign_csr,
};

mod rotate;
pub use rotate::{
    RotationMode, RotationOutcome, RotationPlan, plan_server_rotation, rotate_server_leaf,
};

pub mod approval;
pub use approval::{
    ApprovalOptions, ApprovalOutcome, ApprovalPaths, ApprovalReport, ApprovalResult,
    RegisteredIdentity, approve_pending_csrs,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SecurityPolicy {
    None,
    Basic256Sha256,
    Aes128Sha256RsaOaep,
    Aes256Sha256RsaPss,
}

impl SecurityPolicy {
    pub fn parse(value: &str) -> Result<Self> {
        let parsed = match value.trim().to_ascii_lowercase().as_str() {
            "none" => Self::None,
            "basic256sha256" => Self::Basic256Sha256,
            "aes128_sha256_rsaoaep" | "aes128sha256rsaoaep" => Self::Aes128Sha256RsaOaep,
            "aes256_sha256_rsapss" | "aes256sha256rsapss" => Self::Aes256Sha256RsaPss,
            "basic128rsa15" | "basic256" => {
                anyhow::bail!("安全策略 {value} 已废弃，请使用 Basic256Sha256")
            }
            _ => anyhow::bail!("不支持的安全策略: {value}"),
        };
        Ok(parsed)
    }

    pub const fn uri(self) -> &'static str {
        match self {
            Self::None => "http://opcfoundation.org/UA/SecurityPolicy#None",
            Self::Basic256Sha256 => "http://opcfoundation.org/UA/SecurityPolicy#Basic256Sha256",
            Self::Aes128Sha256RsaOaep => {
                "http://opcfoundation.org/UA/SecurityPolicy#Aes128_Sha256_RsaOaep"
            }
            Self::Aes256Sha256RsaPss => {
                "http://opcfoundation.org/UA/SecurityPolicy#Aes256_Sha256_RsaPss"
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SecurityMode {
    None,
    Sign,
    SignAndEncrypt,
}

impl SecurityMode {
    pub fn parse(value: &str) -> Result<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "none" => Ok(Self::None),
            "sign" => Ok(Self::Sign),
            "signandencrypt" | "sign_and_encrypt" => Ok(Self::SignAndEncrypt),
            _ => anyhow::bail!("不支持的安全模式: {value}"),
        }
    }

    pub(crate) const fn to_ua(self) -> ua::MessageSecurityMode {
        match self {
            Self::None => ua::MessageSecurityMode::NONE,
            Self::Sign => ua::MessageSecurityMode::SIGN,
            Self::SignAndEncrypt => ua::MessageSecurityMode::SIGNANDENCRYPT,
        }
    }
}

/// 内置全权限角色：不受点位 read_roles/write_roles 限制。
pub const ADMIN_ROLE: &str = "admin";

/// 已解析的用户凭据。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UserAccount {
    pub username: String,
    pub password: String,
    pub role: String,
}

/// 一组可选的本端证书/私钥；客户端可在运行时切换。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CertificateGroup {
    pub name: String,
    pub certificate: PathBuf,
    pub private_key: PathBuf,
}

/// 客户端/服务端共用的安全配置。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SecuritySettings {
    pub policy: SecurityPolicy,
    pub mode: SecurityMode,
    pub application_uri: String,
    /// 当前启用组的证书路径；配置了 `certificate_groups` 时由当前组解析。
    pub certificate: Option<PathBuf>,
    /// 当前启用组的私钥路径；配置了 `certificate_groups` 时由当前组解析。
    pub private_key: Option<PathBuf>,
    /// 可选的多证书组；空表示继续使用旧的单证书字段。
    pub certificate_groups: Vec<CertificateGroup>,
    /// 当前启用的证书组；空表示使用第一组。
    pub active_certificate_group: Option<String>,
    pub trust_list: Option<PathBuf>,
    /// 服务端信任的客户端证书吊销列表目录（DER CRL）；客户端不使用。
    pub crl_list: Option<PathBuf>,
    /// 服务端：不受信对端证书落盘目录（rejected）；客户端不使用。
    pub rejected_dir: Option<PathBuf>,
    pub accept_all: bool,
    /// 仅服务端生效：安全模式下允许 None 通道建立会话（调试用）。
    /// 默认 false 时 None 通道只能执行 GetEndpoints/FindServers 等发现服务。
    pub allow_none_sessions: bool,
    pub username: Option<String>,
    pub password: Option<String>,
    /// 多用户凭据；服务端用于角色授权，客户端只使用 username/password。
    pub users: Vec<UserAccount>,
}

impl Default for SecuritySettings {
    fn default() -> Self {
        Self {
            policy: SecurityPolicy::None,
            mode: SecurityMode::None,
            application_uri: "urn:open62541.unconfigured.application".into(),
            certificate: None,
            private_key: None,
            certificate_groups: Vec::new(),
            active_certificate_group: None,
            trust_list: None,
            crl_list: None,
            rejected_dir: None,
            accept_all: false,
            allow_none_sessions: false,
            username: None,
            password: None,
            users: Vec::new(),
        }
    }
}

impl SecuritySettings {
    pub fn from_config(opcua: &OpcuaConfig) -> Result<Self> {
        let policy = SecurityPolicy::parse(&opcua.security_policy)?;
        let mode = SecurityMode::parse(&opcua.security_mode)?;

        match policy {
            SecurityPolicy::None => anyhow::ensure!(
                mode == SecurityMode::None,
                "security_policy = None 时 security_mode 必须为 None"
            ),
            _ => anyhow::ensure!(
                mode != SecurityMode::None,
                "启用安全策略时 security_mode 不能为 None"
            ),
        }

        let security = opcua.security.clone().unwrap_or_default();

        let mut certificate_groups = Vec::with_capacity(security.certificate_groups.len());
        let mut group_names = HashSet::new();
        for group in &security.certificate_groups {
            let name = group.name.trim();
            anyhow::ensure!(!name.is_empty(), "security.certificate_groups 组名不能为空");
            anyhow::ensure!(
                !group.certificate.trim().is_empty() && !group.private_key.trim().is_empty(),
                "security.certificate_groups 组 {name} 必须同时配置 certificate 与 private_key"
            );
            anyhow::ensure!(
                group_names.insert(name.to_owned()),
                "security.certificate_groups 组名重复: {name}"
            );
            certificate_groups.push(CertificateGroup {
                name: name.to_owned(),
                certificate: PathBuf::from(group.certificate.trim()),
                private_key: PathBuf::from(group.private_key.trim()),
            });
        }

        let (certificate, private_key, active_certificate_group) = if certificate_groups.is_empty()
        {
            anyhow::ensure!(
                security.active_certificate_group.is_none(),
                "配置 security.active_certificate_group 时必须同时配置 certificate_groups"
            );
            (
                security.certificate.clone().map(PathBuf::from),
                security.private_key.clone().map(PathBuf::from),
                None,
            )
        } else {
            let requested = security.active_certificate_group.as_deref().map(str::trim);
            let group = match requested {
                Some(name) => certificate_groups
                    .iter()
                    .find(|group| group.name == name)
                    .with_context(|| format!("找不到 active_certificate_group: {name}"))?,
                None => certificate_groups
                    .first()
                    .context("certificate_groups 不应为空")?,
            };
            (
                Some(group.certificate.clone()),
                Some(group.private_key.clone()),
                Some(group.name.clone()),
            )
        };

        if policy != SecurityPolicy::None {
            anyhow::ensure!(
                certificate.is_some() && private_key.is_some(),
                "启用安全策略时必须配置 security.certificate 与 security.private_key，或至少一组 certificate_groups"
            );
        }

        anyhow::ensure!(
            security.username.is_some() == security.password.is_some(),
            "security.username 与 security.password 必须同时配置"
        );
        anyhow::ensure!(
            security.users.is_empty()
                || (security.username.is_none() && security.password.is_none()),
            "security.users 不能与 security.username/password 同时配置"
        );

        let mut users: Vec<UserAccount> = security
            .users
            .iter()
            .map(|user| UserAccount {
                username: user.username.clone(),
                password: user.password.clone(),
                role: user.role.clone(),
            })
            .collect();

        let mut usernames = HashSet::new();
        for user in &users {
            anyhow::ensure!(!user.username.is_empty(), "security.users 用户名不能为空");
            anyhow::ensure!(!user.password.is_empty(), "security.users 密码不能为空");
            anyhow::ensure!(!user.role.is_empty(), "security.users 角色不能为空");
            anyhow::ensure!(
                usernames.insert(user.username.as_str()),
                "security.users 用户名重复: {}",
                user.username
            );
        }

        // 兼容旧的单用户配置：username/password 视为 admin，拥有全部权限。
        if users.is_empty()
            && let (Some(username), Some(password)) = (&security.username, &security.password)
        {
            users.push(UserAccount {
                username: username.clone(),
                password: password.clone(),
                role: ADMIN_ROLE.into(),
            });
        }

        anyhow::ensure!(
            users.is_empty() || policy != SecurityPolicy::None,
            "用户名密码登录必须配合安全策略（不支持明文令牌）"
        );

        Ok(Self {
            policy,
            mode,
            application_uri: opcua.application_uri.clone(),
            certificate,
            private_key,
            certificate_groups,
            active_certificate_group,
            trust_list: security.trust_list.map(PathBuf::from),
            crl_list: security.crl_list.map(PathBuf::from),
            rejected_dir: security.rejected_dir.map(PathBuf::from),
            accept_all: security.accept_all,
            allow_none_sessions: security.allow_none_sessions,
            username: security.username,
            password: security.password,
            users,
        })
    }

    pub fn is_secure(&self) -> bool {
        self.policy != SecurityPolicy::None
    }

    pub fn has_credentials(&self) -> bool {
        !self.users.is_empty()
    }

    /// 服务端启动前校验：启用安全策略时必须配置用户。
    ///
    /// 否则 open62541 会使用默认访问控制，匿名客户端可获得全部点位权限；
    /// 与 None 端点叠加就是“配了证书但没配认证”。
    pub fn validate_server_security(&self) -> Result<()> {
        anyhow::ensure!(
            !self.is_secure() || self.has_credentials(),
            "启用安全策略时必须配置 security.users（至少一个用户）；否则匿名客户端会获得全权限"
        );

        if let Some(rejected) = &self.rejected_dir {
            anyhow::ensure!(
                self.trust_list.is_some(),
                "配置 security.rejected_dir 时必须同时配置 security.trust_list，否则没有校验失败可记录"
            );
            if let Some(trust_list) = &self.trust_list {
                anyhow::ensure!(
                    !rejected.starts_with(trust_list),
                    "security.rejected_dir 不能位于 security.trust_list 内（{}）：写入会触发信任列表热重载循环",
                    trust_list.display()
                );
            }
        }

        Ok(())
    }

    /// 载入本端证书与私钥原始字节（DER/PEM 均可）。
    pub fn load_certificate_bytes(&self) -> Result<(Vec<u8>, Vec<u8>)> {
        let certificate_path = self
            .certificate
            .as_deref()
            .context("未配置 security.certificate")?;
        let private_key_path = self
            .private_key
            .as_deref()
            .context("未配置 security.private_key")?;

        let certificate = fs::read(certificate_path)
            .with_context(|| format!("读取证书失败: {}", certificate_path.display()))?;
        let private_key = fs::read(private_key_path)
            .with_context(|| format!("读取私钥失败: {}", private_key_path.display()))?;

        Ok((certificate, private_key))
    }

    /// 载入本端证书与私钥（DER/PEM 均可）。
    pub(crate) fn load_certificate(&self) -> Result<(Certificate, PrivateKey)> {
        let (certificate, private_key) = self.load_certificate_bytes()?;

        Ok((
            Certificate::from_bytes(&certificate),
            PrivateKey::from_bytes(&private_key),
        ))
    }

    /// 读取信任目录中的证书（DER 字节，用于链校验）。
    pub fn trust_certificates(&self) -> Result<Vec<Vec<u8>>> {
        let dir = self
            .trust_list
            .as_deref()
            .context("未配置 security.trust_list")?;
        read_der_files(dir, "信任证书")
    }

    /// 读取服务端 CRL 目录；未配置时返回空列表。
    pub fn trust_crls(&self) -> Result<Vec<Vec<u8>>> {
        let Some(dir) = self.crl_list.as_deref() else {
            return Ok(Vec::new());
        };
        read_der_files(dir, "吊销列表")
    }

    /// 构建服务端信任列表：信任证书 + 可选 CRL，用于 secureChannelPKI / sessionPKI。
    ///
    /// open62541 在加载 CRL 后，若证书签发者不被任何 CRL 覆盖会按吊销状态未知拒绝，
    /// 因此 `crl_list` 必须覆盖信任列表中的所有签发者。
    pub(crate) fn server_trust_list(&self) -> Result<ua::TrustListDataType> {
        let certificates = self.trust_certificates()?;
        let trusted: Vec<ua::String> = certificates.iter().map(|der| der_string(der)).collect();
        let mut trust_list = ua::TrustListDataType::init().with_trusted_certificates(&trusted);

        let crls = self.trust_crls()?;
        if !crls.is_empty() {
            let revoked: Vec<ua::String> = crls.iter().map(|der| der_string(der)).collect();
            trust_list = trust_list.with_trusted_crls(&revoked);
        }

        Ok(trust_list)
    }
}

type FileStamp = (u128, u64);

/// 客户端安全文件指纹监听器。
///
/// 客户端只在建连时读取证书/私钥/信任目录；运行中检测到文件变化后，需要主动
/// 断开重连，下一轮 `connect_checked` 才会重新读盘。本类型只记录指纹，不做 IO 重试。
#[derive(Debug, Clone, Default)]
pub struct SecurityFileWatcher {
    baseline: Vec<(PathBuf, Option<FileStamp>)>,
    active: bool,
}

impl SecurityFileWatcher {
    #[must_use]
    pub fn new(security: &SecuritySettings) -> Self {
        let baseline = security_file_stamps(security);
        Self {
            active: !baseline.is_empty(),
            baseline,
        }
    }

    /// 返回 `true` 表示安全文件发生变化；指纹同步更新，避免重复触发。
    pub fn changed(&mut self, security: &SecuritySettings) -> bool {
        if !self.active {
            return false;
        }
        let current = security_file_stamps(security);
        if current == self.baseline {
            return false;
        }
        self.baseline = current;
        true
    }
}

fn security_file_stamps(security: &SecuritySettings) -> Vec<(PathBuf, Option<FileStamp>)> {
    let mut stamps = Vec::new();
    for path in [
        security.certificate.as_deref(),
        security.private_key.as_deref(),
    ]
    .into_iter()
    .flatten()
    {
        stamps.push((path.to_path_buf(), file_stamp(path)));
    }
    if let Some(dir) = &security.trust_list {
        // 目录本身也入表：目录不存在→创建、空目录→有文件都能触发。
        stamps.push((dir.clone(), None));
        if let Ok(entries) = fs::read_dir(dir) {
            let mut files = entries
                .flatten()
                .map(|entry| entry.path())
                .filter(|path| path.is_file())
                .map(|path| {
                    let stamp = file_stamp(&path);
                    (path, stamp)
                })
                .collect::<Vec<_>>();
            files.sort_by(|left, right| left.0.cmp(&right.0));
            stamps.extend(files);
        }
    }
    stamps.sort_by(|left, right| left.0.cmp(&right.0));
    stamps
}

pub(crate) fn file_stamp(path: &Path) -> Option<FileStamp> {
    let metadata = fs::metadata(path).ok()?;
    let modified = metadata
        .modified()
        .ok()?
        .duration_since(UNIX_EPOCH)
        .ok()?
        .as_nanos();
    Some((modified, metadata.len()))
}

/// DER 可能包含 NUL 字节，不能走 ua::String::new（它按 C 字符串语义构造）。
fn der_string(der: &[u8]) -> ua::String {
    // SAFETY: ByteString 与 String 底层都是 UA_String，转换只改变语义。
    unsafe { ua::String::from_raw(ua::ByteString::new(der).into_raw()) }
}

fn read_der_files(dir: &Path, kind: &str) -> Result<Vec<Vec<u8>>> {
    let entries =
        fs::read_dir(dir).with_context(|| format!("读取{kind}目录失败: {}", dir.display()))?;

    let mut files = Vec::new();
    for entry in entries {
        let path = entry?.path();
        if !path.is_file() {
            continue;
        }

        let bytes =
            fs::read(&path).with_context(|| format!("读取{kind}失败: {}", path.display()))?;
        anyhow::ensure!(
            !bytes.starts_with(b"-----BEGIN"),
            "{kind}必须是 DER 格式: {}（PEM 可用 openssl x509/crl -outform der 转换）",
            path.display()
        );
        files.push(bytes);
    }

    anyhow::ensure!(!files.is_empty(), "{kind}目录为空: {}", dir.display());
    Ok(files)
}

impl SecuritySettings {
    /// 用信任目录里的证书构建链校验器。
    ///
    /// 底层是 mbedtls memory store：校验签名链与有效期；CRL 仍未启用。
    /// 信任目录应放根 CA（或直接信任的叶子）证书，不再要求与被校验证书逐字节相同。
    pub(crate) fn certificate_verification(&self) -> Result<ua::CertificateVerification> {
        let certificates = self.trust_certificates()?;
        let trusted: Vec<ua::String> = certificates.iter().map(|der| der_string(der)).collect();
        let trust_list = ua::TrustListDataType::init().with_trusted_certificates(&trusted);
        Ok(ua::CertificateVerification::memory_store(
            &ua::NodeId::numeric(
                0,
                open62541_sys::UA_NS0ID_SERVERCONFIGURATION_CERTIFICATEGROUPS_DEFAULTAPPLICATIONGROUP,
            ),
            Some(&trust_list),
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use comm_config::{CertificateGroupConfig, OpcuaConfig, SecurityConfig, UserConfig};

    fn opcua(policy: &str, mode: &str, security: Option<SecurityConfig>) -> OpcuaConfig {
        OpcuaConfig {
            endpoint: "opc.tcp://127.0.0.1:4840".into(),
            application_uri: "urn:test".into(),
            namespace_uris: vec!["urn:test:ns".into()],
            namespace_aliases: Default::default(),
            security_policy: policy.into(),
            security_mode: mode.into(),
            subscription: None,
            reliability: None,
            security,
            discovery: None,
            events: None,
            lds_server: None,
            mapping_cache_path: None,
        }
    }

    #[test]
    fn insecure_default_requires_no_certificates() {
        let settings = SecuritySettings::from_config(&opcua("None", "None", None)).unwrap();
        assert!(!settings.is_secure());
        assert_eq!(settings.mode.to_ua(), ua::MessageSecurityMode::NONE);
    }

    #[test]
    fn certificate_groups_resolve_active_group_and_validate_names() {
        let security = SecurityConfig {
            certificate_groups: vec![
                CertificateGroupConfig {
                    name: "alpha".into(),
                    certificate: "alpha.der".into(),
                    private_key: "alpha.key".into(),
                },
                CertificateGroupConfig {
                    name: "beta".into(),
                    certificate: "beta.der".into(),
                    private_key: "beta.key".into(),
                },
            ],
            active_certificate_group: Some("beta".into()),
            ..SecurityConfig::default()
        };
        let settings = SecuritySettings::from_config(&opcua(
            "Basic256Sha256",
            "SignAndEncrypt",
            Some(security),
        ))
        .unwrap();
        assert_eq!(settings.active_certificate_group.as_deref(), Some("beta"));
        assert_eq!(settings.certificate, Some("beta.der".into()));
        assert_eq!(settings.private_key, Some("beta.key".into()));

        let first = SecurityConfig {
            certificate_groups: vec![CertificateGroupConfig {
                name: "alpha".into(),
                certificate: "alpha.der".into(),
                private_key: "alpha.key".into(),
            }],
            ..SecurityConfig::default()
        };
        let settings =
            SecuritySettings::from_config(&opcua("Basic256Sha256", "SignAndEncrypt", Some(first)))
                .unwrap();
        assert_eq!(settings.active_certificate_group.as_deref(), Some("alpha"));

        let duplicate = SecurityConfig {
            certificate_groups: vec![
                CertificateGroupConfig {
                    name: "same".into(),
                    certificate: "a.der".into(),
                    private_key: "a.key".into(),
                },
                CertificateGroupConfig {
                    name: "same".into(),
                    certificate: "b.der".into(),
                    private_key: "b.key".into(),
                },
            ],
            ..SecurityConfig::default()
        };
        assert!(
            SecuritySettings::from_config(&opcua(
                "Basic256Sha256",
                "SignAndEncrypt",
                Some(duplicate)
            ))
            .is_err()
        );
    }

    #[test]
    fn secure_requires_certificate_and_non_none_mode() {
        assert!(SecuritySettings::from_config(&opcua("Basic256Sha256", "None", None)).is_err());
        assert!(
            SecuritySettings::from_config(&opcua("Basic256Sha256", "SignAndEncrypt", None))
                .is_err()
        );

        let security = SecurityConfig {
            certificate: Some("cert.der".into()),
            private_key: Some("key.der".into()),
            ..SecurityConfig::default()
        };
        let settings = SecuritySettings::from_config(&opcua(
            "Basic256Sha256",
            "SignAndEncrypt",
            Some(security),
        ))
        .unwrap();
        assert!(settings.is_secure());
    }

    #[test]
    fn secure_server_requires_users() {
        let secure = SecuritySettings {
            policy: SecurityPolicy::Basic256Sha256,
            mode: SecurityMode::SignAndEncrypt,
            ..SecuritySettings::default()
        };
        assert!(
            secure.validate_server_security().is_err(),
            "安全模式下无用户应拒绝启动服务端"
        );

        let with_user = SecuritySettings {
            users: vec![UserAccount {
                username: "operator".into(),
                password: "secret".into(),
                role: ADMIN_ROLE.into(),
            }],
            ..secure
        };
        assert!(with_user.validate_server_security().is_ok());
        assert!(
            SecuritySettings::default()
                .validate_server_security()
                .is_ok()
        );
    }

    #[test]
    fn deprecated_and_unknown_policies_are_rejected() {
        assert!(SecuritySettings::from_config(&opcua("Basic128Rsa15", "Sign", None)).is_err());
        assert!(SecuritySettings::from_config(&opcua("Unknown", "Sign", None)).is_err());
        assert!(SecuritySettings::from_config(&opcua("None", "Sign", None)).is_err());
    }

    #[test]
    fn pem_trust_certificates_are_rejected() {
        let dir = std::env::temp_dir().join(format!("opcua-lab-trust-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("ca.pem"), b"-----BEGIN CERTIFICATE-----\n").unwrap();

        let settings = SecuritySettings {
            trust_list: Some(dir.clone()),
            ..SecuritySettings::default()
        };
        assert!(settings.trust_certificates().is_err());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn security_file_watcher_detects_trust_changes() {
        let dir = std::env::temp_dir().join(format!(
            "opcua-lab-trust-watch-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&dir).unwrap();
        let ca = dir.join("ca.der");
        fs::write(&ca, b"ca-v1").unwrap();

        let settings = SecuritySettings {
            trust_list: Some(dir.clone()),
            ..SecuritySettings::default()
        };
        let mut watcher = SecurityFileWatcher::new(&settings);
        assert!(!watcher.changed(&settings), "未变化不应触发");

        fs::write(&ca, b"ca-v2-longer").unwrap();
        assert!(watcher.changed(&settings), "证书内容变化应触发");
        assert!(!watcher.changed(&settings), "同一变化只触发一次");

        fs::write(dir.join("new-root.der"), b"new-root").unwrap();
        assert!(watcher.changed(&settings), "新增证书应触发");

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn security_file_watcher_ignores_insecure_settings() {
        let settings = SecuritySettings::default();
        let mut watcher = SecurityFileWatcher::new(&settings);
        assert!(!watcher.changed(&settings));
    }

    #[test]
    fn username_and_password_must_come_together() {
        let only_user = SecurityConfig {
            username: Some("operator".into()),
            ..SecurityConfig::default()
        };
        assert!(SecuritySettings::from_config(&opcua("None", "None", Some(only_user))).is_err());
    }

    fn secure_config(security: SecurityConfig) -> OpcuaConfig {
        opcua(
            "Basic256Sha256",
            "SignAndEncrypt",
            Some(SecurityConfig {
                certificate: Some("cert.der".into()),
                private_key: Some("key.der".into()),
                ..security
            }),
        )
    }

    #[test]
    fn single_credentials_become_admin() {
        let security = SecurityConfig {
            username: Some("operator".into()),
            password: Some("secret".into()),
            ..SecurityConfig::default()
        };
        let settings = SecuritySettings::from_config(&secure_config(security)).unwrap();

        assert!(settings.has_credentials());
        assert_eq!(settings.users.len(), 1);
        assert_eq!(settings.users[0].role, ADMIN_ROLE);
    }

    #[test]
    fn users_and_single_credentials_cannot_be_combined() {
        let security = SecurityConfig {
            username: Some("operator".into()),
            password: Some("secret".into()),
            users: vec![UserConfig {
                username: "viewer".into(),
                password: "viewer".into(),
                role: "viewer".into(),
            }],
            ..SecurityConfig::default()
        };
        assert!(SecuritySettings::from_config(&secure_config(security)).is_err());
    }

    #[test]
    fn duplicate_usernames_are_rejected() {
        let user = UserConfig {
            username: "operator".into(),
            password: "secret".into(),
            role: "operator".into(),
        };
        let security = SecurityConfig {
            users: vec![user.clone(), user],
            ..SecurityConfig::default()
        };
        assert!(SecuritySettings::from_config(&secure_config(security)).is_err());
    }
}
