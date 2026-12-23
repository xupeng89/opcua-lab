//! Server 构建：安全策略、证书信任列表、访问控制与多实例装配。
//!
//! 这里只组装 open62541 的 [`ServerBuilder`]，不注册地址空间；点位节点与回调在
//! [`super::configure_server`] 里创建。

use crate::authorization::{Authorization, ServerAccessControl};
use crate::data_source::WriteStats;
use crate::rejected::RejectedStore;
use crate::security::SecuritySettings;
use anyhow::{Context, Result};
use comm_config::OpcuaConnections;
use comm_core::PointStore;
use comm_points::PointsConfig;
use open62541::{
    Certificate, DEFAULT_PORT_NUMBER, PrivateKey, Server, ServerBuilder, ServerRunner,
};
use std::{net::IpAddr, sync::Arc};

use super::address_space::{ServerRuntime, configure_server};
use super::history::HistorySlot;

/// open62541 默认把 monitored item 队列上限限制为 100，事件洪泛/高频采样请求的 400 队列会被
/// 静默缩减到 100；放宽到 1000，让客户端申请的队列长度实际生效（单监控项内存仍按实际排队量增长）。
const MAX_MONITORED_ITEM_QUEUE_SIZE: u32 = 1000;

/// 按配置创建 Server：启用安全策略时加载本端证书；未显式 accept_all 时用信任列表
/// （可选 CRL）校验客户端证书。配置了用户时同时启用角色授权，否则保持默认匿名访问。
pub(crate) fn build_server(
    endpoint: &str,
    security: &SecuritySettings,
    authorization: Option<&Authorization>,
) -> Result<(Server, ServerRunner)> {
    security
        .validate_server_security()
        .context("服务端安全配置校验失败")?;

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
        let (certificate_bytes, private_key_bytes) = security.load_certificate_bytes()?;
        let certificate = Certificate::from_bytes(&certificate_bytes);
        let private_key = PrivateKey::from_bytes(&private_key_bytes);

        // 同时保留 None 端点用于标准客户端发现；随后由 ServerAccessControl
        // 把 None 通道限制为只能执行发现服务（或按调试开关放开）。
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

    // `GetEndpoints` / `FindServers` 使用 ApplicationDescription；证书 SAN 必须包含同一 URI。
    let builder = builder
        .application_uri(&security.application_uri)
        .max_monitored_item_queue_size(MAX_MONITORED_ITEM_QUEUE_SIZE);

    // 只有真正启用证书校验时才需要 rejected 目录；accept_all 下没有“被拒”可记。
    let rejected = if security.is_secure() && !security.accept_all {
        security.rejected_dir.as_ref().map(|dir| {
            Arc::new(RejectedStore::new(
                dir.clone(),
                crate::rejected::DEFAULT_MAX_REJECTED,
            ))
        })
    } else {
        None
    };

    let none_discovery_only = security.is_secure() && !security.allow_none_sessions;
    let access_control = if authorization.is_some() || trust_list.is_some() || none_discovery_only {
        Some(ServerAccessControl::new(
            authorization.map(Authorization::access_control),
            trust_list,
            rejected,
            none_discovery_only,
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
/// 把 `opc.tcp://IP:port` 解析成监听地址。
fn parse_endpoint(endpoint: &str) -> Result<(IpAddr, u16)> {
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
    Ok((address, port))
}

/// 绑定前的端口预检：能 bind 就说明没有别的进程在监听，随即释放交给 open62541。
fn ensure_endpoint_free(endpoint: &str) -> Result<()> {
    use std::net::{SocketAddr, TcpListener};

    let (address, port) = parse_endpoint(endpoint)?;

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

/// 同一进程内的 Server 端点不能重叠。
///
/// 端口预检在真正绑定之前执行，两个都还没占端口，所以「完全相同」和
/// 「一方是通配地址（0.0.0.0 / ::）、另一方同端口」都会通过单项 bind 检查；
/// 等 open62541 带 SO_REUSEPORT 绑定时，客户端会被静默分到另一个实例。
fn ensure_no_overlapping_endpoints<'a>(
    endpoints: impl IntoIterator<Item = (&'a str, &'a str)>,
) -> Result<()> {
    let mut seen: Vec<(&str, &str, IpAddr, u16)> = Vec::new();

    for (id, endpoint) in endpoints {
        let (address, port) =
            parse_endpoint(endpoint).with_context(|| format!("Server 连接 {id} 端点非法"))?;

        for (other_id, other_endpoint, other_address, other_port) in &seen {
            let same_port = *other_port == port;
            let overlap = address == *other_address
                || address.is_unspecified()
                || other_address.is_unspecified();

            if same_port && overlap {
                anyhow::bail!(
                    "Server 连接 {id} 与 {other_id} 的端点重叠（{endpoint} 与 {other_endpoint}）：端口 {port} 会被两个实例同时监听"
                );
            }
        }

        seen.push((id, endpoint, address, port));
    }

    Ok(())
}

pub(crate) fn build_runtimes(
    connections: &OpcuaConnections,
    points: &PointsConfig,
    point_store: &PointStore,
    write_stats: &Arc<WriteStats>,
    history: &HistorySlot,
    write_back: Option<&comm_core::WriteBackQueue>,
) -> Result<Vec<ServerRuntime>> {
    let mut runtimes = Vec::new();

    ensure_no_overlapping_endpoints(
        connections
            .iter()
            .map(|connection| (connection.id.as_str(), connection.opcua.endpoint.as_str())),
    )?;

    for connection in connections.iter() {
        // 这个绑定允许同端口多进程共存（SO_REUSEPORT），不检查会出现「两个 server
        // 同抢 8840，客户端随机连到另一个实例」的静默错乱，TUI 会话数因此对不上。
        ensure_endpoint_free(&connection.opcua.endpoint)
            .with_context(|| format!("Server 连接 {} 端口不可用", connection.id))?;
        runtimes.push(
            configure_server(
                &connection.id,
                &connection.opcua,
                points,
                point_store,
                write_stats,
                history,
                write_back,
            )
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
        // 并行测试可能刚好复用释放出来的临时端口，失败时换一个端口重试。
        for _ in 0..5 {
            let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("占用一个临时端口");
            let port = listener.local_addr().expect("取临时端口").port();
            let endpoint = format!("opc.tcp://127.0.0.1:{port}");

            let error = ensure_endpoint_free(&endpoint).expect_err("已占用端口必须报错");
            assert!(
                error.to_string().contains("已有进程在监听"),
                "错误信息应直接说明端口被占用: {error}"
            );

            drop(listener);
            if ensure_endpoint_free(&endpoint).is_ok() {
                return;
            }
        }
        panic!("释放后的端口持续被其他并行测试占用");
    }

    #[test]
    fn malformed_endpoint_is_rejected() {
        assert!(ensure_endpoint_free("opc.tcp://127.0.0.1").is_err());
        assert!(ensure_endpoint_free("opc.tcp://localhost:4840").is_err());
        assert!(ensure_endpoint_free("opc.tcp://[::1]:4840").is_ok());
    }

    #[test]
    fn duplicate_and_wildcard_endpoints_are_rejected() {
        let error = ensure_no_overlapping_endpoints([
            ("a", "opc.tcp://127.0.0.1:8840"),
            ("b", "opc.tcp://127.0.0.1:8840"),
        ])
        .expect_err("完全相同的端点应报错");
        assert!(error.to_string().contains("端点重叠"), "{error}");

        let error = ensure_no_overlapping_endpoints([
            ("a", "opc.tcp://0.0.0.0:8840"),
            ("b", "opc.tcp://127.0.0.1:8840"),
        ])
        .expect_err("通配地址与同端口具体地址应报错");
        assert!(error.to_string().contains("端点重叠"), "{error}");

        // 同端口不同具体地址、或不同端口可以共存。
        ensure_no_overlapping_endpoints([
            ("a", "opc.tcp://127.0.0.1:8840"),
            ("b", "opc.tcp://127.0.0.2:8840"),
            ("c", "opc.tcp://127.0.0.1:8841"),
        ])
        .expect("不重叠的端点应通过");
    }
}
