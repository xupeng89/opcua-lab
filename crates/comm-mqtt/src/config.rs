//! 从应用配置裁剪出 MQTT 连接视图。
//!
//! 与 `comm-config::OpcuaConnections` 同一思路：协议层只拿到自己那份配置，
//! 不会看到 OPC UA / Modbus 的连接。差别在于 MQTT 连接不按角色分桶——
//! 一条 `both` 连接同时做上行与下行，客户端与服务器角色由应用决定。

use anyhow::Result;
use comm_config::{AppConfig, MqttConfig, MqttRole};
use std::path::Path;

/// 一条已启用的 MQTT 连接。
#[derive(Clone, Debug)]
pub struct MqttConnection {
    pub id: String,
    pub role: MqttRole,
    pub config: MqttConfig,
}

impl MqttConnection {
    /// 是否把点位值发布上去。
    pub fn publishes(&self) -> bool {
        matches!(&self.role, MqttRole::Publisher | MqttRole::Both)
    }

    /// 是否订阅下行写入 topic。
    pub fn subscribes(&self) -> bool {
        matches!(&self.role, MqttRole::Subscriber | MqttRole::Both)
    }

    /// 上行节流间隔；缺省 200ms。
    pub fn flush_interval(&self) -> std::time::Duration {
        std::time::Duration::from_millis(self.config.flush_interval_ms.unwrap_or(200))
    }
}

/// 已启用的 MQTT 连接集合。
#[derive(Clone, Debug, Default)]
pub struct MqttConnections {
    connections: Vec<MqttConnection>,
}

impl MqttConnections {
    pub fn from_config(app: &AppConfig) -> Self {
        Self {
            connections: app
                .connections
                .iter()
                .filter_map(|connection| match connection {
                    comm_config::ConnectionConfig::Mqtt {
                        id,
                        role,
                        enabled: true,
                        mqtt,
                        ..
                    } => Some(MqttConnection {
                        id: id.clone(),
                        role: role.clone(),
                        config: mqtt.clone(),
                    }),
                    _ => None,
                })
                .collect(),
        }
    }

    /// 读取并校验配置文件后裁剪成 MQTT 视图。
    pub fn load(path: &Path) -> Result<Self> {
        let app = comm_config::load_config(path)?;
        comm_config::validate_config(&app)?;
        Ok(Self::from_config(&app))
    }

    pub fn iter(&self) -> impl Iterator<Item = &MqttConnection> {
        self.connections.iter()
    }

    pub fn len(&self) -> usize {
        self.connections.len()
    }

    pub fn is_empty(&self) -> bool {
        self.connections.is_empty()
    }

    /// 按连接 ID 查找。
    pub fn get(&self, id: &str) -> Option<&MqttConnection> {
        self.connections
            .iter()
            .find(|connection| connection.id == id)
    }
}

#[cfg(test)]
mod tests {
    use super::MqttConnections;
    use comm_config::{AppConfig, ApplicationConfig, ConnectionConfig, MqttConfig, MqttRole};

    fn app(role: MqttRole, enabled: bool) -> AppConfig {
        AppConfig {
            application: ApplicationConfig {
                name: "test".into(),
                config_version: 1,
            },
            connections: vec![ConnectionConfig::Mqtt {
                id: "edge".into(),
                role,
                enabled,
                group: None,
                mqtt: MqttConfig {
                    broker: "127.0.0.1".into(),
                    port: 1883,
                    client_id: "edge-1".into(),
                    keep_alive_secs: 30,
                    topic_prefix: "dtsp/opcua".into(),
                    qos: 0,
                    retain: false,
                    flush_interval_ms: None,
                    username: None,
                    password: None,
                    tls: None,
                },
            }],
        }
    }

    #[test]
    fn only_enabled_mqtt_connections_are_kept() {
        let connections = MqttConnections::from_config(&app(MqttRole::Both, true));
        assert_eq!(connections.len(), 1);
        let connection = connections.get("edge").expect("应能按 ID 找到");
        assert!(connection.publishes());
        assert!(connection.subscribes());
        assert_eq!(connection.flush_interval().as_millis(), 200);

        let disabled = MqttConnections::from_config(&app(MqttRole::Both, false));
        assert!(disabled.is_empty());
    }

    #[test]
    fn role_decides_direction() {
        let publisher = MqttConnections::from_config(&app(MqttRole::Publisher, true));
        let connection = publisher.get("edge").unwrap();
        assert!(connection.publishes());
        assert!(!connection.subscribes());

        let subscriber = MqttConnections::from_config(&app(MqttRole::Subscriber, true));
        let connection = subscriber.get("edge").unwrap();
        assert!(!connection.publishes());
        assert!(connection.subscribes());
    }
}
