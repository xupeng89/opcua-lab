//! 连接建立与命名空间解析。

use anyhow::{Context, Result};
use comm_config::DiscoveryConfig;
use open62541::{AsyncClient, Client, ClientBuilder, DataType as _, ua};

use crate::NAMESPACE_ARRAY_NODE_ID;
use crate::client::discovery::{EndpointInfo, resolve_endpoint};
use crate::client::handle::ClientHandle;
use crate::security::SecuritySettings;

/// 连接及可用性检查：创建 Client 后读取标准 ServerState 节点。
pub async fn connect_checked(
    endpoint: &str,
    timeout: std::time::Duration,
    security: &SecuritySettings,
) -> Result<ClientHandle> {
    let client = if security.is_secure() || has_credentials(security) {
        connect_sync(endpoint, security)?.into_async()
    } else {
        AsyncClient::new(endpoint)?
    };
    let client = ClientHandle::new(client);
    tokio::time::timeout(timeout, client.probe_server_state()).await??;
    Ok(client)
}

/// 启用端点发现时先协商端点，再走同一套建连检查。
///
/// 发现失败不静默退回直连：配错策略时应该立刻看到服务端公布了哪些端点，
/// 而不是在安全握手阶段收到一条难以定位的 SecurityPolicyRejected。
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

/// 创建同步客户端；用户名/密码由 `ClientBuilder` 设置，是否允许明文由服务端安全策略决定。
pub fn connect_sync(endpoint: &str, security: &SecuritySettings) -> Result<Client> {
    Ok(build_client_builder(security)?.connect(endpoint)?)
}

fn build_client_builder(security: &SecuritySettings) -> Result<ClientBuilder> {
    if !security.is_secure() {
        let mut builder = <ClientBuilder as Default>::default();
        if let (Some(username), Some(password)) = (&security.username, &security.password) {
            builder = builder.user_identity_token(&ua::UserIdentityToken::from(
                ua::UserNameIdentityToken::new(username, password),
            ));
        }
        return Ok(builder);
    }

    let (certificate, private_key) = security.load_certificate()?;
    let mut builder = ClientBuilder::default_encryption(&certificate, &private_key)
        .context("创建加密客户端失败")?
        .security_policy_uri(ua::String::new(security.policy.uri())?)
        .security_mode(security.mode.to_ua())
        .client_description(
            ua::ApplicationDescription::init()
                .with_application_uri(&security.application_uri)
                .with_application_name("en-US", "DTSP OPC UA Client"),
        );

    builder = if security.accept_all {
        builder.accept_all()
    } else {
        builder.certificate_verification(security.certificate_verification()?)
    };

    if let (Some(username), Some(password)) = (&security.username, &security.password) {
        builder = builder.user_identity_token(&ua::UserIdentityToken::from(
            ua::UserNameIdentityToken::new(username, password),
        ));
    }

    Ok(builder)
}

fn has_credentials(security: &SecuritySettings) -> bool {
    matches!((&security.username, &security.password), (Some(_), Some(_)))
}

/// 读 Server 的 NamespaceArray，把命名空间 URI 解析成当前会话的运行时索引。
///
/// 索引只是本次会话的下标，Server 重启后可能变化；不要持久化。
pub async fn resolve_namespace(client: &ClientHandle, uri: &str) -> Result<u16> {
    Ok(resolve_namespaces(client, std::slice::from_ref(&uri.to_owned())).await?[0])
}

/// 一次读取 NamespaceArray，把多个配置 URI 解析成当前会话索引。
///
/// 任何 URI 缺失都会统一报错并列出全部缺失项，不静默降级成部分命名空间。
pub async fn resolve_namespaces(client: &ClientHandle, uris: &[String]) -> Result<Vec<u16>> {
    anyhow::ensure!(!uris.is_empty(), "命名空间 URI 列表不能为空");

    let value = client
        .raw()
        .read_value(&ua::NodeId::numeric(0, NAMESPACE_ARRAY_NODE_ID))
        .await?;
    let variant = value.value().context("NamespaceArray 没有 Value")?;
    let names = variant
        .to_array::<ua::String>()
        .context("NamespaceArray 不是 String 数组")?;

    let mut indices = Vec::with_capacity(uris.len());
    let mut missing = Vec::new();
    for uri in uris {
        match names.iter().position(|name| name.as_str() == Some(uri)) {
            Some(index) => indices.push(u16::try_from(index)?),
            None => missing.push(uri.clone()),
        }
    }

    if !missing.is_empty() {
        anyhow::bail!(
            "服务端 NamespaceArray 缺少配置的 URI: {}（可用: {}）",
            missing.join(", "),
            names
                .iter()
                .filter_map(ua::String::as_str)
                .collect::<Vec<_>>()
                .join(", ")
        );
    }

    Ok(indices)
}
