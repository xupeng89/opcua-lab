//! OPC UA 安全策略、证书与用户认证配置。
//!
//! 支持 Basic256Sha256（以及 Aes128/Aes256 变体）与用户名密码登录；
//! 不含已废弃的 Basic128Rsa15/Basic256；服务端证书/私钥/信任目录变更需重启 Server 生效。

use anyhow::{Context, Result};
use comm_config::OpcuaConfig;
use opcua::{
    crypto::{CertificateStore, CertificateValidator, SecurityPolicy as UaSecurityPolicy, X509},
    types::{Error as UaError, MessageSecurityMode as UaMessageSecurityMode, StatusCode},
};
use std::{
    collections::HashSet,
    fs,
    path::{Path, PathBuf},
    time::UNIX_EPOCH,
};
use x509_parser::prelude::{FromDer, X509Certificate};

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
    RejectedCertificate, ServerTrustPromotion, TrustMode, TrustPromotion, TrustedCertificate,
    count_certificate_files, find_issuer_certificate, is_certificate_trusted,
    list_rejected_certificates, list_trusted_certificates, suggested_trust_mode, trust_certificate,
    trust_server_certificate,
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

    pub const fn to_ua(self) -> UaSecurityPolicy {
        match self {
            Self::None => UaSecurityPolicy::None,
            Self::Basic256Sha256 => UaSecurityPolicy::Basic256Sha256,
            Self::Aes128Sha256RsaOaep => UaSecurityPolicy::Aes128Sha256RsaOaep,
            Self::Aes256Sha256RsaPss => UaSecurityPolicy::Aes256Sha256RsaPss,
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

    pub const fn to_ua(self) -> UaMessageSecurityMode {
        match self {
            Self::None => UaMessageSecurityMode::None,
            Self::Sign => UaMessageSecurityMode::Sign,
            Self::SignAndEncrypt => UaMessageSecurityMode::SignAndEncrypt,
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
            application_uri: "urn:opcua-lab.unconfigured.application".into(),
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
    /// 否则未认证客户端可能获得点位权限；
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

    /// 当前启用的证书与私钥路径。
    pub fn certificate_paths(&self) -> Result<(&Path, &Path)> {
        let certificate_path = self
            .certificate
            .as_deref()
            .context("未配置 security.certificate")?;
        let private_key_path = self
            .private_key
            .as_deref()
            .context("未配置 security.private_key")?;
        Ok((certificate_path, private_key_path))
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
    /// 构建文件系统信任校验器（客户端与测试使用）。
    ///
    /// 校验规则：先检查 rejected 目录（拒绝优先），再检查 trusted 目录中是否有
    /// 指纹相同的证书，或存在能验签叶子证书的 CA；同时检查有效期、hostname 与
    /// application URI。失败时把证书按规范文件名写入 rejected 目录。
    pub fn file_validator(&self) -> FileTrustValidator {
        FileTrustValidator {
            trust_dir: self.trust_list.clone(),
            rejected_dir: self.rejected_dir.clone(),
            accept_all: self.accept_all,
            check_time: true,
        }
    }

    /// 生成服务端/客户端可用的临时 PKI 目录布局（仅本端证书/私钥 + 预先规范化的 trusted）。
    ///
    /// `trust_own_cert` 仅供服务端使用：async-opcua 0.20.1 服务端的信任库只按 `trusted/`
    /// 下的精确指纹文件判定（不走 CA 链），而 Server TUI 的本机监控连接复用服务端自身
    /// 证书当客户端证书，必须把自身证书也放进 `trusted/`，否则监控连接会被服务端自己拒绝。
    pub(crate) fn prepare_pki_dir(&self, label: &str, trust_own_cert: bool) -> Result<PkiLayout> {
        PkiLayout::prepare(self, label, trust_own_cert)
    }
}

/// 文件系统信任校验器（async-opcua `CertificateValidator`）。
#[derive(Clone, Debug)]
pub struct FileTrustValidator {
    pub trust_dir: Option<PathBuf>,
    pub rejected_dir: Option<PathBuf>,
    pub accept_all: bool,
    pub check_time: bool,
}

impl CertificateValidator for FileTrustValidator {
    fn validate(
        &self,
        certificate: &X509,
        context: &opcua::crypto::CertificateValidationContext<'_>,
    ) -> Result<(), UaError> {
        if self.accept_all {
            return Ok(());
        }
        let der = certificate
            .to_der()
            .map_err(|_| UaError::new(StatusCode::BadCertificateInvalid, "无法编码证书 DER"))?;
        let canonical = CertificateStore::cert_file_name(certificate);
        if let Some(rejected) = &self.rejected_dir
            && rejected.join(&canonical).exists()
        {
            return Err(UaError::new(
                StatusCode::BadSecurityChecksFailed,
                format!("证书 {canonical} 在 rejected 目录中，拒绝信任"),
            ));
        }
        let trusted = self
            .trust_dir
            .as_deref()
            .is_some_and(|dir| certificate_trusted_in_dir(&der, dir).unwrap_or(false));
        if !trusted {
            if let Some(rejected) = &self.rejected_dir {
                let _ = fs::create_dir_all(rejected);
                let _ = fs::write(rejected.join(&canonical), &der);
            }
            return Err(UaError::new(
                StatusCode::BadCertificateUntrusted,
                format!("证书 {canonical} 不在信任目录中"),
            ));
        }
        if self.check_time {
            let info = inspect(&der).map_err(|error| {
                UaError::new(StatusCode::BadCertificateInvalid, format!("{error:#}"))
            })?;
            if validate_time(&info).is_err() {
                return Err(UaError::new(
                    StatusCode::BadCertificateTimeInvalid,
                    "证书已过期或尚未生效",
                ));
            }
        }
        if let Some(hostname) = context.hostname
            && certificate.is_hostname_valid(hostname).is_err()
        {
            return Err(UaError::new(
                StatusCode::BadCertificateHostNameInvalid,
                format!("证书 hostname 不匹配: {hostname}"),
            ));
        }
        if let Some(uri) = context.application_uri
            && certificate.is_application_uri_valid(uri).is_err()
        {
            return Err(UaError::new(
                StatusCode::BadCertificateUriInvalid,
                format!("证书 Application URI 不匹配: {uri}"),
            ));
        }
        Ok(())
    }
}

fn certificate_trusted_in_dir(leaf_der: &[u8], trust_dir: &Path) -> Result<bool> {
    let info = inspect(leaf_der)?;
    let (_, leaf) = X509Certificate::from_der(leaf_der)
        .map_err(|error| anyhow::anyhow!("证书 DER 解析失败: {error}"))?;
    let Ok(entries) = fs::read_dir(trust_dir) else {
        return Ok(false);
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        let Ok(bytes) = fs::read(&path) else {
            continue;
        };
        if bytes.starts_with(b"-----BEGIN") {
            let Ok((_, pem)) = x509_parser::pem::parse_x509_pem(&bytes) else {
                continue;
            };
            if certificate_matches(&pem.contents, &info, &leaf, &pem.contents) {
                return Ok(true);
            }
            continue;
        }
        if certificate_matches(&bytes, &info, &leaf, &bytes) {
            return Ok(true);
        }
    }
    Ok(false)
}

fn certificate_matches(
    candidate_der: &[u8],
    leaf_info: &CertificateInfo,
    leaf: &X509Certificate<'_>,
    candidate_der_for_parse: &[u8],
) -> bool {
    let Ok(candidate_info) = inspect(candidate_der) else {
        return false;
    };
    if candidate_info.sha256_fingerprint == leaf_info.sha256_fingerprint {
        return true;
    }
    let Ok((_, candidate)) = X509Certificate::from_der(candidate_der_for_parse) else {
        return false;
    };
    candidate.is_ca()
        && leaf.issuer() == candidate.subject()
        && leaf
            .verify_signature(Some(&candidate.tbs_certificate.subject_pki))
            .is_ok()
}

/// 临时 PKI 目录布局：own/cert.der、private/private.pem、trusted/、rejected/。
///
/// async-opcua 服务端只接受相对 PKI 根目录的证书路径，且 trusted 目录按规范文件名
/// 匹配；这里把配置里的任意路径证书/私钥/信任目录规范化到独立临时目录，避免修改
/// 用户配置布局。
#[derive(Debug)]
pub(crate) struct PkiLayout {
    pub(crate) root: PathBuf,
    pub(crate) certificate_rel: PathBuf,
    pub(crate) private_key_rel: PathBuf,
}

impl PkiLayout {
    pub(crate) fn prepare(
        security: &SecuritySettings,
        label: &str,
        trust_own_cert: bool,
    ) -> Result<Self> {
        use std::sync::atomic::{AtomicU64, Ordering};
        static SEQ: AtomicU64 = AtomicU64::new(1);
        let seq = SEQ.fetch_add(1, Ordering::Relaxed);
        let root = std::env::temp_dir().join(format!(
            "opcua-lab-pki-{}-{label}-{seq}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(root.join("own"))?;
        fs::create_dir_all(root.join("private"))?;
        fs::create_dir_all(root.join("trusted"))?;
        fs::create_dir_all(root.join("rejected"))?;

        let certificate_rel = PathBuf::from("own/cert.der");
        let private_key_rel = PathBuf::from("private/private.pem");
        let mut trusted_names = HashSet::new();
        if let (Some(cert_path), Some(key_path)) = (
            security.certificate.as_deref(),
            security.private_key.as_deref(),
        ) {
            let cert_bytes = fs::read(cert_path)
                .with_context(|| format!("读取证书失败: {}", cert_path.display()))?;
            let cert_der = if cert_bytes.starts_with(b"-----BEGIN") {
                X509::from_pem(&cert_bytes)
                    .map_err(|_| anyhow::anyhow!("解析 PEM 证书失败"))?
                    .to_der()
                    .map_err(|_| anyhow::anyhow!("转换 PEM 证书失败"))?
            } else {
                cert_bytes
            };
            if trust_own_cert && let Ok(x509) = X509::from_der(&cert_der) {
                let name = CertificateStore::cert_file_name(&x509);
                trusted_names.insert(name.clone());
                let _ = fs::write(root.join("trusted").join(name), &cert_der);
            }
            fs::write(root.join(&certificate_rel), cert_der)?;
            let key_bytes = fs::read(key_path)
                .with_context(|| format!("读取私钥失败: {}", key_path.display()))?;
            fs::write(root.join(&private_key_rel), key_bytes)?;
        }

        // 将 trust_list 中每张证书按 async-opcua 规范文件名写入 trusted/。
        if let Some(trust_list) = &security.trust_list
            && let Ok(entries) = fs::read_dir(trust_list)
        {
            for entry in entries.flatten() {
                let path = entry.path();
                if !path.is_file() {
                    continue;
                }
                let Ok(bytes) = fs::read(&path) else {
                    continue;
                };
                let x509 = if bytes.starts_with(b"-----BEGIN") {
                    X509::from_pem(&bytes)
                } else {
                    X509::from_der(&bytes)
                };
                let Ok(x509) = x509 else {
                    continue;
                };
                if let Ok(der) = x509.to_der() {
                    let name = CertificateStore::cert_file_name(&x509);
                    trusted_names.insert(name.clone());
                    let _ = fs::write(root.join("trusted").join(name), der);
                }
            }
        }
        // 外部 rejected 目录中的证书也按规范名放入 rejected/；若同一张证书已被显式
        // 提升进信任目录，则保留原 rejected 文件但不带入临时 rejected/，否则
        // async-opcua 的“rejected 优先”会让刚提升的证书在重启后仍被拒绝。
        if let Some(rejected_dir) = &security.rejected_dir
            && let Ok(entries) = fs::read_dir(rejected_dir)
        {
            for entry in entries.flatten() {
                let path = entry.path();
                if !path.is_file() {
                    continue;
                }
                let Ok(bytes) = fs::read(&path) else {
                    continue;
                };
                let x509 = if bytes.starts_with(b"-----BEGIN") {
                    X509::from_pem(&bytes)
                } else {
                    X509::from_der(&bytes)
                };
                let Ok(x509) = x509 else {
                    continue;
                };
                if let Ok(der) = x509.to_der() {
                    let name = CertificateStore::cert_file_name(&x509);
                    if trusted_names.contains(&name) {
                        continue;
                    }
                    let _ = fs::write(root.join("rejected").join(name), der);
                }
            }
        }
        Ok(Self {
            root,
            certificate_rel,
            private_key_rel,
        })
    }

    pub(crate) fn pki_dir(&self) -> &Path {
        &self.root
    }
}

impl Drop for PkiLayout {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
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
    fn prepare_pki_layout_skips_rejected_entry_already_trusted() {
        let root = std::env::temp_dir().join(format!(
            "opcua-lab-pki-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let trust = root.join("trust");
        let rejected = root.join("rejected");
        fs::create_dir_all(&trust).unwrap();
        fs::create_dir_all(&rejected).unwrap();
        let trusted_cert = certificate::generate_self_signed(
            &certificate::CertificateSpec::for_client("urn:test:trusted"),
        )
        .unwrap();
        let rejected_cert = certificate::generate_self_signed(
            &certificate::CertificateSpec::for_client("urn:test:rejected-only"),
        )
        .unwrap();
        fs::write(trust.join("client.der"), &trusted_cert.certificate_der).unwrap();
        fs::write(rejected.join("client.der"), &trusted_cert.certificate_der).unwrap();
        fs::write(rejected.join("other.der"), &rejected_cert.certificate_der).unwrap();
        let settings = SecuritySettings {
            trust_list: Some(trust),
            rejected_dir: Some(rejected),
            ..SecuritySettings::default()
        };
        let layout = PkiLayout::prepare(&settings, "skip-rejected", false).unwrap();
        let trusted_x509 = X509::from_der(&trusted_cert.certificate_der).unwrap();
        let rejected_x509 = X509::from_der(&rejected_cert.certificate_der).unwrap();
        let trusted_name = CertificateStore::cert_file_name(&trusted_x509);
        let rejected_name = CertificateStore::cert_file_name(&rejected_x509);
        assert!(layout.root.join("trusted").join(&trusted_name).is_file());
        assert!(!layout.root.join("rejected").join(&trusted_name).exists());
        assert!(layout.root.join("rejected").join(&rejected_name).is_file());

        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn insecure_default_requires_no_certificates() {
        let settings = SecuritySettings::from_config(&opcua("None", "None", None)).unwrap();
        assert!(!settings.is_secure());
        assert_eq!(settings.mode.to_ua(), UaMessageSecurityMode::None);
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
