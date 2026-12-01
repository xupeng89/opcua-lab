//! 角色视图：把 [`AppConfig`] 裁剪成「某一角色的 OPC UA 连接集合」。
//!
//! 协议层（`comm-opcua`）只依赖本结构，运行入口不再接收 `AppConfig`，
//! 因此不会感知 MQTT / Modbus 等其它协议配置的存在，也无法从配置里
//! 推断"这个应用还配了哪些通信角色"。

use std::path::Path;

use anyhow::Result;

use crate::{AppConfig, OpcuaConfig, OpcuaRole, load_config, validate_config};

/// 单个 OPC UA 连接：连接 ID + 该连接的 OPC UA 配置。
#[derive(Debug, Clone)]
pub struct OpcuaConnection {
    pub id: String,
    pub opcua: OpcuaConfig,
}

/// 指定角色、已启用的 OPC UA 连接集合。
///
/// Server 与 Client 共用同一套 [`OpcuaConfig`] 字段（端点、命名空间、安全策略、
/// 订阅与可靠性参数）；角色只决定语义——Server 把 `endpoint` 作为监听地址，
/// Client 把它作为目标地址。
#[derive(Debug, Clone)]
pub struct OpcuaConnections {
    role: OpcuaRole,
    connections: Vec<OpcuaConnection>,
}

impl OpcuaConnections {
    /// 从整份应用配置中裁剪出指定角色的 OPC UA 连接。
    pub fn from_config(app: &AppConfig, role: OpcuaRole) -> Self {
        // 角色视角下无效的配置项不能静默吞掉：Server 启动时就该看到明确提示。
        for warning in crate::validator::config_warnings(app, role) {
            eprintln!("[config] 警告: {warning}");
        }
        Self {
            role,
            connections: app
                .enabled_opcua_connections(role)
                .map(|(id, opcua)| OpcuaConnection {
                    id: id.to_owned(),
                    opcua: opcua.clone(),
                })
                .collect(),
        }
    }

    /// 读取并校验配置文件后裁剪成角色视图；供运行期热重载使用。
    ///
    /// 校验仍是整份配置的校验（例如跨连接重名），但返回值的生命周期
    /// 只携带 OPC UA 部分，`AppConfig` 不会泄漏给协议层。
    pub fn load(path: &Path, role: OpcuaRole) -> Result<Self> {
        let app = load_config(path)?;
        validate_config(&app)?;
        Ok(Self::from_config(&app, role))
    }

    /// 本视图对应的角色。
    pub fn role(&self) -> OpcuaRole {
        self.role
    }

    /// 是否没有任何启用的连接。
    pub fn is_empty(&self) -> bool {
        self.connections.is_empty()
    }

    /// 连接数量。
    pub fn len(&self) -> usize {
        self.connections.len()
    }

    /// 按顺序遍历连接。
    pub fn iter(&self) -> impl Iterator<Item = &OpcuaConnection> {
        self.connections.iter()
    }

    /// 第一个启用的连接（单连接场景使用）。
    pub fn first(&self) -> Option<&OpcuaConnection> {
        self.connections.first()
    }

    /// 按连接 ID 查找。
    pub fn by_id(&self, id: &str) -> Option<&OpcuaConnection> {
        self.connections.iter().find(|item| item.id == id)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{ApplicationConfig, ConnectionConfig, SecurityConfig};

    fn opcua_config(endpoint: &str) -> OpcuaConfig {
        OpcuaConfig {
            endpoint: endpoint.to_owned(),
            application_uri: "urn:test:app".to_owned(),
            namespace_uri: "urn:test:ns".to_owned(),
            security_policy: "none".to_owned(),
            security_mode: "none".to_owned(),
            subscription: None,
            reliability: None,
            security: Some(SecurityConfig::default()),
            discovery: None,
            events: None,
        }
    }

    fn app() -> AppConfig {
        AppConfig {
            application: ApplicationConfig {
                name: "test".to_owned(),
                config_version: 1,
            },
            connections: vec![
                ConnectionConfig::Opcua {
                    id: "srv-a".to_owned(),
                    role: OpcuaRole::Server,
                    enabled: true,
                    group: None,
                    opcua: opcua_config("opc.tcp://0.0.0.0:4840"),
                },
                ConnectionConfig::Opcua {
                    id: "srv-b".to_owned(),
                    role: OpcuaRole::Server,
                    enabled: false,
                    group: None,
                    opcua: opcua_config("opc.tcp://0.0.0.0:4841"),
                },
                ConnectionConfig::Opcua {
                    id: "cli-a".to_owned(),
                    role: OpcuaRole::Client,
                    enabled: true,
                    group: None,
                    opcua: opcua_config("opc.tcp://127.0.0.1:4840"),
                },
            ],
        }
    }

    #[test]
    fn keeps_only_enabled_connections_of_role() {
        let servers = OpcuaConnections::from_config(&app(), OpcuaRole::Server);
        assert_eq!(servers.len(), 1, "禁用的连接不应进入视图");
        assert_eq!(servers.first().unwrap().id, "srv-a");
        assert_eq!(servers.role(), OpcuaRole::Server);

        let clients = OpcuaConnections::from_config(&app(), OpcuaRole::Client);
        assert_eq!(clients.len(), 1);
        assert_eq!(
            clients.by_id("cli-a").unwrap().opcua.endpoint,
            "opc.tcp://127.0.0.1:4840"
        );
        assert!(clients.by_id("srv-a").is_none(), "跨角色不应出现");
    }
}
