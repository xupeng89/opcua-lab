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
use std::{net::IpAddr, sync::Arc};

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
/// 绑定前的端口预检：能 bind 就说明没有别的进程在监听，随即释放交给 open62541。
fn ensure_endpoint_free(endpoint: &str) -> Result<()> {
    use std::net::{SocketAddr, TcpListener};

    let body = endpoint
        .trim()
        .strip_prefix("opc.tcp://")
        .with_context(|| format!("端点必须以 opc.tcp:// 开头: {endpoint}"))?;
    let (host, port) = body
        .rsplit_once(':')
        .with_context(|| format!("端点缺少端口: {endpoint}"))?;
    let address = host
        .trim_matches(['[', ']'])
        .parse::<IpAddr>()
        .with_context(|| format!("端点主机必须是 IP 字面量: {endpoint}"))?;
    let port = port
        .parse::<u16>()
        .with_context(|| format!("端点端口非法: {endpoint}"))?;

    match TcpListener::bind(SocketAddr::new(address, port)) {
        Ok(listener) => {
            drop(listener);
            Ok(())
        }
        Err(err) => anyhow::bail!(
            "端点 {endpoint} 已有进程在监听（{err}）。请先用 lsof -nP -iTCP:{port} -sTCP:LISTEN 找到并停止旧实例再启动。"
        ),
    }
}

pub(crate) fn build_runtimes(
    connections: &OpcuaConnections,
    points: &PointsConfig,
    point_store: &PointStore,
    write_stats: &Arc<WriteStats>,
) -> Result<Vec<ServerRuntime>> {
    let mut runtimes = Vec::new();

    for connection in connections.iter() {
        // 这个绑定允许同端口多进程共存（SO_REUSEPORT），不检查会出现「两个 server
        // 同抢 8840，客户端随机连到另一个实例」的静默错乱，TUI 会话数因此对不上。
        ensure_endpoint_free(&connection.opcua.endpoint)
            .with_context(|| format!("Server 连接 {} 端口不可用", connection.id))?;
        runtimes.push(
            configure_server(&connection.opcua, points, point_store, write_stats)
                .with_context(|| format!("Server 连接 {} 初始化失败", connection.id))?,
        );
    }

    anyhow::ensure!(!runtimes.is_empty(), "未找到启用的 OPC UA Server 配置");
    Ok(runtimes)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn occupied_endpoint_is_rejected_before_bind() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("占用一个临时端口");
        let port = listener.local_addr().expect("取临时端口").port();
        let endpoint = format!("opc.tcp://127.0.0.1:{port}");

        let error = ensure_endpoint_free(&endpoint).expect_err("已占用端口必须报错");
        assert!(
            error.to_string().contains("已有进程在监听"),
            "错误信息应直接说明端口被占用: {error}"
        );

        drop(listener);
        ensure_endpoint_free(&endpoint).expect("释放后应可用");
    }

    #[test]
    fn malformed_endpoint_is_rejected() {
        assert!(ensure_endpoint_free("opc.tcp://127.0.0.1").is_err());
        assert!(ensure_endpoint_free("opc.tcp://localhost:4840").is_err());
        assert!(ensure_endpoint_free("opc.tcp://[::1]:4840").is_ok());
    }
}
