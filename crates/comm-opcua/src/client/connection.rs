//! 连接建立与命名空间解析。

use anyhow::{Context, Result};
use open62541::{AsyncClient, ClientBuilder, DataType as _, ua};

use crate::security::SecuritySettings;

/// 连接及可用性检查：创建 Client 后读取标准 NamespaceArray 节点。
pub async fn connect_checked(
    endpoint: &str,
    timeout: std::time::Duration,
    security: &SecuritySettings,
) -> Result<AsyncClient> {
    let client = if security.is_secure() {
        build_secure_client(endpoint, security)?
    } else {
        AsyncClient::new(endpoint)?
    };
    let node = ua::NodeId::numeric(0, 2255);
    tokio::time::timeout(timeout, client.read_value(&node)).await??;
    Ok(client)
}

fn build_secure_client(endpoint: &str, security: &SecuritySettings) -> Result<AsyncClient> {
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

    Ok(builder.connect(endpoint)?.into_async())
}

/// 读 Server 的 NamespaceArray，把命名空间 URI 解析成当前会话的运行时索引。
///
/// 索引只是本次会话的下标，Server 重启后可能变化；不要持久化。
pub async fn resolve_namespace(client: &AsyncClient, uri: &str) -> Result<u16> {
    let value = client.read_value(&ua::NodeId::numeric(0, 2255)).await?;
    let variant = value.value().context("NamespaceArray 没有 Value")?;
    let names = variant
        .to_array::<ua::String>()
        .context("NamespaceArray 不是 String 数组")?;
    let index = names
        .iter()
        .position(|name| name.as_str() == Some(uri))
        .with_context(|| format!("找不到 Namespace URI: {uri}"))?;
    Ok(u16::try_from(index)?)
}
