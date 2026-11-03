//! OPC UA 安全策略、证书与用户认证配置。
//!
//! 支持 Basic256Sha256（以及 Aes128/Aes256 变体）与用户名密码登录；
//! 不含已废弃的 Basic128Rsa15/Basic256，也不做证书自动更新。

use anyhow::{Context, Result};
use comm_config::OpcuaConfig;
use open62541::{Certificate, CustomCertificateVerification, PrivateKey, ua};
use std::{
    fs,
    path::{Path, PathBuf},
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SecurityPolicy {
    None,
    Basic256Sha256,
    Aes128Sha256RsaOaep,
    Aes256Sha256RsaPss,
}

impl SecurityPolicy {
    fn parse(value: &str) -> Result<Self> {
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
    fn parse(value: &str) -> Result<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "none" => Ok(Self::None),
            "sign" => Ok(Self::Sign),
            "signandencrypt" | "sign_and_encrypt" => Ok(Self::SignAndEncrypt),
            _ => anyhow::bail!("不支持的安全模式: {value}"),
        }
    }

    pub const fn to_ua(self) -> ua::MessageSecurityMode {
        match self {
            Self::None => ua::MessageSecurityMode::NONE,
            Self::Sign => ua::MessageSecurityMode::SIGN,
            Self::SignAndEncrypt => ua::MessageSecurityMode::SIGNANDENCRYPT,
        }
    }
}

/// 客户端/服务端共用的安全配置。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SecuritySettings {
    pub policy: SecurityPolicy,
    pub mode: SecurityMode,
    pub application_uri: String,
    pub certificate: Option<PathBuf>,
    pub private_key: Option<PathBuf>,
    pub trust_list: Option<PathBuf>,
    pub accept_all: bool,
    pub username: Option<String>,
    pub password: Option<String>,
}

impl Default for SecuritySettings {
    fn default() -> Self {
        Self {
            policy: SecurityPolicy::None,
            mode: SecurityMode::None,
            application_uri: "urn:open62541.unconfigured.application".into(),
            certificate: None,
            private_key: None,
            trust_list: None,
            accept_all: false,
            username: None,
            password: None,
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

        if policy != SecurityPolicy::None {
            anyhow::ensure!(
                security.certificate.is_some() && security.private_key.is_some(),
                "启用安全策略时必须配置 security.certificate 与 security.private_key"
            );
        }

        anyhow::ensure!(
            security.username.is_some() == security.password.is_some(),
            "security.username 与 security.password 必须同时配置"
        );
        anyhow::ensure!(
            security.username.is_none() || policy != SecurityPolicy::None,
            "用户名密码登录必须配合安全策略（不支持明文令牌）"
        );

        Ok(Self {
            policy,
            mode,
            application_uri: opcua.application_uri.clone(),
            certificate: security.certificate.map(PathBuf::from),
            private_key: security.private_key.map(PathBuf::from),
            trust_list: security.trust_list.map(PathBuf::from),
            accept_all: security.accept_all,
            username: security.username,
            password: security.password,
        })
    }

    pub fn is_secure(&self) -> bool {
        self.policy != SecurityPolicy::None
    }

    pub fn has_credentials(&self) -> bool {
        self.username.is_some() && self.password.is_some()
    }

    /// 载入本端证书与私钥（DER/PEM 均可）。
    pub fn load_certificate(&self) -> Result<(Certificate, PrivateKey)> {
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

        Ok((
            Certificate::from_bytes(&certificate),
            PrivateKey::from_bytes(&private_key),
        ))
    }

    /// 读取信任目录中的证书（DER 字节，用于精确匹配校验）。
    pub fn trust_certificates(&self) -> Result<Vec<Vec<u8>>> {
        let dir = self
            .trust_list
            .as_deref()
            .context("未配置 security.trust_list")?;
        read_der_files(dir)
    }
}

fn read_der_files(dir: &Path) -> Result<Vec<Vec<u8>>> {
    let entries =
        fs::read_dir(dir).with_context(|| format!("读取信任目录失败: {}", dir.display()))?;

    let mut certificates = Vec::new();
    for entry in entries {
        let path = entry?.path();
        if !path.is_file() {
            continue;
        }

        let bytes =
            fs::read(&path).with_context(|| format!("读取信任证书失败: {}", path.display()))?;
        anyhow::ensure!(
            !bytes.starts_with(b"-----BEGIN"),
            "信任证书必须是 DER 格式: {}（可用 openssl x509 -in cert.pem -outform der 转换）",
            path.display()
        );
        certificates.push(bytes);
    }

    anyhow::ensure!(!certificates.is_empty(), "信任目录为空: {}", dir.display());
    Ok(certificates)
}

/// 按 DER 字节精确匹配信任证书；不校验证书链、有效期与 CRL。
pub struct TrustListVerifier {
    certificates: Vec<Vec<u8>>,
}

impl TrustListVerifier {
    pub fn new(certificates: Vec<Vec<u8>>) -> Self {
        Self { certificates }
    }
}

impl CustomCertificateVerification for TrustListVerifier {
    fn verify_certificate(&self, certificate: &ua::ByteString) -> ua::StatusCode {
        match certificate.as_bytes() {
            Some(bytes) if self.certificates.iter().any(|trusted| trusted == bytes) => {
                ua::StatusCode::GOOD
            }
            _ => ua::StatusCode::BADSECURITYCHECKSFAILED,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use comm_config::{OpcuaConfig, SecurityConfig};

    fn opcua(policy: &str, mode: &str, security: Option<SecurityConfig>) -> OpcuaConfig {
        OpcuaConfig {
            endpoint: "opc.tcp://127.0.0.1:4840".into(),
            application_uri: "urn:test".into(),
            namespace_uri: "urn:test:ns".into(),
            security_policy: policy.into(),
            security_mode: mode.into(),
            subscription: None,
            reliability: None,
            security,
        }
    }

    #[test]
    fn insecure_default_requires_no_certificates() {
        let settings = SecuritySettings::from_config(&opcua("None", "None", None)).unwrap();
        assert!(!settings.is_secure());
        assert_eq!(settings.mode.to_ua(), ua::MessageSecurityMode::NONE);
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
    fn deprecated_and_unknown_policies_are_rejected() {
        assert!(SecuritySettings::from_config(&opcua("Basic128Rsa15", "Sign", None)).is_err());
        assert!(SecuritySettings::from_config(&opcua("Unknown", "Sign", None)).is_err());
        assert!(SecuritySettings::from_config(&opcua("None", "Sign", None)).is_err());
    }

    #[test]
    fn trust_list_verifier_matches_exact_der() {
        let trusted = b"trusted-certificate".to_vec();
        let verifier = TrustListVerifier::new(vec![trusted.clone()]);

        assert!(
            verifier
                .verify_certificate(&ua::ByteString::new(&trusted))
                .is_good()
        );
        assert!(
            verifier
                .verify_certificate(&ua::ByteString::new(b"unknown"))
                .is_bad()
        );
    }

    #[test]
    fn username_and_password_must_come_together() {
        let only_user = SecurityConfig {
            username: Some("operator".into()),
            ..SecurityConfig::default()
        };
        assert!(SecuritySettings::from_config(&opcua("None", "None", Some(only_user))).is_err());
    }
}
