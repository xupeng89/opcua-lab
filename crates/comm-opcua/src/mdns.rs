//! 标准 mDNS 发现（OPC UA 的 LDS-ME 语义）。
//!
//! async-opcua 0.20.1 未提供 mDNS/DNS-SD 能力，本模块基于纯 Rust 的 `mdns-sd`
//! 实现与上游协议栈解耦的发现层：
//! - Server 侧：`start_server_instance` 在 `discovery.mdns.enabled = true` 时为每个
//!   Server 实例注册 `_opcua-tcp._tcp.local.` 服务（实例名 + hostname + 真实 IPv4/IPv6 +
//!   端口），UaExpert / 其他标准客户端可在「发现服务器」列表中看到本工程 Server；
//! - Client 侧：浏览同一服务类型，收集解析到的实例，拿到 `host:port` 后再逐台走
//!   `GetEndpoints`，得到带安全策略的端点清单，供 TUI 分组展示。
//!
//! 平台差异：macOS（mDNSResponder）与 Linux（Avahi）都能用，但多播在容器/防火墙
//! 里常被拦；这种情况继续用探测式 `scan`（A 路线）或独立 `opcua-lds` 兜底。

use crate::client::discovery::{EndpointInfo, discover_endpoints};
use crate::client::scan::local_ipv4;
use anyhow::{Context, Result};
pub use comm_config::MdnsConfig;
use mdns_sd::{ServiceDaemon, ServiceEvent, ServiceInfo, instance_name_unescaped};
use std::{
    collections::{BTreeMap, HashMap},
    net::IpAddr,
    time::{Duration, Instant},
};

/// mDNS 浏览到的一台设备。
#[derive(Clone, Debug)]
pub struct MdnsDevice {
    /// 服务实例名（`ServiceInfo` 的 my_name，不含服务类型）。
    pub instance: String,
    /// 供 TUI 直接连接的端点 URL。
    pub endpoint: String,
    /// 对端宣告的 hostname（`xxx.local.`）。
    pub host: String,
    pub port: u16,
    /// `GetEndpoints` 拿到的端点清单；对端拒绝/超时时为空。
    pub endpoints: Vec<EndpointInfo>,
}

impl MdnsDevice {
    /// 首选端点的安全策略展示名；没有端点清单时回退「未知策略」。
    pub fn policy_label(&self) -> String {
        self.endpoints
            .first()
            .map(EndpointInfo::policy_label)
            .unwrap_or_else(|| "未知策略".to_owned())
    }

    /// 单行摘要：端点 + 耗时/策略简短信息。
    pub fn summary(&self) -> String {
        format!(
            "{}  [{} / {}:{}]",
            self.endpoint, self.instance, self.host, self.port
        )
    }
}

/// 一次 mDNS 浏览的结果。
#[derive(Clone, Debug)]
pub struct MdnsReport {
    pub service_type: String,
    /// 浏览开始到第一条匹配的耗时；没匹配到为 `None`。
    pub first_match: Option<Duration>,
    /// 实际浏览窗口（配置超时），用于说明「等满窗口」与「多快发现」是两件事。
    pub window: Duration,
    pub devices: Vec<MdnsDevice>,
}

impl MdnsReport {
    pub fn summary(&self) -> String {
        let timing = match self.first_match {
            Some(first) => format!(
                "first {} / window {}",
                human_duration(first),
                human_duration(self.window)
            ),
            None => format!("no match / window {}", human_duration(self.window)),
        };
        format!(
            "mDNS {} → {} device(s), {timing}",
            self.service_type,
            self.devices.len()
        )
    }
}

/// 毫秒/秒可读化：`12ms`、`3.0s`。
fn human_duration(duration: Duration) -> String {
    let millis = duration.as_millis();
    if millis < 1_000 {
        format!("{millis}ms")
    } else {
        format!("{:.1}s", duration.as_secs_f64())
    }
}

/// 浏览服务列表，并对每台设备并发补 `GetEndpoints`。
///
/// `first_match` 只统计浏览阶段的第一条匹配；`window` 是配置的等待窗口。
/// 补端点走的是逐台建链，串行会把 N 台 × 超时累加起来，因此不并入计时。
pub async fn browse_mdns(config: &MdnsConfig, endpoint_timeout: Duration) -> Result<MdnsReport> {
    let service_type = config.service_type();
    let browse_for = config.timeout();

    let browsing_type = service_type.clone();
    let started = Instant::now();
    let outcome = tokio::task::spawn_blocking(move || browse_blocking(&browsing_type, browse_for))
        .await
        .context("mDNS 浏览任务异常退出")??;
    let _ = started;

    // 端点清单只用于分组/展示，拿不到不影响连接，因此失败一律降级为空。
    let devices = futures_util::future::join_all(outcome.entries.into_iter().map(
        |(instance, host, port, address)| async move {
            // IPv6 字面量必须加方括号，否则 `opc.tcp://::1:4840` 无法解析。
            let endpoint = match address {
                IpAddr::V4(address) => format!("opc.tcp://{address}:{port}"),
                IpAddr::V6(address) => format!("opc.tcp://[{address}]:{port}"),
            };
            let endpoints = discover_endpoints(&endpoint, endpoint_timeout)
                .await
                .unwrap_or_default();
            MdnsDevice {
                instance,
                endpoint,
                host,
                port,
                endpoints,
            }
        },
    ))
    .await;

    Ok(MdnsReport {
        service_type,
        first_match: outcome.first_match,
        window: browse_for,
        devices,
    })
}

/// 阻塞式浏览的产出：实例清单 + 第一条匹配的耗时。
struct BrowseOutcome {
    entries: Vec<(String, String, u16, IpAddr)>,
    first_match: Option<Duration>,
}

/// 阻塞式浏览：在 `duration` 内收集解析成功的实例（IPv4 优先，其次 IPv6）。
fn browse_blocking(service_type: &str, duration: Duration) -> Result<BrowseOutcome> {
    let daemon = ServiceDaemon::new().context("启动 mDNS daemon 失败（多播可能被系统禁用）")?;
    let receiver = daemon
        .browse(service_type)
        .with_context(|| format!("mDNS 浏览 {service_type} 失败"))?;

    let started = Instant::now();
    let deadline = started + duration;
    let mut first_match: Option<Duration> = None;
    let mut found: BTreeMap<String, (String, String, u16, IpAddr)> = BTreeMap::new();

    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            break;
        }
        match receiver.recv_timeout(remaining) {
            Ok(ServiceEvent::ServiceResolved(info)) => {
                let fullname = info.get_fullname().to_owned();
                // 优先 IPv4：双栈主机上 IPv4 通常更可达；IPv6 回退跳过链路本地（需 scope，URL 表达不便）。
                let address = info
                    .get_addresses_v4()
                    .into_iter()
                    .min()
                    .map(IpAddr::V4)
                    .or_else(|| {
                        info.get_addresses()
                            .iter()
                            .filter_map(|scoped| match scoped.to_ip_addr() {
                                IpAddr::V6(v6) if !v6.is_loopback() && !is_link_local_v6(v6) => {
                                    Some(IpAddr::V6(v6))
                                }
                                _ => None,
                            })
                            .min()
                    });
                let Some(address) = address else {
                    continue;
                };
                first_match.get_or_insert_with(|| started.elapsed());
                // 实例名里的 `.`/`\` 会被转义，必须按 DNS-SD 规则还原再展示。
                let instance = instance_name_unescaped(&fullname);
                found.entry(fullname).or_insert((
                    instance,
                    info.get_hostname().to_owned(),
                    info.get_port(),
                    address,
                ));
            }
            // 搜索开始/服务移出等事件与结果无关。
            Ok(_) => {}
            Err(_) => break,
        }
    }

    let _ = daemon.stop_browse(service_type);
    let _ = daemon.shutdown();

    // 同一 endpoint 可能被多份注册（同名冲突时 mdns-sd 会把实例名改成 `xxx (2)`），
    // 只保留实例名最短的那条，避免设备列表出现重复项。
    let mut by_endpoint: BTreeMap<(IpAddr, u16), (String, String, u16, IpAddr)> = BTreeMap::new();
    for entry in found.into_values() {
        let key = (entry.3, entry.2);
        match by_endpoint.get(&key) {
            Some(existing) if existing.0.len() <= entry.0.len() => {}
            _ => {
                by_endpoint.insert(key, entry);
            }
        }
    }

    Ok(BrowseOutcome {
        entries: by_endpoint.into_values().collect(),
        first_match,
    })
}

/// Server 侧的 mDNS 注册句柄；Drop 时注销并关闭 daemon，端口变更/重载自然重建。
pub struct MdnsRegistration {
    daemon: ServiceDaemon,
    fullname: String,
    service_type: String,
}

impl MdnsRegistration {
    /// 把 `opc.tcp://host:port` 作为服务实例注册出去。
    ///
    /// `host` 是 `0.0.0.0`/`::` 时用本机局域网 IPv4 代替（mDNS 只能宣告真实地址）。
    pub fn register(config: &MdnsConfig, endpoint: &str, application: &str) -> Result<Self> {
        let target = advertise_target(endpoint)?;
        let service_type = config.service_type();
        let host_name = match config.host_name() {
            Some(host) => normalize_hostname(host),
            None => default_hostname(),
        };
        // 缺省实例名带网卡后缀：同端口多进程（都绑 8840）时实例名天然不同，
        // 不用再靠 mdns-sd 的 `(2)` 改名 + 浏览层去重兜底。
        let instance = config.instance().map_or_else(
            || default_instance(application, target.port, target.iface.as_deref()),
            str::to_owned,
        );
        let address_list = target
            .addresses
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join(",");

        let info = ServiceInfo::new(
            &service_type,
            &instance,
            &host_name,
            address_list.as_str(),
            target.port,
            txt_properties(application),
        )
        .with_context(|| format!("构造 mDNS 服务信息失败: {instance} @ {address_list}"))?;
        let fullname = info.get_fullname().to_owned();

        let daemon = ServiceDaemon::new().context("启动 mDNS daemon 失败（多播可能被系统禁用）")?;
        daemon
            .register(info)
            .with_context(|| format!("注册 mDNS 服务失败: {fullname}"))?;

        if target.addresses.iter().all(IpAddr::is_loopback) {
            comm_core::log_err!(
                "[mDNS] 警告：{endpoint} 宣告的是回环地址，只有本机能连；跨机发现请把 endpoint 改成 0.0.0.0 或网卡 IP"
            );
        }

        Ok(Self {
            daemon,
            fullname,
            service_type,
        })
    }

    pub fn fullname(&self) -> &str {
        &self.fullname
    }

    pub fn service_type(&self) -> &str {
        &self.service_type
    }
}

/// 为所有启用了 `discovery.mdns` 的 Server 连接注册 mDNS 服务（best-effort）。
///
/// 多播被系统/防火墙拦住时只打印日志、不阻断 Server 启动；
/// 返回的句柄必须活到这一代 Server 结束（Drop 时注销）。
pub fn register_servers(connections: &comm_config::OpcuaConnections) -> Vec<MdnsRegistration> {
    connections
        .iter()
        .filter_map(|connection| {
            let config = connection
                .opcua
                .discovery
                .as_ref()
                .and_then(|discovery| discovery.mdns.as_ref())
                .filter(|mdns| mdns.enabled)?;

            match MdnsRegistration::register(config, &connection.opcua.endpoint, &connection.id) {
                Ok(registration) => {
                    comm_core::log_out!(
                        "[mDNS] 已注册 {} → {}",
                        registration.fullname(),
                        connection.opcua.endpoint
                    );
                    Some(registration)
                }
                Err(error) => {
                    comm_core::log_err!("[mDNS] 注册失败（{}）: {error:#}", connection.id);
                    None
                }
            }
        })
        .collect()
}

impl Drop for MdnsRegistration {
    fn drop(&mut self) {
        let _ = self.daemon.unregister(&self.fullname);
        let _ = self.daemon.shutdown();
    }
}

/// 注册要宣告的目标：地址（可多张网卡/双栈）、端口，以及地址所在网卡名。
/// LDS 注册（`lds.rs`）复用同一套地址解析。
pub(crate) struct AdvertiseTarget {
    pub(crate) addresses: Vec<IpAddr>,
    pub(crate) port: u16,
    pub(crate) iface: Option<String>,
}

/// 从 endpoint 解析要宣告的地址与端口；通配地址（`0.0.0.0` / `::`）换成本机地址。
pub(crate) fn advertise_target(endpoint: &str) -> Result<AdvertiseTarget> {
    let body = endpoint
        .trim()
        .strip_prefix("opc.tcp://")
        .with_context(|| format!("mDNS 注册要求 opc.tcp:// 端点: {endpoint}"))?;
    let (host, port) = body
        .rsplit_once(':')
        .with_context(|| format!("端点缺少端口: {endpoint}"))?;
    let port: u16 = port
        .parse()
        .with_context(|| format!("端点端口非法: {endpoint}"))?;
    let address: IpAddr = host
        .trim_matches(['[', ']'])
        .parse()
        .with_context(|| format!("mDNS 注册只支持 IP 字面量端点（IPv4 或 [IPv6]）: {endpoint}"))?;

    let addresses = if address.is_unspecified() {
        lan_addresses().with_context(|| {
            format!("无法确定本机局域网地址，mDNS 无法宣告 {endpoint}（可显式写具体地址）")
        })?
    } else {
        vec![address]
    };
    let iface = addresses
        .first()
        .and_then(|address| iface_name_for(*address));

    Ok(AdvertiseTarget {
        addresses,
        port,
        iface,
    })
}

/// 缺省实例名：`<application>-<端口>@<网卡>`；网卡解析不到时退回主机名首段。
fn default_instance(application: &str, port: u16, iface: Option<&str>) -> String {
    let suffix = iface.map_or_else(short_hostname, str::to_owned);
    truncate_label(
        &format!(
            "{}-{port}@{suffix}",
            sanitize_instance_component(application)
        ),
        63,
    )
}

/// DNS-SD 实例名只允许普通标签字符；`application_uri`（如 `urn:dtsp:opcua:server`）
/// 作为缺省应用名时必须把冒号等替换掉，避免构造 `ServiceInfo` 时直接报错。
fn sanitize_instance_component(raw: &str) -> String {
    let cleaned: String = raw
        .trim()
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '-' | '_') {
                c
            } else {
                '-'
            }
        })
        .collect();
    let trimmed = cleaned.trim_matches('-');
    if trimmed.is_empty() {
        "opcua".to_owned()
    } else {
        trimmed.to_owned()
    }
}

/// DNS 单标签上限 63 字节；按字符截断，避免注册阶段才报错。
fn truncate_label(label: &str, max_chars: usize) -> String {
    label.chars().take(max_chars).collect()
}

fn short_hostname() -> String {
    let host = default_hostname();
    host.trim_end_matches('.')
        .split('.')
        .next()
        .unwrap_or("host")
        .to_owned()
}

/// 该地址所属网卡名；显式写的、不属于本机的地址返回 `None`。
fn iface_name_for(address: IpAddr) -> Option<String> {
    for iface in if_addrs::get_if_addrs().ok()? {
        let matches = match (&iface.addr, address) {
            (if_addrs::IfAddr::V4(v4), IpAddr::V4(target)) => v4.ip == target,
            (if_addrs::IfAddr::V6(v6), IpAddr::V6(target)) => v6.ip == target,
            _ => false,
        };
        if matches {
            return Some(iface.name);
        }
    }
    None
}

/// 本机可宣告的地址：物理网卡优先，IPv4 在 IPv6 前；跳过回环/链路本地 IPv6。
fn lan_addresses() -> Option<Vec<IpAddr>> {
    let mut candidates = Vec::new();
    for iface in if_addrs::get_if_addrs().ok()? {
        if iface.is_loopback() {
            continue;
        }
        let Some(rank) = iface_rank(&iface.name) else {
            continue;
        };
        match iface.addr {
            if_addrs::IfAddr::V4(v4) => {
                let private_rank = if v4.ip.is_private() { 0 } else { 1 };
                candidates.push(((rank, 0, private_rank), IpAddr::V4(v4.ip)));
            }
            // 链路本地 IPv6 需要 scope id，URL/注册都不便表达，直接跳过。
            if_addrs::IfAddr::V6(v6) if !v6.ip.is_loopback() && !is_link_local_v6(v6.ip) => {
                let private_rank = if v6.ip.is_unique_local() { 0 } else { 1 };
                candidates.push(((rank, 1, private_rank), IpAddr::V6(v6.ip)));
            }
            _ => {}
        }
    }
    candidates.sort_by_key(|(key, _)| *key);
    let addresses: Vec<IpAddr> = candidates.into_iter().map(|(_, address)| address).collect();
    if addresses.is_empty() {
        return local_ipv4().map(|address| vec![IpAddr::V4(address)]);
    }
    Some(addresses)
}

fn is_link_local_v6(address: std::net::Ipv6Addr) -> bool {
    (address.segments()[0] & 0xffc0) == 0xfe80
}

/// DNS-SD 的 TXT 属性：`path` 是 OPC UA Part 12 约定的 endpoint path（缺省 `/`），
/// 严格的客户端靠它拼出 `opc.tcp://host:port/path`；`application` 便于人眼识别来源。
fn txt_properties(application: &str) -> HashMap<String, String> {
    let mut props = HashMap::new();
    props.insert("path".to_owned(), "/".to_owned());
    props.insert("application".to_owned(), application.to_owned());
    props
}

/// 网卡排序：越小越优先；`None` 表示明显不是局域网网卡（回环/容器/隧道）。
fn iface_rank(name: &str) -> Option<u8> {
    let name = name.to_ascii_lowercase();
    if [
        "lo",
        "docker",
        "veth",
        "br-",
        "bridge",
        "utun",
        "awdl",
        "llw",
        "vmnet",
        "tailscale",
        "zt",
        "wg",
    ]
    .iter()
    .any(|prefix| name.starts_with(prefix))
    {
        return None;
    }
    if name.starts_with("en0") || name.starts_with("eth0") {
        Some(0)
    } else if name.starts_with("en") || name.starts_with("eth") {
        Some(1)
    } else {
        Some(2)
    }
}

/// 缺省 hostname：`<本机名>.local.`（mDNS 规范要求以 `.local.` 结尾）。
fn default_hostname() -> String {
    let raw = std::process::Command::new("hostname")
        .output()
        .ok()
        .map(|output| String::from_utf8_lossy(&output.stdout).trim().to_owned())
        .filter(|name| !name.is_empty())
        .unwrap_or_else(|| "opcua-server".to_owned());
    normalize_hostname(&raw)
}

fn normalize_hostname(host: &str) -> String {
    let trimmed = host.trim().trim_end_matches('.');
    if trimmed.is_empty() {
        return "opcua-server.local.".to_owned();
    }
    // 已经带域（`xxx.local` / `xxx.example.com`）就按 FQDN 处理，只补结尾点；
    // 单标签主机名才补 `.local.`。
    if trimmed.contains('.') {
        format!("{trimmed}.")
    } else {
        format!("{trimmed}.local.")
    }
}

#[cfg(test)]
mod tests {
    use super::{
        advertise_target, default_instance, human_duration, normalize_hostname,
        sanitize_instance_component,
    };
    use std::net::IpAddr;
    use std::time::Duration;

    #[test]
    fn hostname_is_normalized_with_local_suffix() {
        assert_eq!(normalize_hostname("rig-01"), "rig-01.local.");
        assert_eq!(normalize_hostname("rig-01.local"), "rig-01.local.");
        assert_eq!(normalize_hostname(" rig-01.local. "), "rig-01.local.");
        // 带域的主机名按 FQDN 处理，不能拼成 xxx.example.com.local.
        assert_eq!(normalize_hostname("dtsp.example.com"), "dtsp.example.com.");
    }

    #[test]
    fn explicit_endpoint_address_and_port_are_used() {
        let target = advertise_target("opc.tcp://192.168.1.20:8840").unwrap();
        assert_eq!(target.addresses, vec![IpAddr::from([192, 168, 1, 20])]);
        assert_eq!(target.port, 8840);
        // 非本机地址解析不到网卡名，实例名回退主机名前缀。
        assert!(target.iface.is_none());
        assert!(
            default_instance("opcua-main", 8840, target.iface.as_deref())
                .starts_with("opcua-main-8840@")
        );
    }

    #[test]
    fn ipv6_endpoint_is_accepted_and_instance_falls_back_to_hostname() {
        let target = advertise_target("opc.tcp://[2001:db8::1]:8840").unwrap();
        assert_eq!(
            target.addresses,
            vec![IpAddr::from([0x2001, 0x0db8, 0, 0, 0, 0, 0, 1])]
        );
        assert!(target.iface.is_none(), "非本机地址没有网卡名");
        assert!(!default_instance("opcua-main", 8840, None).is_empty());
    }

    #[test]
    fn default_instance_has_interface_suffix_and_is_a_dns_label() {
        assert_eq!(
            default_instance("opcua-main", 8840, Some("en0")),
            "opcua-main-8840@en0"
        );
        // 同端口多进程靠实例名区分，而不是 mdns-sd 的 `(2)` 改名。
        assert_eq!(
            default_instance("opcua-main", 8840, Some("eth1"))
                .rsplit_once('@')
                .map(|(_, suffix)| suffix),
            Some("eth1")
        );
        let long = default_instance(&"a".repeat(80), 8840, Some("en0"));
        assert_eq!(long.chars().count(), 63, "实例名超过 DNS 单标签上限要截断");
    }

    #[test]
    fn wildcard_endpoint_falls_back_to_local_address() {
        // 0.0.0.0 无法宣告：必须换成本机地址；取不到时返回错误而不是注册一个错地址。
        match advertise_target("opc.tcp://0.0.0.0:8840") {
            Ok(target) => {
                assert_eq!(target.port, 8840);
                assert!(
                    !target
                        .addresses
                        .iter()
                        .any(|address| address.is_unspecified()),
                    "宣告地址不能是 0.0.0.0"
                );
                assert!(target.iface.is_some(), "本机地址应能解析出网卡名");
            }
            Err(error) => assert!(error.to_string().contains("无法确定本机局域网地址")),
        }
    }

    #[test]
    fn summary_separates_first_match_from_window() {
        use super::MdnsReport;
        assert_eq!(human_duration(Duration::from_millis(12)), "12ms");
        assert_eq!(human_duration(Duration::from_millis(3_000)), "3.0s");

        let report = MdnsReport {
            service_type: "_opcua-tcp._tcp.local.".into(),
            first_match: Some(Duration::from_millis(12)),
            window: Duration::from_millis(3_000),
            devices: Vec::new(),
        };
        assert_eq!(
            report.summary(),
            "mDNS _opcua-tcp._tcp.local. → 0 device(s), first 12ms / window 3.0s"
        );

        let empty = MdnsReport {
            first_match: None,
            ..report
        };
        assert!(empty.summary().contains("no match / window 3.0s"));
    }

    #[test]
    fn application_uri_is_sanitized_for_instance_label() {
        assert_eq!(
            sanitize_instance_component("urn:dtsp:opcua:server"),
            "urn-dtsp-opcua-server"
        );
        assert_eq!(
            default_instance("urn:dtsp:opcua:server", 8850, Some("en0")),
            "urn-dtsp-opcua-server-8850@en0"
        );
        assert_eq!(sanitize_instance_component("::: "), "opcua");
    }

    #[test]
    fn txt_properties_carry_part12_path() {
        use super::txt_properties;

        let props = txt_properties("opcua-main");
        assert_eq!(props.get("path").map(String::as_str), Some("/"));
        assert_eq!(
            props.get("application").map(String::as_str),
            Some("opcua-main")
        );
    }

    #[test]
    fn virtual_interfaces_are_not_advertised() {
        use super::iface_rank;

        assert_eq!(iface_rank("en0"), Some(0));
        assert_eq!(iface_rank("eth0"), Some(0));
        assert_eq!(iface_rank("en7"), Some(1));
        for name in [
            "lo0",
            "docker0",
            "veth12",
            "br-abc",
            "utun3",
            "awdl0",
            "llw0",
            "tailscale0",
        ] {
            assert_eq!(iface_rank(name), None, "{name} 不应参与 mDNS 宣告");
        }
    }

    #[test]
    fn invalid_endpoints_are_rejected() {
        assert!(advertise_target("http://127.0.0.1:8840").is_err());
        assert!(advertise_target("opc.tcp://127.0.0.1").is_err());
        assert!(advertise_target("opc.tcp://:8840").is_err());
        assert!(advertise_target("opc.tcp://host.local:8840").is_err());
    }
}
