//! LDS / 发现服务查询（基于 async-opcua 的 FindServers / FindServersOnNetwork）。
//!
//! 说明：async-opcua 0.20.1 客户端提供发现服务；服务端不提供内嵌 LDS Server
//! （RegisterServer / FindServersOnNetwork 由服务端 controller 返回 BadServiceUnsupported），
//! 因此 `server::LdsServer` 为受限实现，见 `server/lds_server.rs`。

use crate::client::discovery::{EndpointInfo, discover_endpoints};
use anyhow::{Context, Result, bail};
pub use comm_config::LdsConfig;
use opcua::{
    client::{Client, ClientBuilder},
    types::{ApplicationDescription, ApplicationType},
};
use std::time::{Duration, Instant};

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
        // 注册需要一个 Server 端点的 EndpointDescription；无安全 None 端点即可。
        let endpoints = tokio::time::timeout(timeout, discover_endpoints(&lds_url, timeout))
            .await
            .context("GetEndpoints 超时")?
            .unwrap_or_default();
        let _ = endpoints;
        let registered = opcua::types::RegisteredServer {
            server_uri: server.server_uri.as_str().into(),
            product_uri: server.product_uri.as_str().into(),
            server_names: Some(vec![opcua::types::LocalizedText::new(
                "",
                &server.server_name,
            )]),
            is_online: server.is_online,
            ..Default::default()
        };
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
        bail!(
            "RegisterServer 请求已发送但 async-opcua 0.20.1 服务端不实现 LDS 注册服务；\
             请在支持 RegisterServer 的 LDS 上使用"
        )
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

/// 旧版 LDS 周期注册辅助（当前版本保留类型兼容，不做后台注册）。
pub struct LdsRegistration;

impl LdsRegistration {
    pub fn start(_config: &LdsConfig, _info: LdsRegistrationInfo) -> Self {
        Self
    }
}

pub fn register_servers(connections: &comm_config::OpcuaConnections) -> Vec<LdsRegistration> {
    let _ = connections;
    Vec::new()
}
