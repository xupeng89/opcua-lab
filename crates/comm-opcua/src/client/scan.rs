//! 局域网探测发现：按网段并发探端口，连通的再走 `GetEndpoints`。
//!
//! 定位：这是**非标准**的发现方式，不依赖 LDS/mDNS，因此不需要对方配合，
//! 能发现任意厂商的 OPC UA Server（UaExpert、KEPServer、PLC 内置 Server 等）。
//! 代价是会产生扫描流量，且跨网段必须显式给 `cidr`。
//!
//! 标准化发现（LDS `FindServers` / LDS-ME mDNS）目前不可用：
//! `open62541` 0.12 的 Rust 封装没有 `FindServers`，`AsyncClient` 的原始
//! `*mut UA_Client` 也是私有字段；服务端侧的 LDS 注册/mDNS 回调同样未导出。

use anyhow::{Context, Result};
use comm_config::{DiscoveryScanConfig, cidr_hosts};
use std::net::{Ipv4Addr, SocketAddr, UdpSocket};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::net::TcpStream;
use tokio::sync::Semaphore;

use crate::client::discovery::{EndpointInfo, discover_endpoints};

/// 探测到的一台服务器：地址、建连耗时与端点清单。
#[derive(Debug, Clone)]
pub struct DiscoveredServer {
    /// `opc.tcp://<ip>:<port>`，可直接用于连接。
    pub endpoint: String,
    pub address: SocketAddr,
    /// TCP 建连耗时（不含 `GetEndpoints`）。
    pub rtt: Duration,
    /// 端点清单；`GetEndpoints` 失败时为空。
    pub endpoints: Vec<EndpointInfo>,
}

impl DiscoveredServer {
    /// 单行展示：地址 + 端点策略摘要。
    pub fn summary(&self) -> String {
        let policies = self
            .endpoints
            .iter()
            .map(|endpoint| format!("{} / {}", endpoint.policy_name(), endpoint.security_mode))
            .collect::<Vec<_>>()
            .join(", ");

        if policies.is_empty() {
            format!(
                "{} ({}ms, endpoints unavailable)",
                self.endpoint,
                self.rtt.as_millis()
            )
        } else {
            format!(
                "{} ({}ms) [{}]",
                self.endpoint,
                self.rtt.as_millis(),
                policies
            )
        }
    }
}

/// 一次扫描的结果。
#[derive(Debug, Clone)]
pub struct ScanReport {
    /// 实际扫描的网段；未配置 cidr 时为推导出的本机 /24。
    pub cidr: String,
    pub ports: Vec<u16>,
    pub hosts_scanned: usize,
    pub elapsed: Duration,
    pub servers: Vec<DiscoveredServer>,
}

impl ScanReport {
    /// 单行摘要，用于 TUI 头部显示。
    pub fn summary(&self) -> String {
        format!(
            "Discovery {}:{} → {} server(s), {} host(s), {}ms",
            self.cidr,
            join_ports(&self.ports),
            self.servers.len(),
            self.hosts_scanned,
            self.elapsed.as_millis()
        )
    }
}

fn join_ports(ports: &[u16]) -> String {
    ports
        .iter()
        .map(u16::to_string)
        .collect::<Vec<_>>()
        .join("/")
}

/// 本机 IPv4：靠一次 `connect` 让内核选路由，不发包。
///
/// 纯本地回环环境下可能失败（无默认路由），此时由调用方要求显式 `cidr`。
pub fn local_ipv4() -> Option<Ipv4Addr> {
    let socket = UdpSocket::bind("0.0.0.0:0").ok()?;
    socket.connect("8.8.8.8:80").ok()?;
    match socket.local_addr().ok()?.ip() {
        std::net::IpAddr::V4(addr) => Some(addr),
        std::net::IpAddr::V6(_) => None,
    }
}

/// 解析本次要扫的网段：显式 `cidr` 优先，否则用本机地址推导 /24。
pub fn scan_target_cidr(config: &DiscoveryScanConfig) -> Result<(String, Vec<Ipv4Addr>)> {
    if let Some(cidr) = config.cidr.as_deref() {
        let hosts = cidr_hosts(cidr).map_err(anyhow::Error::msg)?;
        return Ok((cidr.to_owned(), hosts));
    }

    let local = local_ipv4()
        .context("无法确定本机 IPv4（可能无默认路由），请在 discovery.scan.cidr 显式指定网段")?;
    let cidr = format!("{}/24", octets_prefix(local));
    let hosts = cidr_hosts(&cidr).map_err(anyhow::Error::msg)?;

    Ok((cidr, hosts))
}

/// 把 `192.168.1.7` 归一到 `192.168.1.0`，用于拼 /24 网段。
///
/// 必须输出完整四段：`cidr_hosts` 按 `Ipv4Addr` 解析，三段会被判非法。
fn octets_prefix(address: Ipv4Addr) -> String {
    let octets = address.octets();
    format!("{}.{}.{}.0", octets[0], octets[1], octets[2])
}

/// 探测单个地址端口：连通返回建连耗时，任何错误都视为不可达。
async fn probe(address: SocketAddr, timeout: Duration) -> Option<Duration> {
    let started = Instant::now();
    match tokio::time::timeout(timeout, TcpStream::connect(address)).await {
        Ok(Ok(stream)) => {
            drop(stream);
            Some(started.elapsed())
        }
        _ => None,
    }
}

/// 执行一次局域网扫描。
///
/// 两阶段：先并发建 TCP 连接筛出活主机，再对活主机逐个 `GetEndpoints`。
/// `GetEndpoints` 是阻塞调用，由 [`discover_endpoints`] 放进 `spawn_blocking`。
pub async fn scan_lan(config: &DiscoveryScanConfig) -> Result<ScanReport> {
    let started = Instant::now();
    let (cidr, hosts) = scan_target_cidr(config)?;
    let ports = config.ports();
    let timeout = config.timeout();
    let semaphore = Arc::new(Semaphore::new(config.concurrency()));

    let mut probes = tokio::task::JoinSet::new();
    for host in &hosts {
        for port in &ports {
            let address = SocketAddr::from((*host, *port));
            let permit = Arc::clone(&semaphore);
            probes.spawn(async move {
                let _permit = permit.acquire_owned().await.ok()?;
                probe(address, timeout).await.map(|rtt| (address, rtt))
            });
        }
    }

    let mut reachable = Vec::new();
    while let Some(result) = probes.join_next().await {
        if let Ok(Some(hit)) = result {
            reachable.push(hit);
        }
    }
    // 地址排序，保证同样输入下结果稳定，便于日志对比。
    reachable.sort_by_key(|(address, _)| (address.ip(), address.port()));

    // GetEndpoints 比 TCP 建连慢，单独给更宽的预算。
    let endpoint_timeout = timeout.max(Duration::from_secs(3));
    let mut servers = Vec::with_capacity(reachable.len());
    for (address, rtt) in reachable {
        let endpoint = format!("opc.tcp://{address}");
        let endpoints = discover_endpoints(&endpoint, endpoint_timeout)
            .await
            .unwrap_or_default();

        servers.push(DiscoveredServer {
            endpoint,
            address,
            rtt,
            endpoints,
        });
    }

    Ok(ScanReport {
        cidr,
        ports,
        hosts_scanned: hosts.len(),
        elapsed: started.elapsed(),
        servers,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn explicit_cidr_is_used_as_is() {
        let config = DiscoveryScanConfig {
            enabled: true,
            cidr: Some("10.1.2.0/24".into()),
            ..DiscoveryScanConfig::default()
        };
        let (cidr, hosts) = scan_target_cidr(&config).unwrap();

        assert_eq!(cidr, "10.1.2.0/24");
        assert_eq!(hosts.len(), 254);
        assert_eq!(hosts[0], "10.1.2.1".parse::<Ipv4Addr>().unwrap());
    }

    #[test]
    fn invalid_cidr_reports_reason() {
        let config = DiscoveryScanConfig {
            enabled: true,
            cidr: Some("10.1.2.0/8".into()),
            ..DiscoveryScanConfig::default()
        };
        let error = scan_target_cidr(&config).expect_err("过大的网段应被拒绝");
        assert!(error.to_string().contains("20..=32"), "{error}");
    }

    #[test]
    fn derived_cidr_from_local_address_is_full_quad() {
        let address: Ipv4Addr = "172.17.2.35".parse().unwrap();
        assert_eq!(octets_prefix(address), "172.17.2.0");
        // 推导结果必须能被 cidr_hosts 解析，否则扫描会在启动时报“非法 IPv4”。
        assert!(cidr_hosts("172.17.2.0/24").is_ok());
    }

    #[test]
    fn single_host_cidr_yields_one_target() {
        let config = DiscoveryScanConfig {
            enabled: true,
            cidr: Some("127.0.0.1/32".into()),
            ..DiscoveryScanConfig::default()
        };
        let (_, hosts) = scan_target_cidr(&config).unwrap();
        assert_eq!(hosts.len(), 1);
    }

    #[test]
    fn defaults_are_sane() {
        let config = DiscoveryScanConfig::default();
        assert_eq!(config.ports(), vec![4840, 4841]);
        assert_eq!(config.concurrency(), 64);
        assert_eq!(config.timeout(), Duration::from_millis(300));
    }

    #[test]
    fn report_summary_lists_counts() {
        let report = ScanReport {
            cidr: "192.168.1.0/24".into(),
            ports: vec![4840],
            hosts_scanned: 254,
            elapsed: Duration::from_millis(1_200),
            servers: Vec::new(),
        };
        assert!(report.summary().contains("0 server(s)"));
        assert!(report.summary().contains("1200ms"));
    }
}
