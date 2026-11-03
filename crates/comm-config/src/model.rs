use serde::Deserialize;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AppConfig {
    pub application: ApplicationConfig,
    #[serde(default)]
    pub connections: Vec<ConnectionConfig>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ApplicationConfig {
    pub name: String,
    pub config_version: u32,
}

#[derive(Debug, Deserialize)]
#[serde(tag = "protocol", rename_all = "snake_case")]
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

#[derive(Debug, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OpcuaRole {
    Client,
    Server,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MqttRole {
    Publisher,
    Subscriber,
    Both,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ModbusRole {
    Client,
    Server,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OpcuaConfig {
    pub endpoint: String,
    pub application_uri: String,
    pub namespace_uri: String,
    pub security_policy: String,
    pub security_mode: String,
}

#[derive(Debug, Deserialize)]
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

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ModbusConfig {
    pub bind: String,
    pub unit_id: u8,
}
