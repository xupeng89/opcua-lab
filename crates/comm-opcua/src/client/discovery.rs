//! 端点发现：先 `GetEndpoints`，再按安全偏好选端点。
//!
//! 目的不是替代配置里的 endpoint，而是**在握手前把配置与服务端能力对齐**：
//! 配错策略时立刻拿到“服务端提供了哪些端点”，而不是在安全握手阶段收到一条
//! 难以定位的 BadSecurityPolicyRejected。
//!
//! 边界：这里只做**已知地址**的端点枚举（`GetEndpoints`）。LDS 目录查询
//! （`FindServers` / `FindServersOnNetwork`）在 `crate::lds`，基于 async-opcua Client 调用。

use anyhow::{Context, Result};
use comm_config::DiscoveryConfig;
use opcua::client::ClientBuilder;
use opcua::types::EndpointDescription;
use std::time::Duration;

use crate::security::{SecurityMode, SecurityPolicy, SecuritySettings};

/// 服务端公布的一个端点；只保留做选择需要的字段。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EndpointInfo {
    pub endpoint_url: String,
    /// 服务端 `ApplicationDescription.applicationUri`；用于核对证书 SAN。
    pub server_application_uri: String,
    /// 形如 `http://opcfoundation.org/UA/SecurityPolicy#Basic256Sha256`。
    pub security_policy_uri: String,
    /// `None` / `Sign` / `SignAndEncrypt`。
    pub security_mode: String,
    /// 服务端在端点描述里公布的证书 DER；没有加密端点时为空。
    pub server_certificate: Vec<u8>,
}

impl EndpointInfo {
    pub(crate) fn from_description(description: &EndpointDescription) -> Self {
        let mode = match description.security_mode {
            opcua::types::MessageSecurityMode::None => "None",
            opcua::types::MessageSecurityMode::Sign => "Sign",
            opcua::types::MessageSecurityMode::SignAndEncrypt => "SignAndEncrypt",
            _ => "Invalid",
        };
        Self {
            endpoint_url: description.endpoint_url.to_string(),
            server_application_uri: description.server.application_uri.to_string(),
            security_policy_uri: description.security_policy_uri.to_string(),
            security_mode: mode.to_owned(),
            server_certificate: description.server_certificate.as_ref().to_vec(),
        }
    }

    /// 策略短名（归一化小写，用于比较/白名单），例如 `basic256sha256`。
    pub fn policy_name(&self) -> String {
        policy_name(&self.security_policy_uri)
    }

    /// 策略展示名（保留标准写法，用于 TUI 分组标题）。
    pub fn policy_label(&self) -> String {
        match self.policy_name().as_str() {
            "none" => "None".into(),
            "basic256sha256" => "Basic256Sha256".into(),
            "aes128sha256rsaoaep" => "Aes128_Sha256_RsaOaep".into(),
            "aes256sha256rsapss" => "Aes256_Sha256_RsaPss".into(),
            other => other.into(),
        }
    }

    /// 是否加密端点（`None` 策略视为明文）。
    pub fn is_secure(&self) -> bool {
        self.policy_name() != "none"
    }

    /// 单行展示，用于日志与错误信息。
    pub fn summary(&self) -> String {
        format!(
            "{} / {} / {}",
            self.endpoint_url,
            self.policy_name(),
            self.security_mode
        )
    }
}

/// 端点选择偏好；缺省项表示"由配置安全设置决定"。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct EndpointPreference<'a> {
    pub security_policy: Option<&'a str>,
    pub security_mode: Option<&'a str>,
}

impl<'a> EndpointPreference<'a> {
    /// 从连接配置的安全设置推导：默认要求与配置完全一致的策略与模式。
    pub fn from_security(security: &'a SecuritySettings) -> Self {
        Self {
            security_policy: Some(security.policy.uri()),
            security_mode: Some(mode_name(security.mode)),
        }
    }

    /// 应用 `[connections.opcua.discovery]` 的覆盖项。
    #[must_use]
    pub fn with_discovery(self, discovery: &'a DiscoveryConfig) -> Self {
        Self {
            security_policy: discovery
                .security_policy
                .as_deref()
                .or(self.security_policy),
            security_mode: discovery.security_mode.as_deref().or(self.security_mode),
        }
    }

    fn matches(&self, endpoint: &EndpointInfo) -> bool {
        if let Some(policy) = self.security_policy
            && policy_name(policy) != endpoint.policy_name()
        {
            return false;
        }
        if let Some(mode) = self.security_mode
            && !mode.eq_ignore_ascii_case(endpoint.security_mode.trim())
        {
            return false;
        }
        true
    }
}

fn mode_name(mode: SecurityMode) -> &'static str {
    match mode {
        SecurityMode::None => "None",
        SecurityMode::Sign => "Sign",
        SecurityMode::SignAndEncrypt => "SignAndEncrypt",
    }
}

/// 策略 URI 或短名 → 规范化短名（小写、去掉 `_`）。
fn policy_name(value: &str) -> String {
    let short = value.rsplit('#').next().unwrap_or(value);
    short.trim().to_ascii_lowercase().replace(['_', '-'], "")
}

/// 明文 < Basic256Sha256 < Aes128 < Aes256；未知策略排在最后。
fn policy_rank(policy: &str) -> u8 {
    match policy {
        "none" => 0,
        "basic256sha256" => 1,
        "aes128sha256rsaoaep" => 2,
        "aes256sha256rsapss" => 3,
        _ => 0,
    }
}

/// 查询服务端端点清单。
///
/// `get_endpoints` 是阻塞调用，放到阻塞线程池执行；超时只放弃等待，不保证底层调用被中断。
pub async fn discover_endpoints(
    endpoint_url: &str,
    timeout: Duration,
) -> Result<Vec<EndpointInfo>> {
    use std::sync::atomic::{AtomicU64, Ordering};
    static SEQ: AtomicU64 = AtomicU64::new(1);
    let url = endpoint_url.to_owned();
    let pki_dir = std::env::temp_dir().join(format!(
        "opcua-lab-discovery-{}-{}",
        std::process::id(),
        SEQ.fetch_add(1, Ordering::Relaxed)
    ));
    let _ = std::fs::create_dir_all(pki_dir.join("trusted"));
    let _ = std::fs::create_dir_all(pki_dir.join("rejected"));
    let client = ClientBuilder::new()
        .application_name("opcua-lab-discovery")
        .application_uri("urn:opcua-lab:discovery")
        .create_sample_keypair(false)
        .pki_dir(&pki_dir)
        .client()
        .map_err(|errors| anyhow::anyhow!(errors.join("; ")))
        .with_context(|| "构造端点发现客户端失败")?;
    let result = tokio::time::timeout(timeout, client.get_endpoints(url.as_str(), &[], &[])).await;
    let _ = std::fs::remove_dir_all(&pki_dir);
    let descriptions = result
        .with_context(|| format!("端点发现超时（{}ms）", timeout.as_millis()))?
        .with_context(|| format!("GetEndpoints 失败: {url}"))?;
    let endpoints: Vec<EndpointInfo> = descriptions
        .iter()
        .map(EndpointInfo::from_description)
        .collect();

    anyhow::ensure!(
        !endpoints.is_empty(),
        "服务端未公布任何端点: {endpoint_url}"
    );
    Ok(endpoints)
}

/// 只读地取服务端在 `GetEndpoints` 里公布的证书 DER。
///
/// 不需要建立安全通道，适合在连接前核对证书主题/指纹，或把服务端证书放进客户端
/// 信任目录。服务端只公布 None 端点时会报错（没有证书可取）。
pub async fn fetch_server_certificate(endpoint_url: &str, timeout: Duration) -> Result<Vec<u8>> {
    let endpoints = discover_endpoints(endpoint_url, timeout).await?;
    endpoints
        .iter()
        .find_map(|endpoint| {
            (!endpoint.server_certificate.is_empty()).then(|| endpoint.server_certificate.clone())
        })
        .with_context(|| format!("服务端未在端点中公布证书: {endpoint_url}"))
}

/// 按偏好选择端点；同策略下取安全等级最高的那个。
pub fn select_endpoint<'a>(
    endpoints: &'a [EndpointInfo],
    preference: EndpointPreference<'_>,
) -> Result<&'a EndpointInfo> {
    let mut best: Option<&EndpointInfo> = None;

    for endpoint in endpoints.iter().filter(|item| preference.matches(item)) {
        let better = best.is_none_or(|current| {
            policy_rank(&endpoint.policy_name()) > policy_rank(&current.policy_name())
        });
        if better {
            best = Some(endpoint);
        }
    }

    best.with_context(|| {
        format!(
            "服务端没有匹配 {} / {} 的端点；可用端点: {}",
            preference.security_policy.unwrap_or("<任意>"),
            preference.security_mode.unwrap_or("<任意>"),
            endpoints
                .iter()
                .map(EndpointInfo::summary)
                .collect::<Vec<_>>()
                .join(" | ")
        )
    })
}

/// 连接前的端点协商结果。
#[derive(Debug, Clone)]
pub struct ResolvedEndpoint {
    /// 实际要连的地址：始终用配置里的 endpoint（服务端公布的 URL 可能带不可达主机名）。
    pub endpoint: String,
    pub info: EndpointInfo,
    /// 与所选端点一致的安全设置（覆盖了 `discovery` 指定的策略/模式）。
    pub security: SecuritySettings,
}

/// 发现 + 选择 + 把安全设置对齐到所选端点。
pub async fn resolve_endpoint(
    endpoint: &str,
    timeout: Duration,
    security: &SecuritySettings,
    discovery: &DiscoveryConfig,
) -> Result<ResolvedEndpoint> {
    let endpoints = discover_endpoints(endpoint, timeout).await?;
    let preference = EndpointPreference::from_security(security).with_discovery(discovery);
    let chosen = select_endpoint(&endpoints, preference)?;

    let mut aligned = security.clone();
    if let Some(policy) = discovery.security_policy.as_deref() {
        aligned.policy = SecurityPolicy::parse(policy)?;
    }
    if let Some(mode) = discovery.security_mode.as_deref() {
        aligned.mode = SecurityMode::parse(mode)?;
    }
    // 覆盖后仍必须自洽：None 策略只能配 None 模式，加密策略不能配 None 模式。
    match aligned.policy {
        SecurityPolicy::None => anyhow::ensure!(
            aligned.mode == SecurityMode::None,
            "安全策略为 None 时模式必须为 None"
        ),
        _ => anyhow::ensure!(
            aligned.mode != SecurityMode::None,
            "加密策略不能搭配 None 模式"
        ),
    }

    Ok(ResolvedEndpoint {
        endpoint: endpoint.to_owned(),
        info: chosen.clone(),
        security: aligned,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn endpoint(url: &str, policy: &str, mode: &str) -> EndpointInfo {
        EndpointInfo {
            endpoint_url: url.into(),
            server_application_uri: "urn:test:server".into(),
            security_policy_uri: format!("http://opcfoundation.org/UA/SecurityPolicy#{policy}"),
            security_mode: mode.into(),
            server_certificate: Vec::new(),
        }
    }

    #[test]
    fn policy_uri_is_normalized_to_short_name() {
        assert_eq!(
            policy_name("http://opcfoundation.org/UA/SecurityPolicy#Basic256Sha256"),
            "basic256sha256"
        );
        assert_eq!(policy_name("Aes128_Sha256_RsaOaep"), "aes128sha256rsaoaep");
        assert_eq!(policy_name("none"), "none");
    }

    #[test]
    fn selects_exact_policy_and_mode() {
        let endpoints = vec![
            endpoint("opc.tcp://h:4840", "None", "None"),
            endpoint("opc.tcp://h:4840", "Basic256Sha256", "Sign"),
            endpoint("opc.tcp://h:4840", "Basic256Sha256", "SignAndEncrypt"),
        ];
        let preference = EndpointPreference {
            security_policy: Some("Basic256Sha256"),
            security_mode: Some("SignAndEncrypt"),
        };
        let chosen = select_endpoint(&endpoints, preference).unwrap();
        assert_eq!(chosen.security_mode, "SignAndEncrypt");
    }

    #[test]
    fn missing_pair_reports_available_endpoints() {
        let endpoints = vec![endpoint("opc.tcp://h:4840", "None", "None")];
        let preference = EndpointPreference {
            security_policy: Some("Aes256_Sha256_RsaPss"),
            security_mode: Some("SignAndEncrypt"),
        };
        let error = select_endpoint(&endpoints, preference).unwrap_err();
        assert!(error.to_string().contains("没有匹配"));
        assert!(error.to_string().contains("none / None"));
    }

    #[test]
    fn strongest_matching_policy_wins() {
        let endpoints = vec![
            endpoint("opc.tcp://h:4840", "Basic256Sha256", "SignAndEncrypt"),
            endpoint("opc.tcp://h:4840", "Aes256_Sha256_RsaPss", "SignAndEncrypt"),
        ];
        let preference = EndpointPreference {
            security_policy: None,
            security_mode: Some("SignAndEncrypt"),
        };
        assert_eq!(
            select_endpoint(&endpoints, preference)
                .unwrap()
                .policy_name(),
            "aes256sha256rsapss"
        );
    }

    #[test]
    fn secure_flag_follows_policy() {
        assert!(!endpoint("opc.tcp://h:4840", "None", "None").is_secure());
        assert!(endpoint("opc.tcp://h:4840", "Basic256Sha256", "Sign").is_secure());
    }
}
