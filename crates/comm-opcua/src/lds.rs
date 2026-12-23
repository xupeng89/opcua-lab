//! LDS / 发现服务客户端：`FindServers` / `FindServersOnNetwork` 查询、
//! `RegisterServer` 注册与周期注册任务。
//!
//! 独立 LDS 服务端实现见 `crate::discovery_server`；本模块只负责 opcua-lab
//! 作为客户端访问外部（或本仓库 `opcua-lds`）DiscoveryServer。

use crate::client::discovery::{EndpointInfo, discover_endpoints};
use anyhow::{Context, Result};
pub use comm_config::LdsConfig;
use opcua::{
    client::{Client, ClientBuilder},
    types::{ApplicationDescription, ApplicationType},
};
use std::time::{Duration, Instant};
use tokio_util::sync::CancellationToken;

/// FindServers 返回的一条服务器记录。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LdsServer {
    pub server_uri: String,
    pub product_uri: String,
    pub names: Vec<String>,
    /// `Server` / `Client` / `ClientAndServer` / `DiscoveryServer`。
    pub application_type: String,
    pub discovery_urls: Vec<String>,
}

impl LdsServer {
    pub fn display_name(&self) -> &str {
        self.names
            .iter()
            .find(|name| !name.is_empty())
            .map_or(&self.server_uri, String::as_str)
    }
}

/// FindServersOnNetwork 返回的一条记录。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LdsNetworkRecord {
    pub record_id: u32,
    pub server_name: String,
    pub discovery_url: String,
    pub capabilities: Vec<String>,
}

/// RegisterServer 请求携带的服务器信息。
#[derive(Clone, Debug)]
pub struct LdsRegistrationInfo {
    pub server_uri: String,
    pub product_uri: String,
    pub server_name: String,
    pub discovery_urls: Vec<String>,
    pub is_online: bool,
}

/// LDS 查询到的一台设备：服务器记录 + 对其 discoveryUrl 补做的 `GetEndpoints`。
#[derive(Clone, Debug)]
pub struct LdsDevice {
    pub server_uri: String,
    pub name: String,
    pub endpoint: String,
    pub endpoints: Vec<EndpointInfo>,
}

impl LdsDevice {
    pub fn policy_label(&self) -> String {
        self.endpoints
            .first()
            .map(EndpointInfo::policy_label)
            .unwrap_or_else(|| "未知策略".to_owned())
    }

    pub fn summary(&self) -> String {
        format!("{}  [LDS · {}]", self.endpoint, self.name)
    }
}

/// 一次 LDS 查询的结果。
#[derive(Clone, Debug)]
pub struct LdsReport {
    pub lds_url: String,
    pub elapsed: Duration,
    pub devices: Vec<LdsDevice>,
}

impl LdsReport {
    pub fn summary(&self) -> String {
        format!(
            "LDS {} → {} server(s), {}ms",
            self.lds_url,
            self.devices.len(),
            self.elapsed.as_millis()
        )
    }
}

async fn discovery_client() -> Result<Client> {
    use std::sync::atomic::{AtomicU64, Ordering};
    static SEQ: AtomicU64 = AtomicU64::new(1);
    let pki_dir = std::env::temp_dir().join(format!(
        "opcua-lab-lds-{}-{}",
        std::process::id(),
        SEQ.fetch_add(1, Ordering::Relaxed)
    ));
    let _ = std::fs::create_dir_all(pki_dir.join("trusted"));
    let _ = std::fs::create_dir_all(pki_dir.join("rejected"));
    ClientBuilder::new()
        .application_name("opcua-lab-lds")
        .application_uri("urn:opcua-lab:lds")
        .create_sample_keypair(false)
        .pki_dir(&pki_dir)
        .client()
        .map_err(|errors| anyhow::anyhow!(errors.join("; ")))
        .context("构造 LDS 发现客户端失败")
}

fn map_application(application: &ApplicationDescription) -> LdsServer {
    let application_type = match application.application_type {
        ApplicationType::Server => "Server",
        ApplicationType::Client => "Client",
        ApplicationType::ClientAndServer => "ClientAndServer",
        ApplicationType::DiscoveryServer => "DiscoveryServer",
    };
    let name = application.application_name.text.to_string();
    let names = if name.is_empty() {
        Vec::new()
    } else {
        vec![name]
    };
    let discovery_urls = application
        .discovery_urls
        .as_ref()
        .map(|urls| urls.iter().map(|url| url.as_ref().to_owned()).collect())
        .unwrap_or_default();
    LdsServer {
        server_uri: application.application_uri.as_ref().to_owned(),
        product_uri: application.product_uri.as_ref().to_owned(),
        names,
        application_type: application_type.to_owned(),
        discovery_urls,
    }
}

async fn find_servers_async(lds_url: &str, timeout: Duration) -> Result<Vec<LdsServer>> {
    let client = discovery_client().await?;
    let servers = tokio::time::timeout(timeout, client.find_servers(lds_url, None, None))
        .await
        .with_context(|| format!("FindServers 超时（{lds_url}）"))?
        .with_context(|| format!("FindServers 失败（{lds_url}）"))?;
    Ok(servers.iter().map(map_application).collect())
}

/// 同步阻塞查询 LDS 的 FindServers（保留 TUI `spawn_blocking` 调用方式）。
pub fn find_servers(lds_url: &str, timeout: Duration) -> Result<Vec<LdsServer>> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .context("创建 LDS 查询运行时失败")?;
    runtime.block_on(find_servers_async(lds_url, timeout))
}

/// 查询 LDS 的 FindServersOnNetwork；服务端不支持时返回明确错误。
pub fn find_servers_on_network(lds_url: &str, timeout: Duration) -> Result<Vec<LdsNetworkRecord>> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .context("创建 LDS 查询运行时失败")?;
    runtime.block_on(async move {
        let client = discovery_client().await?;
        let response =
            tokio::time::timeout(timeout, client.find_servers_on_network(lds_url, 0, 0, None))
                .await
                .with_context(|| format!("FindServersOnNetwork 超时（{lds_url}）"))?
                .with_context(|| format!("FindServersOnNetwork 失败（{lds_url}）"))?;
        Ok(response
            .servers
            .unwrap_or_default()
            .into_iter()
            .map(|record| LdsNetworkRecord {
                record_id: record.record_id,
                server_name: record.server_name.to_string(),
                discovery_url: record.discovery_url.to_string(),
                capabilities: record
                    .server_capabilities
                    .unwrap_or_default()
                    .into_iter()
                    .map(|capability| capability.to_string())
                    .collect(),
            })
            .collect())
    })
}

/// 向 LDS 发送 RegisterServer（async-opcua 服务端未实现该服务，仅对兼容 LDS 有效）。
pub fn register_server(
    lds_url: &str,
    server: &LdsRegistrationInfo,
    timeout: Duration,
) -> Result<()> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .context("创建 LDS 注册运行时失败")?;
    let lds_url = lds_url.to_owned();
    let server = server.clone();
    runtime.block_on(async move {
        let client = discovery_client().await?;
        let discovery_urls: Vec<opcua::types::UAString> = server
            .discovery_urls
            .iter()
            .map(|url| url.trim())
            .filter(|url| !url.is_empty())
            .map(opcua::types::UAString::from)
            .collect();
        let registered = opcua::types::RegisteredServer {
            server_uri: server.server_uri.as_str().into(),
            product_uri: server.product_uri.as_str().into(),
            server_names: Some(vec![opcua::types::LocalizedText::new(
                "",
                &server.server_name,
            )]),
            server_type: opcua::types::ApplicationType::Server,
            gateway_server_uri: opcua::types::UAString::null(),
            discovery_urls: (!discovery_urls.is_empty()).then_some(discovery_urls),
            semaphore_file_path: opcua::types::UAString::null(),
            is_online: server.is_online,
        };
        // RegisterServer 不需要会话，只需要一个能建立 None 通道的 LDS 端点。
        let endpoint = opcua::types::EndpointDescription::from((
            lds_url.as_str(),
            "http://opcfoundation.org/UA/SecurityPolicy#None",
            opcua::types::MessageSecurityMode::None,
            opcua::types::UserTokenPolicy::anonymous(),
        ));
        tokio::time::timeout(
            timeout,
            client.register_server(lds_url.as_str(), &endpoint, registered),
        )
        .await
        .context("RegisterServer 超时")?
        .context("RegisterServer 失败")?;
        Ok(())
    })
}

/// TUI 使用的 LDS 查询入口：FindServers + 逐台补 GetEndpoints。
pub async fn query_lds(config: &LdsConfig, endpoint_timeout: Duration) -> Result<LdsReport> {
    let started = Instant::now();
    let lds_url = config.url();
    let servers = find_servers_async(&lds_url, config.timeout()).await?;
    let elapsed = started.elapsed();
    let mut devices = Vec::new();
    for server in servers {
        let Some(endpoint) = server.discovery_urls.first().cloned() else {
            continue;
        };
        let endpoints = discover_endpoints(&endpoint, endpoint_timeout)
            .await
            .unwrap_or_default();
        devices.push(LdsDevice {
            server_uri: server.server_uri.clone(),
            name: server.display_name().to_owned(),
            endpoint,
            endpoints,
        });
    }
    Ok(LdsReport {
        lds_url,
        elapsed,
        devices,
    })
}

/// Server 向 LDS 的周期注册配置与身份信息。
#[derive(Clone, Debug)]
pub struct LdsRegistration {
    lds_url: String,
    timeout: Duration,
    interval: Duration,
    info: LdsRegistrationInfo,
}

impl LdsRegistration {
    pub fn start(config: &LdsConfig, info: LdsRegistrationInfo) -> Self {
        Self {
            lds_url: config.url(),
            timeout: config.timeout(),
            interval: config.register_interval(),
            info,
        }
    }

    pub fn lds_url(&self) -> &str {
        &self.lds_url
    }

    pub fn info(&self) -> &LdsRegistrationInfo {
        &self.info
    }

    /// 立即注册一次（阻塞，放到 `spawn_blocking` 调用）。
    pub fn register_once(&self) -> Result<()> {
        register_server(&self.lds_url, &self.info, self.timeout)
    }

    /// 立即注销一次（`is_online = false`）。
    pub fn unregister_once(&self) -> Result<()> {
        let offline = LdsRegistrationInfo {
            is_online: false,
            ..self.info.clone()
        };
        register_server(&self.lds_url, &offline, self.timeout)
    }

    /// 后台周期注册：启动即注册一次，随后每隔 `register_interval` 刷新；
    /// `cancel` 取消后返回。注销由调用方在停服流程中调用 [`Self::unregister_once`]。
    pub async fn run_until_cancelled(self, cancel: CancellationToken) -> Result<()> {
        let mut first = true;
        loop {
            let registration = self.clone();
            match tokio::task::spawn_blocking(move || registration.register_once()).await {
                Ok(Ok(())) => {
                    if first {
                        first = false;
                        comm_core::log_out!(
                            "[LDS] 已向 {} 注册 {}（{}）",
                            self.lds_url,
                            self.info.server_uri,
                            self.info.discovery_urls.join(", ")
                        );
                    }
                }
                Ok(Err(error)) => {
                    first = false;
                    comm_core::log_err!(
                        "[LDS] 向 {} 注册 {} 失败（{}s 后重试）: {error:#}",
                        self.lds_url,
                        self.info.server_uri,
                        self.interval.as_secs()
                    );
                }
                Err(error) => {
                    first = false;
                    comm_core::log_err!("[LDS] 注册任务异常（{}）: {error}", self.info.server_uri);
                }
            }
            tokio::select! {
                _ = cancel.cancelled() => break,
                _ = tokio::time::sleep(self.interval) => {}
            }
        }
        Ok(())
    }
}

/// 为启用了 `discovery.lds.enabled` 的 Server 连接构造注册任务。
pub fn register_servers(connections: &comm_config::OpcuaConnections) -> Vec<LdsRegistration> {
    connections
        .iter()
        .filter_map(|connection| {
            let lds = connection.opcua.discovery.as_ref()?.lds.as_ref()?;
            if !lds.enabled {
                return None;
            }
            Some(LdsRegistration::start(
                lds,
                LdsRegistrationInfo {
                    server_uri: connection.opcua.application_uri.clone(),
                    product_uri: "urn:opcua-lab:server".to_owned(),
                    server_name: connection.id.clone(),
                    discovery_urls: vec![advertised_endpoint(&connection.opcua.endpoint)],
                    is_online: true,
                },
            ))
        })
        .collect()
}

/// 把通配监听端点（`0.0.0.0` / `::`）转换为可被其它主机访问的本机地址。
pub(crate) fn advertised_endpoint(endpoint: &str) -> String {
    let Some((scheme, rest)) = endpoint.split_once("://") else {
        return endpoint.to_owned();
    };
    let (authority, path) = match rest.split_once('/') {
        Some((authority, path)) => (authority, format!("/{path}")),
        None => (rest, String::new()),
    };
    let (host, port_suffix) = if let Some(stripped) = authority.strip_prefix('[') {
        match stripped.split_once(']') {
            Some((host, suffix)) => (host.to_owned(), suffix.to_owned()),
            None => return endpoint.to_owned(),
        }
    } else if let Some((host, port)) = authority.rsplit_once(':') {
        if port.chars().all(|value| value.is_ascii_digit()) {
            (host.to_owned(), format!(":{port}"))
        } else {
            (authority.to_owned(), String::new())
        }
    } else {
        (authority.to_owned(), String::new())
    };
    if !matches!(host.as_str(), "0.0.0.0" | "::" | "*") {
        return endpoint.to_owned();
    }
    let advertised = crate::client::scan::local_ipv4()
        .map(|ip| ip.to_string())
        .unwrap_or_else(|| "127.0.0.1".to_owned());
    let host = if advertised.contains(':') {
        format!("[{advertised}]")
    } else {
        advertised
    };
    format!("{scheme}://{host}{port_suffix}{path}")
}

#[cfg(test)]
mod registration_tests {
    use super::*;

    #[test]
    fn advertised_endpoint_replaces_wildcard_host() {
        let replaced = advertised_endpoint("opc.tcp://0.0.0.0:8840/opcua-lab");
        assert!(!replaced.contains("0.0.0.0"), "{replaced}");
        assert!(replaced.starts_with("opc.tcp://"), "{replaced}");
        assert!(replaced.ends_with(":8840/opcua-lab"), "{replaced}");
        assert_eq!(
            advertised_endpoint("opc.tcp://192.168.1.20:8840/opcua-lab"),
            "opc.tcp://192.168.1.20:8840/opcua-lab"
        );
    }
}
