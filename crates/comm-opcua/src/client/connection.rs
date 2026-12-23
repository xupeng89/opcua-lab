//! 连接建立与命名空间解析。

use anyhow::{Context, Result};
use comm_config::{DiscoveryConfig, OpcuaConfig};
use opcua::types::Variant;

use crate::NAMESPACE_ARRAY_NODE_ID;
use crate::client::discovery::{EndpointInfo, resolve_endpoint};
use crate::client::handle::ClientHandle;
use crate::security::SecuritySettings;

fn config_for(endpoint: &str, security: &SecuritySettings) -> OpcuaConfig {
    OpcuaConfig {
        endpoint: endpoint.to_owned(),
        application_uri: security.application_uri.clone(),
        namespace_uris: vec!["urn:opcua-lab:default".to_owned()],
        namespace_aliases: Default::default(),
        security_policy: security.policy.uri().to_owned(),
        security_mode: "None".to_owned(),
        subscription: None,
        reliability: None,
        security: None,
        discovery: None,
        events: None,
        lds_server: None,
        mapping_cache_path: None,
    }
}

/// 连接及可用性检查。
pub async fn connect_checked(
    endpoint: &str,
    timeout: std::time::Duration,
    security: &SecuritySettings,
) -> Result<ClientHandle> {
    let config = config_for(endpoint, security);
    let client = tokio::time::timeout(timeout, ClientHandle::connect(&config, security))
        .await
        .map_err(|_| anyhow::anyhow!("连接 {} 超时", endpoint))?
        .map_err(anyhow::Error::new)?;
    // 读取 ServerStatus.State（ns=0;i=2259）确认服务可用。
    let probe = tokio::time::timeout(
        timeout,
        client.read_value(&opcua::types::NodeId::new(
            0,
            crate::SERVER_STATUS_STATE_NODE_ID,
        )),
    )
    .await
    .map_err(|_| anyhow::anyhow!("读取 ServerStatus 超时"))?
    .map_err(anyhow::Error::new)?;
    if let Some(status) = probe.status
        && status.is_bad()
    {
        anyhow::bail!("ServerStatus 探测返回 {status}");
    }
    Ok(client)
}

/// 启用端点发现时先协商端点，再走同一套建连检查。
pub async fn connect_with_discovery(
    endpoint: &str,
    timeout: std::time::Duration,
    security: &SecuritySettings,
    discovery: Option<&DiscoveryConfig>,
) -> Result<(ClientHandle, Option<EndpointInfo>)> {
    let Some(discovery) = discovery.filter(|config| config.enabled) else {
        return Ok((connect_checked(endpoint, timeout, security).await?, None));
    };
    let resolved = resolve_endpoint(endpoint, discovery.timeout(), security, discovery).await?;
    let client = connect_checked(&resolved.endpoint, timeout, &resolved.security).await?;
    Ok((client, Some(resolved.info)))
}

/// 读 Server 的 NamespaceArray，把命名空间 URI 解析成当前会话的运行时索引。
pub async fn resolve_namespace(client: &ClientHandle, uri: &str) -> Result<u16> {
    Ok(resolve_namespaces(client, std::slice::from_ref(&uri.to_owned())).await?[0])
}

/// 一次读取 NamespaceArray，把多个配置 URI 解析成当前会话索引。
pub async fn resolve_namespaces(client: &ClientHandle, uris: &[String]) -> Result<Vec<u16>> {
    anyhow::ensure!(!uris.is_empty(), "命名空间 URI 列表不能为空");
    let value = client
        .read_value(&opcua::types::NodeId::new(0, NAMESPACE_ARRAY_NODE_ID))
        .await
        .map_err(anyhow::Error::new)
        .context("读取 NamespaceArray 失败")?;
    if let Some(status) = value.status
        && status.is_bad()
    {
        anyhow::bail!("NamespaceArray 返回 {status}");
    }
    let variant = value.value.context("NamespaceArray 没有 Value")?;
    let names = variant_strings(&variant).context("NamespaceArray 不是 String 数组")?;

    let mut indices = Vec::with_capacity(uris.len());
    let mut missing = Vec::new();
    for uri in uris {
        match names.iter().position(|name| name == uri) {
            Some(index) => indices.push(u16::try_from(index)?),
            None => missing.push(uri.clone()),
        }
    }
    if !missing.is_empty() {
        anyhow::bail!(
            "服务端 NamespaceArray 缺少配置的 URI: {}（可用: {}）",
            missing.join(", "),
            names.join(", ")
        );
    }
    Ok(indices)
}

fn variant_strings(variant: &Variant) -> Option<Vec<String>> {
    match variant {
        Variant::Array(array) => {
            let mut values = Vec::with_capacity(array.values.len());
            for item in &array.values {
                match item {
                    Variant::String(text) => values.push(text.to_string()),
                    _ => return None,
                }
            }
            Some(values)
        }
        Variant::String(text) => Some(vec![text.to_string()]),
        _ => None,
    }
}
