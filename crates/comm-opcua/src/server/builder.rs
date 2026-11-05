//! Server 构建：安全策略、证书信任列表、访问控制与多实例装配。
//!
//! 这里只组装 open62541 的 [`ServerBuilder`]，不注册地址空间；点位节点与回调在
//! [`super::configure_server`] 里创建。

use crate::authorization::{Authorization, ServerAccessControl};
use crate::data_source::WriteStats;
use crate::security::SecuritySettings;
use anyhow::{Context, Result};
use comm_config::{OpcuaConnections, PointsConfig};
use comm_core::PointStore;
use open62541::{DEFAULT_PORT_NUMBER, Server, ServerBuilder, ServerRunner};
use std::sync::Arc;

use super::address_space::{ServerRuntime, configure_server};

/// 按配置创建 Server：启用安全策略时加载本端证书；未显式 accept_all 时用信任列表
/// （可选 CRL）校验客户端证书。配置了用户时同时启用角色授权，否则保持默认匿名访问。
pub(crate) fn build_server(
    endpoint: &str,
    security: &SecuritySettings,
    authorization: Option<&Authorization>,
) -> Result<(Server, ServerRunner)> {
    let trust_list = if security.is_secure() && !security.accept_all {
        anyhow::ensure!(
            security.trust_list.is_some(),
            "启用安全策略但未配置 security.trust_list；如需跳过客户端证书校验，请显式设置 security.accept_all = true（仅限实验环境）"
        );
        Some(
            security
                .server_trust_list()
                .context("加载服务端信任列表失败")?,
        )
    } else {
        None
    };

    let builder = if security.is_secure() {
        let (certificate, private_key) = security.load_certificate()?;
        let builder = ServerBuilder::default_with_security_policies(
            DEFAULT_PORT_NUMBER,
            &certificate,
            &private_key,
        )
        .context("创建安全策略 Server 失败")?
        .server_urls(&[endpoint]);

        if security.accept_all {
            builder.accept_all()
        } else {
            builder
        }
    } else {
        ServerBuilder::default().server_urls(&[endpoint])
    };

    let access_control = if authorization.is_some() || trust_list.is_some() {
        Some(ServerAccessControl::new(
            authorization.map(Authorization::access_control),
            trust_list,
        ))
    } else {
        None
    };

    let builder = if let Some(access_control) = access_control {
        builder
            .access_control(access_control)
            .context("配置证书信任列表/节点级访问控制失败")?
    } else {
        builder
    };

    Ok(builder.build())
}
pub(crate) fn build_runtimes(
    connections: &OpcuaConnections,
    points: &PointsConfig,
    point_store: &PointStore,
    write_stats: &Arc<WriteStats>,
) -> Result<Vec<ServerRuntime>> {
    let mut runtimes = Vec::new();

    for connection in connections.iter() {
        runtimes.push(
            configure_server(&connection.opcua, points, point_store, write_stats)
                .with_context(|| format!("Server 连接 {} 初始化失败", connection.id))?,
        );
    }

    anyhow::ensure!(!runtimes.is_empty(), "未找到启用的 OPC UA Server 配置");
    Ok(runtimes)
}
