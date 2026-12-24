use serde::Deserialize;
use std::collections::HashMap;

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AppConfig {
    pub application: ApplicationConfig,
    #[serde(default)]
    pub connections: Vec<ConnectionConfig>,
}

impl AppConfig {
    /// 所有启用的、指定角色的 OPC UA 连接配置，返回 `(连接 ID, 配置)`。
    pub fn enabled_opcua_connections(
        &self,
        role: OpcuaRole,
    ) -> impl Iterator<Item = (&str, &OpcuaConfig)> {
        self.connections
            .iter()
            .filter_map(move |connection| match connection {
                ConnectionConfig::Opcua {
                    id,
                    role: configured_role,
                    enabled: true,
                    opcua,
                    ..
                } if *configured_role == role => Some((id.as_str(), opcua)),
                _ => None,
            })
    }

    /// 指定连接 ID 的分组标签（显式 `group`）；未配置时为 None。
    pub fn connection_group(&self, connection_id: &str) -> Option<&str> {
        self.connections
            .iter()
            .find(|connection| connection.id() == connection_id)
            .and_then(|connection| connection.group())
    }

    /// 第一个启用的、指定角色的 OPC UA 连接配置。
    pub fn enabled_opcua(&self, role: OpcuaRole) -> Option<&OpcuaConfig> {
        self.enabled_opcua_connections(role)
            .next()
            .map(|(_, opcua)| opcua)
    }

    /// 按连接 ID 查找启用的、指定角色的 OPC UA 连接配置。
    pub fn enabled_opcua_by_id(&self, role: OpcuaRole, id: &str) -> Option<&OpcuaConfig> {
        self.enabled_opcua_connections(role)
            .find_map(|(connection_id, opcua)| (connection_id == id).then_some(opcua))
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ApplicationConfig {
    pub name: String,
    pub config_version: u32,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(tag = "protocol", rename_all = "snake_case")]
// 配置只在启动时解析一次，枚举体积不影响运行时，不做装箱。
#[allow(clippy::large_enum_variant)]
pub enum ConnectionConfig {
    Opcua {
        id: String,
        role: OpcuaRole,
        enabled: bool,
        /// 设备分组标签（可选，缺省不分组）；纯展示与批量操作维度，不影响连接。
        #[serde(default)]
        group: Option<String>,
        opcua: OpcuaConfig,
    },
    Mqtt {
        id: String,
        role: MqttRole,
        enabled: bool,
        #[serde(default)]
        group: Option<String>,
        mqtt: MqttConfig,
    },
    ModbusTcp {
        id: String,
        role: ModbusRole,
        enabled: bool,
        #[serde(default)]
        group: Option<String>,
        modbus_tcp: ModbusConfig,
    },
}

impl ConnectionConfig {
    pub fn id(&self) -> &str {
        match self {
            Self::Opcua { id, .. } | Self::Mqtt { id, .. } | Self::ModbusTcp { id, .. } => id,
        }
    }

    pub fn enabled(&self) -> bool {
        match self {
            Self::Opcua { enabled, .. }
            | Self::Mqtt { enabled, .. }
            | Self::ModbusTcp { enabled, .. } => *enabled,
        }
    }

    /// 设备分组标签；None 表示未分组。
    pub fn group(&self) -> Option<&str> {
        match self {
            Self::Opcua { group, .. }
            | Self::Mqtt { group, .. }
            | Self::ModbusTcp { group, .. } => group.as_deref(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OpcuaRole {
    Client,
    Server,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MqttRole {
    Publisher,
    Subscriber,
    Both,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ModbusRole {
    Client,
    Server,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(try_from = "OpcuaConfigWire")]
pub struct OpcuaConfig {
    pub endpoint: String,
    pub application_uri: String,
    /// 本连接声明使用的命名空间 URI；首项为主命名空间。
    pub namespace_uris: Vec<String>,
    /// URI → 发现键短名；缺省取 URI 末段。只在多命名空间时参与发现键前缀。
    pub namespace_aliases: HashMap<String, String>,
    pub security_policy: String,
    pub security_mode: String,
    /// 订阅/采样参数；缺省时使用 UA 默认值（500ms 发布、队列 1、丢弃最旧）。
    pub subscription: Option<SubscriptionConfig>,
    /// 连接与心跳的可靠性参数；缺省时使用内置默认值。
    pub reliability: Option<ReliabilityConfig>,
    /// 证书与用户认证；缺少该段表示匿名 + 无加密（保持旧配置可用）。
    pub security: Option<SecurityConfig>,
    /// 端点发现：连接前先 GetEndpoints，按安全偏好挑选端点；缺省关闭。
    pub discovery: Option<DiscoveryConfig>,
    /// 事件订阅参数；缺省时接收全部 severity。
    pub events: Option<EventSubscriptionConfig>,
    /// 内置 LDS 服务端（仅 Server 角色）；缺省不启动。
    pub lds_server: Option<LdsServerConfig>,
    /// 客户端点位映射缓存文件（仅 Client 角色）；缺省不持久化。配置后进程重启可复用
    /// 上次解析的 NodeId（仍会重映射命名空间并批量校验有效性），跳过首次全量发现。
    pub mapping_cache_path: Option<String>,
}

impl OpcuaConfig {
    /// 主命名空间：缺省归属与缺省解析都用它。
    pub fn primary_namespace(&self) -> &str {
        self.namespace_uris
            .first()
            .map(String::as_str)
            .unwrap_or_default()
    }

    /// URI 对应的发现键别名；显式配置优先，否则取 URI 末段。
    pub fn namespace_alias(&self, uri: &str) -> String {
        self.namespace_aliases
            .get(uri)
            .cloned()
            .unwrap_or_else(|| Self::default_namespace_alias(uri))
    }

    /// 缺省别名：URI 最后一个非空路径段。
    pub fn default_namespace_alias(uri: &str) -> String {
        uri.rsplit([':', '/', '#'])
            .find(|segment| !segment.is_empty())
            .unwrap_or(uri)
            .to_owned()
    }
}

/// 反序列化中转：同时接受旧的 `namespace_uri` 与新的 `namespace_uris`，
/// 两者同时出现时给出明确互斥错误。
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct OpcuaConfigWire {
    endpoint: String,
    application_uri: String,
    #[serde(default)]
    namespace_uri: Option<String>,
    #[serde(default)]
    namespace_uris: Option<Vec<String>>,
    #[serde(default)]
    namespace_aliases: HashMap<String, String>,
    security_policy: String,
    security_mode: String,
    #[serde(default)]
    subscription: Option<SubscriptionConfig>,
    #[serde(default)]
    reliability: Option<ReliabilityConfig>,
    #[serde(default)]
    security: Option<SecurityConfig>,
    #[serde(default)]
    discovery: Option<DiscoveryConfig>,
    #[serde(default)]
    events: Option<EventSubscriptionConfig>,
    #[serde(default)]
    lds_server: Option<LdsServerConfig>,
    #[serde(default)]
    mapping_cache_path: Option<String>,
}

impl TryFrom<OpcuaConfigWire> for OpcuaConfig {
    type Error = String;

    fn try_from(raw: OpcuaConfigWire) -> Result<Self, Self::Error> {
        let namespace_uris = match (raw.namespace_uri, raw.namespace_uris) {
            (Some(_), Some(_)) => {
                return Err("namespace_uri 与 namespace_uris 互斥，只能配置其中一个".to_owned());
            }
            (Some(one), None) => vec![one],
            (None, Some(many)) => many,
            (None, None) => Vec::new(),
        };

        Ok(Self {
            endpoint: raw.endpoint,
            application_uri: raw.application_uri,
            namespace_uris,
            namespace_aliases: raw.namespace_aliases,
            security_policy: raw.security_policy,
            security_mode: raw.security_mode,
            subscription: raw.subscription,
            reliability: raw.reliability,
            security: raw.security,
            discovery: raw.discovery,
            events: raw.events,
            lds_server: raw.lds_server,
            mapping_cache_path: raw.mapping_cache_path,
        })
    }
}
/// 旧版“进程内 LDS”开关（已停用，仅为兼容旧配置保留解析）。
///
/// async-opcua 0.20.1 不提供内嵌 DiscoveryServer，开启后 `opcua-server` 会报错退出；
/// 标准发现请启动独立进程 `opcua-lds`（配置见 `LdsServiceConfig` / `config/lds.toml`）。
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct LdsServerConfig {
    pub enabled: bool,
    /// 监听端口；缺省 4840。
    pub port: Option<u16>,
    /// ApplicationUri；缺省 `urn:dtsp:opcua:lds`。
    pub application_uri: Option<String>,
    /// 注册记录清理 TTL（秒）；缺省 3600，0 表示不自动清理。
    pub cleanup_timeout_secs: Option<u64>,
}

impl LdsServerConfig {
    pub const DEFAULT_PORT: u16 = 4840;
    pub const DEFAULT_APPLICATION_URI: &'static str = "urn:dtsp:opcua:lds";

    /// 监听端口；0 视为未配置。
    pub fn port(&self) -> u16 {
        self.port
            .filter(|port| *port != 0)
            .unwrap_or(Self::DEFAULT_PORT)
    }

    /// ApplicationUri（去空白），缺省 `urn:dtsp:opcua:lds`。
    pub fn application_uri(&self) -> &str {
        self.application_uri
            .as_deref()
            .map(str::trim)
            .filter(|uri| !uri.is_empty())
            .unwrap_or(Self::DEFAULT_APPLICATION_URI)
    }

    /// 注册记录清理 TTL（秒），缺省 3600（1 小时）。
    pub fn cleanup_timeout_secs(&self) -> u32 {
        let secs = self.cleanup_timeout_secs.unwrap_or(3_600);
        u32::try_from(secs).unwrap_or(u32::MAX)
    }
}

/// 独立 LDS 服务（`opcua-lds`）的配置。
///
/// 与 `[connections.opcua.lds_server]` 无关：那是旧版“随业务 Server 一起启动”的
/// 内嵌开关，现已停用。独立 LDS 进程从 `config/lds.toml` 读取本结构，
/// 单独监听、单独配置应用标识与注册表策略。
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct LdsServiceConfig {
    pub application: LdsApplicationConfig,
    pub server: LdsServiceServerConfig,
    pub registry: LdsRegistryConfig,
}

impl LdsServiceConfig {
    /// 校验独立 LDS 配置；返回可直接展示给操作者的错误。
    pub fn validate(&self) -> std::result::Result<(), String> {
        if self.application.name.trim().is_empty() {
            return Err("application.name 不能为空".to_owned());
        }
        if self.application.application_uri.trim().is_empty() {
            return Err("application.application_uri 不能为空".to_owned());
        }
        if self.application.product_uri.trim().is_empty() {
            return Err("application.product_uri 不能为空".to_owned());
        }
        if self.server.host.trim().is_empty() {
            return Err("server.host 不能为空".to_owned());
        }
        if self.server.port == 0 {
            return Err("server.port 不能为 0".to_owned());
        }
        let path = self.server.endpoint_path.trim();
        if path.contains(char::is_whitespace) {
            return Err("server.endpoint_path 不能包含空白字符".to_owned());
        }
        if !path.is_empty() && !path.starts_with('/') {
            return Err("server.endpoint_path 必须以 / 开头".to_owned());
        }
        if self
            .server
            .advertised_host
            .as_deref()
            .is_some_and(|host| host.trim().is_empty() || host.contains(char::is_whitespace))
        {
            return Err("server.advertised_host 不能为空白或包含空白字符".to_owned());
        }
        if self.registry.max_servers == 0 {
            return Err("registry.max_servers 必须 >= 1".to_owned());
        }
        if self.registry.cleanup_interval_secs == 0 {
            return Err("registry.cleanup_interval_secs 必须 >= 1".to_owned());
        }
        Ok(())
    }

    /// 归一化端点路径：空路径表示根路径，其余保证以 `/` 开头。
    pub fn endpoint_path(&self) -> String {
        let path = self.server.endpoint_path.trim();
        if path.is_empty() {
            String::new()
        } else if path.starts_with('/') {
            path.to_owned()
        } else {
            format!("/{path}")
        }
    }
}

/// LDS 的 ApplicationDescription 标识。
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct LdsApplicationConfig {
    /// 展示名，写入 ApplicationDescription.applicationName。
    pub name: String,
    /// ApplicationUri，写入 applicationUri 与 FindServers 过滤键。
    pub application_uri: String,
    /// ProductUri，写入 productUri。
    pub product_uri: String,
}

impl Default for LdsApplicationConfig {
    fn default() -> Self {
        Self {
            name: "DTSP Local Discovery Server".to_owned(),
            application_uri: "urn:dtsp:opcua:lds".to_owned(),
            product_uri: "urn:dtsp:opcua:lds".to_owned(),
        }
    }
}

/// LDS 监听与对外公布的端点参数。
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct LdsServiceServerConfig {
    /// 监听地址；缺省 `0.0.0.0`。
    pub host: String,
    /// 监听端口；缺省 4840（OPC UA 发现服务标准端口）。
    pub port: u16,
    /// 端点路径；缺省 `/UADiscovery`。
    pub endpoint_path: String,
    /// 对外公布的主机名/IP；缺省按客户端请求地址或监听地址推断。
    pub advertised_host: Option<String>,
}

impl Default for LdsServiceServerConfig {
    fn default() -> Self {
        Self {
            host: "0.0.0.0".to_owned(),
            port: 4840,
            endpoint_path: "/UADiscovery".to_owned(),
            advertised_host: None,
        }
    }
}

/// LDS 注册表策略。
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct LdsRegistryConfig {
    /// 注册记录 TTL（秒）；缺省 3600，0 表示不自动清理。
    pub ttl_secs: u64,
    /// 注册表容量上限；缺省 100，超出时淘汰最早注册的记录。
    pub max_servers: usize,
    /// 过期清理周期（秒）；缺省 30。
    pub cleanup_interval_secs: u64,
}

impl Default for LdsRegistryConfig {
    fn default() -> Self {
        Self {
            ttl_secs: 3_600,
            max_servers: 100,
            cleanup_interval_secs: 30,
        }
    }
}

/// 客户端事件订阅参数。
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct EventSubscriptionConfig {
    /// severity 下限（0..=1000）；低于该值的通知在客户端丢弃。
    pub min_severity: u16,
    /// 额外选择的自定义事件字段名（按 ns0 BrowseName 匹配）；缺省只收标准字段。
    pub extra_fields: Vec<String>,
}

/// 连接前的端点发现与选择策略。
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct DiscoveryConfig {
    pub enabled: bool,
    /// 覆盖配置的安全策略，用于"跟随服务端能力"；缺省沿用 `security_policy`。
    pub security_policy: Option<String>,
    /// 覆盖配置的安全模式；缺省沿用 `security_mode`。
    pub security_mode: Option<String>,
    /// GetEndpoints 超时（毫秒）；缺省 3s。
    pub timeout_ms: Option<u64>,
    /// 局域网探测发现（非标准 LDS/mDNS，按网段探端口后走 GetEndpoints）。
    pub scan: Option<DiscoveryScanConfig>,
    /// 标准 mDNS 发现：Client 浏览服务列表，Server 注册自己（LDS-ME 语义）。
    pub mdns: Option<MdnsConfig>,
    /// 标准 LDS 发现：Client 向 LDS 发 FindServers/FindServersOnNetwork，
    /// Server 周期性向 LDS 发 RegisterServer 注册自己。
    pub lds: Option<LdsConfig>,
}

impl DiscoveryConfig {
    /// 发现超时，默认 3s 且不允许为 0。
    pub fn timeout(&self) -> std::time::Duration {
        std::time::Duration::from_millis(self.timeout_ms.unwrap_or(3_000).max(1))
    }
}

/// mDNS 发现配置（`_opcua-tcp._tcp.local.`，OPC UA 的 LDS-ME 服务类型）。
///
/// 同一段配置在 Server 上是「注册自己」，在 Client 上是「浏览别人」：
/// 这样不依赖库内 mDNS 开关，其他工具（UaExpert 等）也能发现本工程 Server。
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct MdnsConfig {
    pub enabled: bool,
    /// 服务类型；缺省 `_opcua-tcp._tcp.local.`（必须带结尾点）。
    pub service_type: Option<String>,
    /// Server 注册时使用的实例名；缺省 `<application>-<端口>@<网卡>`（同端口多进程靠后缀区分）。
    pub instance: Option<String>,
    /// Server 注册时的 hostname；缺省 `<本机主机名>.local.`。
    pub host_name: Option<String>,
    /// Client 浏览服务的等待时长（毫秒）；缺省 3s。
    pub timeout_ms: Option<u64>,
}

impl MdnsConfig {
    pub const DEFAULT_SERVICE_TYPE: &'static str = "_opcua-tcp._tcp.local.";

    /// 规范化服务类型（补结尾点），用于注册与浏览必须一致的场景。
    pub fn service_type(&self) -> String {
        let raw = self
            .service_type
            .as_deref()
            .unwrap_or(Self::DEFAULT_SERVICE_TYPE)
            .trim();
        if raw.ends_with('.') {
            raw.to_owned()
        } else {
            format!("{raw}.")
        }
    }

    /// 浏览等待时长，缺省 3s（100ms..=30s，避免一闪而过或长时间占住扫描）。
    pub fn timeout(&self) -> std::time::Duration {
        let ms = self.timeout_ms.unwrap_or(3_000).clamp(100, 30_000);
        std::time::Duration::from_millis(ms)
    }

    pub fn instance(&self) -> Option<&str> {
        self.instance
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
    }

    pub fn host_name(&self) -> Option<&str> {
        self.host_name
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
    }
}

/// 标准 LDS（Local Discovery Server）发现配置。
///
/// 同一段配置按角色分别生效：Server 周期性向 `url` 指向的 LDS 注册自己
/// （RegisterServer，停机时注销），Client 向同一 LDS 查询服务器清单
/// （FindServers，LDS-ME 时再补 FindServersOnNetwork）。
/// LDS 本身由独立进程 `opcua-lds` 提供（默认端口 4840，配置 `config/lds.toml`）；
/// 业务 Server 内嵌 LDS 不受支持，`lds_server.enabled` 必须保持关闭。
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct LdsConfig {
    pub enabled: bool,
    /// LDS 端点 URL；缺省 `opc.tcp://127.0.0.1:4840`。
    pub url: Option<String>,
    /// 单次查询/注册超时（毫秒）；缺省 3s。
    pub timeout_ms: Option<u64>,
    /// Server 周期注册间隔（秒）；缺省 30s。LDS 侧记录有 TTL，
    /// 间隔必须明显小于 TTL，掉一次注册不至于被清掉。
    pub register_interval_secs: Option<u64>,
    /// FindServersOnNetwork 单次最多返回的记录数；缺省 100。
    pub max_records: Option<u32>,
}

impl LdsConfig {
    pub const DEFAULT_URL: &'static str = "opc.tcp://127.0.0.1:4840";

    /// LDS 端点 URL（去空白），缺省本机 4840。
    pub fn url(&self) -> String {
        self.url
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(Self::DEFAULT_URL)
            .to_owned()
    }

    /// 查询/注册超时，缺省 3s（100ms..=30s）。
    pub fn timeout(&self) -> std::time::Duration {
        let ms = self.timeout_ms.unwrap_or(3_000).clamp(100, 30_000);
        std::time::Duration::from_millis(ms)
    }

    /// 周期注册间隔，缺省 30s（5s..=1h）。
    pub fn register_interval(&self) -> std::time::Duration {
        let secs = self.register_interval_secs.unwrap_or(30).clamp(5, 3_600);
        std::time::Duration::from_secs(secs)
    }

    /// FindServersOnNetwork 记录上限，缺省 100，至少 1。
    pub fn max_records(&self) -> u32 {
        self.max_records.unwrap_or(100).max(1)
    }
}

/// 局域网探测发现配置。
///
/// 这是“非标准但能立刻用”的发现方式：对本网段主机的 OPC UA 端口建 TCP 连接，
/// 连通的再走 `GetEndpoints` 拿端点清单。它不需要对方支持 LDS/mDNS，
/// 因此能发现任意厂商的 Server；代价是有扫描流量、跨网段必须显式给 cidr。
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct DiscoveryScanConfig {
    pub enabled: bool,
    /// 目标网段，形如 `192.168.1.0/24`；缺省取本机 IPv4 所在 /24。
    pub cidr: Option<String>,
    /// 探测端口，缺省 `[4840, 4841]`。
    pub ports: Option<Vec<u16>>,
    /// 并发建连数，缺省 64，允许 1..=256。
    pub concurrency: Option<usize>,
    /// 单主机建连超时（毫秒），缺省 300。
    pub timeout_ms: Option<u64>,
}

impl DiscoveryScanConfig {
    /// 探测端口；空列表视为缺省。
    pub fn ports(&self) -> Vec<u16> {
        self.ports
            .clone()
            .filter(|ports| !ports.is_empty())
            .unwrap_or_else(|| vec![4840, 4841])
    }

    /// 并发建连数，钳在 1..=256，避免误配打爆句柄。
    pub fn concurrency(&self) -> usize {
        self.concurrency.unwrap_or(64).clamp(1, 256)
    }

    /// 单主机建连超时，最小 1ms。
    pub fn timeout(&self) -> std::time::Duration {
        std::time::Duration::from_millis(self.timeout_ms.unwrap_or(300).max(1))
    }
}

/// 解析 IPv4 网段 `a.b.c.d/n`，返回该网段内全部主机地址（不含网络/广播地址）。
///
/// 只支持 IPv4，前缀长度 20..=32：再大的网段会把扫描变成 6 万次建连，
/// 不属于“局域网调试”的合理范围。
pub fn cidr_hosts(cidr: &str) -> Result<Vec<std::net::Ipv4Addr>, String> {
    use std::net::Ipv4Addr;

    let (addr, prefix) = cidr
        .split_once('/')
        .ok_or_else(|| format!("网段必须形如 a.b.c.d/n: {cidr}"))?;
    let addr: Ipv4Addr = addr
        .parse()
        .map_err(|_| format!("网段地址不是合法 IPv4: {addr}"))?;
    let prefix: u32 = prefix
        .parse()
        .map_err(|_| format!("网段前缀长度不是数字: {cidr}"))?;

    if !(20..=32).contains(&prefix) {
        return Err(format!(
            "网段前缀必须为 20..=32（最大 4096 台主机）: {cidr}"
        ));
    }

    let mask = if prefix == 32 {
        u32::MAX
    } else {
        u32::MAX << (32 - prefix)
    };
    let network = u32::from(addr) & mask;
    let broadcast = network | !mask;

    // /32 只有一个地址，此时 network == broadcast，不能按“排除网络/广播”处理。
    if prefix == 32 {
        return Ok(vec![addr]);
    }

    let mut hosts = Vec::new();
    for raw in network..=broadcast {
        if raw == network || raw == broadcast {
            continue;
        }
        hosts.push(Ipv4Addr::from(raw));
    }

    Ok(hosts)
}

/// 客户端多证书组：每组一对证书/私钥，运行时只启用其中一组。
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CertificateGroupConfig {
    /// 组名；同一连接内唯一，用于 `active_certificate_group` 引用。
    pub name: String,
    /// 该组的证书路径（DER/PEM）。
    pub certificate: String,
    /// 该组的私钥路径（DER/PEM）。
    pub private_key: String,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct SecurityConfig {
    /// 本端证书路径（DER/PEM）。启用加密时必填；配置 `certificate_groups` 时由当前组解析。
    pub certificate: Option<String>,
    /// 本端私钥路径（DER/PEM）。启用加密时必填；配置 `certificate_groups` 时由当前组解析。
    pub private_key: Option<String>,
    /// 可选的多证书组；非空时优先于 `certificate` / `private_key`。
    pub certificate_groups: Vec<CertificateGroupConfig>,
    /// 当前启用的证书组名；缺省使用第一组，切换时写回该字段。
    pub active_certificate_group: Option<String>,
    /// 信任证书目录（DER）：客户端用于校验服务端证书链，服务端用于校验客户端证书链。
    pub trust_list: Option<String>,
    /// 服务端使用的证书吊销列表目录（DER CRL）；配置后未覆盖的签发者会被拒绝。
    pub crl_list: Option<String>,
    /// 服务端：不受信对端证书的落盘目录（rejected）。缺省不落盘。
    /// 校验失败时按 `CN[指纹].der` 写入，运维核对后人工移入 trust_list。
    pub rejected_dir: Option<String>,
    /// 跳过证书校验（仅实验环境）。
    pub accept_all: bool,
    /// 用户名；与 password 同时配置才启用，角色固定为 admin（全部权限）。
    pub username: Option<String>,
    pub password: Option<String>,
    /// 多用户与角色；服务端按 role 与点位 read_roles/write_roles 做节点级授权。
    /// 配置该项时不能再同时配置 username/password。
    #[serde(default)]
    pub users: Vec<UserConfig>,
    /// 仅服务端生效：安全模式下允许 None 通道建立会话（调试用，默认关闭）。
    /// 默认 false 时 None 通道只能做端点发现，不能读写点位。
    #[serde(default)]
    pub allow_none_sessions: bool,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UserConfig {
    pub username: String,
    pub password: String,
    /// 角色名；`admin` 为内置全权限角色。
    pub role: String,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReliabilityConfig {
    /// 单次连接尝试的总超时。
    #[serde(default = "default_connect_timeout_ms")]
    pub connect_timeout_ms: u64,
    /// 连接地址探测（读取 NamespaceArray）的超时。
    #[serde(default = "default_probe_timeout_ms")]
    pub probe_timeout_ms: u64,
    #[serde(default = "default_heartbeat_interval_ms")]
    pub heartbeat_interval_ms: u64,
    #[serde(default = "default_heartbeat_timeout_ms")]
    pub heartbeat_timeout_ms: u64,
    /// 连续心跳失败达到该次数即判定连接丢失。
    #[serde(default = "default_max_heartbeat_failures")]
    pub max_heartbeat_failures: u32,
    /// 陈旧判定时效：超过该时长没有新值即降级为 Uncertain；缺省 10s。
    #[serde(default = "default_stale_after_ms")]
    pub stale_after_ms: u64,
    /// 心跳判定断线后，给底层自动重连与会话重激活的宽限；超时才重建会话。
    /// 缺省 30s：宽限期内订阅与监控项保持不动，避免重新订阅造成的数据空窗。
    #[serde(default = "default_session_recovery_ms")]
    pub session_recovery_ms: u64,
}

fn default_stale_after_ms() -> u64 {
    10_000
}

fn default_session_recovery_ms() -> u64 {
    5_000
}

fn default_connect_timeout_ms() -> u64 {
    5_000
}

fn default_probe_timeout_ms() -> u64 {
    4_000
}

fn default_heartbeat_interval_ms() -> u64 {
    3_000
}

fn default_heartbeat_timeout_ms() -> u64 {
    2_000
}

fn default_max_heartbeat_failures() -> u32 {
    2
}

/// 订阅死区类型：绝对死区或基于 EURange 的百分比死区。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SubscriptionDeadbandType {
    /// 变化量绝对值不超过 `deadband` 时抑制（默认）。
    #[default]
    Absolute,
    /// 变化量占 `EURange` 百分比不超过 `deadband`（0–100）时抑制。
    Percent,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SubscriptionConfig {
    /// 请求的发布间隔；服务端可能返回修订后的值。
    #[serde(default = "default_publishing_interval_ms")]
    pub publishing_interval_ms: u64,
    /// 采样间隔；缺省表示跟随发布间隔（UA 的 -1 语义）。
    pub sampling_interval_ms: Option<u64>,
    #[serde(default = "default_queue_size")]
    pub queue_size: u32,
    #[serde(default = "default_discard_oldest")]
    pub discard_oldest: bool,
    /// 订阅生命周期计数（× 发布间隔）。
    #[serde(default = "default_lifetime_count")]
    pub lifetime_count: u32,
    /// 无数据时的 keep-alive 周期数（× 发布间隔）。
    #[serde(default = "default_max_keep_alive_count")]
    pub max_keep_alive_count: u32,
    /// 数值型标量点位的死区；缺省关闭。
    ///
    /// 只作用于 Int32 / Int64 / Double 标量监控项：变化幅度未超过该值不上报，
    /// 状态码变化仍会立即上报。数组、Boolean、String 点位会跳过该过滤器。
    #[serde(default)]
    pub deadband: Option<f64>,
    /// 死区类型；缺省为 `absolute`，`percent` 时 `deadband` 取 0–100 的百分比并按点位 `EURange` 计算。
    #[serde(default)]
    pub deadband_type: SubscriptionDeadbandType,
}

fn default_publishing_interval_ms() -> u64 {
    500
}

fn default_queue_size() -> u32 {
    1
}

fn default_discard_oldest() -> bool {
    true
}

fn default_lifetime_count() -> u32 {
    10_000
}

fn default_max_keep_alive_count() -> u32 {
    10
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MqttConfig {
    pub broker: String,
    pub port: u16,
    pub client_id: String,
    pub keep_alive_secs: u64,
    pub topic_prefix: String,
    pub qos: u8,
    pub retain: bool,
    /// 上行合并间隔（毫秒）；缺省 200ms。同一间隔内每个点位只发最新值。
    #[serde(default)]
    pub flush_interval_ms: Option<u64>,
    /// CONNECT 用户名；不配则匿名连接。
    #[serde(default)]
    pub username: Option<String>,
    /// CONNECT 密码；必须与 `username` 同时出现。
    #[serde(default)]
    pub password: Option<String>,
    /// TLS 配置；缺省明文 TCP。
    #[serde(default)]
    pub tls: Option<MqttTlsConfig>,
}

/// MQTT over TLS。只填 `ca_file` 表示单向认证（校验 broker），
/// 再填客户端证书/私钥即双向认证。
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MqttTlsConfig {
    /// CA 证书（PEM）；缺省用系统根证书。
    #[serde(default)]
    pub ca_file: Option<String>,
    /// 客户端证书（PEM，可含链）。
    #[serde(default)]
    pub client_cert_file: Option<String>,
    /// 客户端私钥（PEM，PKCS#8 或 RSA）。
    #[serde(default)]
    pub client_key_file: Option<String>,
    /// 跳过 broker 证书校验；仅调试/自签环境，缺省 false。
    #[serde(default)]
    pub insecure_skip_verify: bool,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ModbusConfig {
    /// Server 角色：监听地址；Client 角色：从站地址（`host:port`）。
    pub bind: String,
    pub unit_id: u8,
    /// 轮询周期（毫秒）；缺省 200ms。
    #[serde(default)]
    pub poll_interval_ms: Option<u64>,
    /// 单次请求超时（毫秒）；缺省 1000ms。
    #[serde(default)]
    pub timeout_ms: Option<u64>,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn opcua_config(endpoint: &str) -> OpcuaConfig {
        OpcuaConfig {
            endpoint: endpoint.into(),
            application_uri: "urn:test".into(),
            namespace_uris: vec!["urn:test:ns".into()],
            namespace_aliases: Default::default(),
            security_policy: "None".into(),
            security_mode: "None".into(),
            subscription: None,
            reliability: None,
            security: None,
            discovery: None,
            events: None,
            lds_server: None,
            mapping_cache_path: None,
        }
    }

    fn connection(id: &str, role: OpcuaRole, enabled: bool) -> ConnectionConfig {
        ConnectionConfig::Opcua {
            id: id.into(),
            role,
            enabled,
            group: None,
            opcua: opcua_config("opc.tcp://127.0.0.1:4840"),
        }
    }

    fn opcua_app(namespace: &str, aliases: &str) -> String {
        format!(
            r#"[application]
name = "test"
config_version = 1

[[connections]]
id = "opcua-main"
protocol = "opcua"
role = "server"
enabled = true

[connections.opcua]
endpoint = "opc.tcp://127.0.0.1:4840"
application_uri = "urn:test:server"
{namespace}
{aliases}
security_policy = "None"
security_mode = "None"
"#
        )
    }

    #[test]
    fn legacy_namespace_uri_is_one_element_array() {
        let app: AppConfig =
            toml::from_str(&opcua_app(r#"namespace_uri = "urn:dtsp:opcua:lab""#, ""))
                .expect("旧 namespace_uri 应可解析");
        let (_, opcua) = app
            .enabled_opcua_connections(OpcuaRole::Server)
            .next()
            .unwrap();

        assert_eq!(opcua.namespace_uris, vec!["urn:dtsp:opcua:lab"]);
        assert_eq!(opcua.primary_namespace(), "urn:dtsp:opcua:lab");
        assert!(opcua.namespace_aliases.is_empty());
    }

    #[test]
    fn mapping_cache_path_parses_and_defaults_none() {
        let app: AppConfig = toml::from_str(&opcua_app(
            r#"namespace_uri = "urn:dtsp:opcua:lab""#,
            r#"mapping_cache_path = "/tmp/opcua_mapping.json""#,
        ))
        .expect("mapping_cache_path 应可解析");
        let (_, opcua) = app
            .enabled_opcua_connections(OpcuaRole::Server)
            .next()
            .unwrap();
        assert_eq!(
            opcua.mapping_cache_path.as_deref(),
            Some("/tmp/opcua_mapping.json")
        );

        let app: AppConfig =
            toml::from_str(&opcua_app(r#"namespace_uri = "urn:dtsp:opcua:lab""#, "")).unwrap();
        let (_, opcua) = app
            .enabled_opcua_connections(OpcuaRole::Server)
            .next()
            .unwrap();
        assert!(opcua.mapping_cache_path.is_none());
    }

    #[test]
    fn namespace_uris_and_aliases_parse() {
        let app: AppConfig = toml::from_str(&opcua_app(
            r#"namespace_uris = ["urn:dtsp:opcua:lab", "urn:dtsp:opcua:process"]
namespace_aliases = { "urn:dtsp:opcua:process" = "proc" }"#,
            "",
        ))
        .expect("namespace_uris 应可解析");
        let (_, opcua) = app
            .enabled_opcua_connections(OpcuaRole::Server)
            .next()
            .unwrap();

        assert_eq!(opcua.primary_namespace(), "urn:dtsp:opcua:lab");
        assert_eq!(opcua.namespace_alias("urn:dtsp:opcua:lab"), "lab");
        assert_eq!(opcua.namespace_alias("urn:dtsp:opcua:process"), "proc");
    }

    #[test]
    fn namespace_uri_and_namespace_uris_are_mutually_exclusive() {
        let error = toml::from_str::<AppConfig>(&opcua_app(
            "namespace_uri = \"urn:one\"\nnamespace_uris = [\"urn:two\"]",
            "",
        ))
        .expect_err("同时配置应失败");

        assert!(error.to_string().contains("互斥"), "{error}");
    }

    #[test]
    fn enabled_opcua_connections_filters_role_and_enabled() {
        let app = AppConfig {
            application: ApplicationConfig {
                name: "test".into(),
                config_version: 1,
            },
            connections: vec![
                connection("client-a", OpcuaRole::Client, true),
                connection("client-disabled", OpcuaRole::Client, false),
                connection("server", OpcuaRole::Server, true),
                connection("client-b", OpcuaRole::Client, true),
            ],
        };

        let ids: Vec<_> = app
            .enabled_opcua_connections(OpcuaRole::Client)
            .map(|(id, _)| id)
            .collect();
        assert_eq!(ids, ["client-a", "client-b"]);
        assert_eq!(
            app.enabled_opcua(OpcuaRole::Client)
                .map(|c| c.endpoint.as_str()),
            Some("opc.tcp://127.0.0.1:4840")
        );
        assert!(app.enabled_opcua_connections(OpcuaRole::Server).count() == 1);
        assert!(
            app.enabled_opcua_by_id(OpcuaRole::Client, "client-a")
                .is_some()
        );
        assert!(
            app.enabled_opcua_by_id(OpcuaRole::Client, "client-disabled")
                .is_none()
        );
        assert!(
            app.enabled_opcua_by_id(OpcuaRole::Client, "missing")
                .is_none()
        );
    }

    #[test]
    fn cidr_hosts_expands_slash24() {
        let hosts = cidr_hosts("192.168.1.0/24").expect("合法网段");
        assert_eq!(hosts.len(), 254);
        assert_eq!(hosts.first().copied(), Some("192.168.1.1".parse().unwrap()));
        assert_eq!(
            hosts.last().copied(),
            Some("192.168.1.254".parse().unwrap())
        );
    }

    #[test]
    fn cidr_hosts_supports_single_host() {
        let hosts = cidr_hosts("127.0.0.1/32").expect("单地址网段");
        assert_eq!(
            hosts,
            vec!["127.0.0.1".parse::<std::net::Ipv4Addr>().unwrap()]
        );
    }

    #[test]
    fn cidr_hosts_rejects_bad_input() {
        assert!(cidr_hosts("192.168.1.0").is_err());
        assert!(cidr_hosts("192.168.1.0/8").is_err());
        assert!(cidr_hosts("not-an-ip/24").is_err());
        assert!(cidr_hosts("192.168.1.0/abc").is_err());
    }

    #[test]
    fn scan_config_defaults_are_applied() {
        let scan = DiscoveryScanConfig::default();
        assert_eq!(scan.ports(), vec![4840, 4841]);
        assert_eq!(scan.concurrency(), 64);
        assert_eq!(scan.timeout().as_millis(), 300);

        let tuned = DiscoveryScanConfig {
            ports: Some(vec![4840]),
            concurrency: Some(1000),
            timeout_ms: Some(0),
            ..DiscoveryScanConfig::default()
        };
        assert_eq!(tuned.concurrency(), 256, "并发上限钳到 256");
        assert_eq!(tuned.timeout().as_millis(), 1, "0ms 至少 1ms");
    }
    #[test]
    fn connection_group_is_looked_up_by_id() {
        let app = AppConfig {
            application: ApplicationConfig {
                name: "test".into(),
                config_version: 1,
            },
            connections: vec![
                ConnectionConfig::Opcua {
                    id: "cli-a".into(),
                    role: OpcuaRole::Client,
                    enabled: true,
                    group: Some("车间A".into()),
                    opcua: opcua_config("opc.tcp://127.0.0.1:4840"),
                },
                ConnectionConfig::Opcua {
                    id: "cli-b".into(),
                    role: OpcuaRole::Client,
                    enabled: true,
                    group: None,
                    opcua: opcua_config("opc.tcp://127.0.0.1:4841"),
                },
            ],
        };

        assert_eq!(app.connection_group("cli-a"), Some("车间A"));
        assert_eq!(app.connection_group("cli-b"), None);
        assert_eq!(app.connection_group("missing"), None);
    }
    #[test]
    fn mdns_service_type_is_normalized() {
        let default = MdnsConfig {
            enabled: true,
            ..MdnsConfig::default()
        };
        assert_eq!(default.service_type(), "_opcua-tcp._tcp.local.");

        let without_dot = MdnsConfig {
            enabled: true,
            service_type: Some("_opcua-tcp._tcp.local".into()),
            ..MdnsConfig::default()
        };
        assert_eq!(without_dot.service_type(), "_opcua-tcp._tcp.local.");

        let custom = MdnsConfig {
            enabled: true,
            service_type: Some(" _myua._tcp.example. ".into()),
            ..MdnsConfig::default()
        };
        assert_eq!(custom.service_type(), "_myua._tcp.example.");
    }

    #[test]
    fn mdns_timeout_is_clamped() {
        let config = MdnsConfig {
            timeout_ms: Some(10),
            ..MdnsConfig::default()
        };
        assert_eq!(config.timeout().as_millis(), 100);

        let config = MdnsConfig {
            timeout_ms: Some(60_000),
            ..MdnsConfig::default()
        };
        assert_eq!(config.timeout().as_millis(), 30_000);
    }
}
