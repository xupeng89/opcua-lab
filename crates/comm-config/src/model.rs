use serde::Deserialize;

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
                } if *configured_role == role => Some((id.as_str(), opcua)),
                _ => None,
            })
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
        opcua: OpcuaConfig,
    },
    Mqtt {
        id: String,
        role: MqttRole,
        enabled: bool,
        mqtt: MqttConfig,
    },
    ModbusTcp {
        id: String,
        role: ModbusRole,
        enabled: bool,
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
#[serde(deny_unknown_fields)]
pub struct OpcuaConfig {
    pub endpoint: String,
    pub application_uri: String,
    pub namespace_uri: String,
    pub security_policy: String,
    pub security_mode: String,
    /// 订阅/采样参数；缺省时使用 UA 默认值（500ms 发布、队列 1、丢弃最旧）。
    #[serde(default)]
    pub subscription: Option<SubscriptionConfig>,
    /// 连接与心跳的可靠性参数；缺省时使用内置默认值。
    #[serde(default)]
    pub reliability: Option<ReliabilityConfig>,
    /// 证书与用户认证；缺少该段表示匿名 + 无加密（保持旧配置可用）。
    #[serde(default)]
    pub security: Option<SecurityConfig>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct SecurityConfig {
    /// 本端证书路径（DER/PEM）。启用加密时必填。
    pub certificate: Option<String>,
    /// 本端私钥路径（DER/PEM）。启用加密时必填。
    pub private_key: Option<String>,
    /// 信任证书目录（DER）：客户端用于校验服务端证书链，服务端用于校验客户端证书链。
    pub trust_list: Option<String>,
    /// 服务端使用的证书吊销列表目录（DER CRL）；配置后未覆盖的签发者会被拒绝。
    pub crl_list: Option<String>,
    /// 跳过证书校验（仅实验环境）。
    pub accept_all: bool,
    /// 用户名；与 password 同时配置才启用，角色固定为 admin（全部权限）。
    pub username: Option<String>,
    pub password: Option<String>,
    /// 多用户与角色；服务端按 role 与点位 read_roles/write_roles 做节点级授权。
    /// 配置该项时不能再同时配置 username/password。
    #[serde(default)]
    pub users: Vec<UserConfig>,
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
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ModbusConfig {
    pub bind: String,
    pub unit_id: u8,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn opcua_config(endpoint: &str) -> OpcuaConfig {
        OpcuaConfig {
            endpoint: endpoint.into(),
            application_uri: "urn:test".into(),
            namespace_uri: "urn:test:ns".into(),
            security_policy: "None".into(),
            security_mode: "None".into(),
            subscription: None,
            reliability: None,
            security: None,
        }
    }

    fn connection(id: &str, role: OpcuaRole, enabled: bool) -> ConnectionConfig {
        ConnectionConfig::Opcua {
            id: id.into(),
            role,
            enabled,
            opcua: opcua_config("opc.tcp://127.0.0.1:4840"),
        }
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
}
