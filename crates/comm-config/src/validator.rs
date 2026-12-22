use crate::model::*;
use anyhow::{Result, bail};
use std::collections::HashSet;

/// 取出该连接上的 mDNS 配置；非 OPC UA 连接没有发现配置。
fn connection_mdns(connection: &ConnectionConfig) -> Option<&MdnsConfig> {
    match connection {
        ConnectionConfig::Opcua { opcua, .. } => opcua
            .discovery
            .as_ref()
            .and_then(|discovery| discovery.mdns.as_ref()),
        _ => None,
    }
}

/// 按角色视角收集「配置了但不会生效」的提示，供启动日志打印。
///
/// 典型场景：server.toml 里给 Client 角色连接开了 `discovery.mdns`——服务端只注册
/// Server 角色连接，这段配置不会产生任何行为，必须显式提示而不是静默忽略。
pub fn config_warnings(config: &AppConfig, role: OpcuaRole) -> Vec<String> {
    if role != OpcuaRole::Server {
        return Vec::new();
    }

    config
        .connections
        .iter()
        .filter_map(|connection| {
            let ConnectionConfig::Opcua { id, role, opcua, .. } = connection else {
                return None;
            };
            if *role != OpcuaRole::Client {
                return None;
            }
            if let Some(mdns) = opcua
                .discovery
                .as_ref()
                .and_then(|discovery| discovery.mdns.as_ref())
                && mdns.enabled
            {
                return Some(format!(
                    "{id}: 该连接是 Client 角色，mDNS 只在客户端浏览时生效；服务端不会注册它（如需广播请改成 server 角色）"
                ));
            }
            let lds = opcua
                .discovery
                .as_ref()
                .and_then(|discovery| discovery.lds.as_ref())?;
            lds.enabled.then(|| {
                format!(
                    "{id}: 该连接是 Client 角色，LDS 注册只对 Server 角色生效；服务端不会注册它（如需注册请改成 server 角色）"
                )
            })
        })
        .collect()
}

/// 校验单个 OPC UA 连接的命名空间声明与别名。
fn validate_opcua_namespaces(id: &str, opcua: &OpcuaConfig) -> Result<()> {
    if opcua.namespace_uris.is_empty() {
        bail!("{id}: namespace_uris 不能为空");
    }

    let mut seen = HashSet::new();
    for uri in &opcua.namespace_uris {
        if uri.trim().is_empty() {
            bail!("{id}: namespace URI 不能为空");
        }
        if uri != uri.trim() {
            bail!("{id}: namespace URI 不能包含首尾空白: {uri:?}");
        }
        if uri.chars().any(char::is_whitespace) {
            bail!("{id}: namespace URI 不能包含空白: {uri:?}");
        }
        if uri.contains('#') {
            bail!("{id}: namespace URI 不能包含 #（发现键分隔符）: {uri}");
        }
        if uri.chars().all(|ch| ch.is_ascii_digit()) {
            bail!("{id}: namespace 必须填 URI，不能是索引: {uri}");
        }
        if !seen.insert(uri.as_str()) {
            bail!("{id}: namespace URI 重复: {uri}");
        }
    }

    for uri in opcua.namespace_aliases.keys() {
        if !seen.contains(uri.as_str()) {
            bail!("{id}: namespace_aliases 引用了未声明的 URI: {uri}");
        }
    }

    // 多命名空间才需要别名前缀；单 ns 仍校验显式别名自身合法性。
    let mut aliases = HashSet::new();
    for uri in &opcua.namespace_uris {
        let alias = opcua.namespace_alias(uri);
        if alias.trim().is_empty() {
            bail!("{id}: namespace 别名不能为空（URI {uri}）");
        }
        if alias.contains('#') {
            bail!("{id}: namespace 别名不能包含 #（URI {uri}）");
        }
        if alias.chars().any(char::is_whitespace) {
            bail!("{id}: namespace 别名不能包含空白（URI {uri}）");
        }
        if opcua.namespace_uris.len() > 1 && !aliases.insert(alias.clone()) {
            bail!("{id}: namespace 别名重复: {alias}");
        }
    }

    Ok(())
}

pub fn validate_config(config: &AppConfig) -> Result<()> {
    if config.application.config_version != 1 {
        bail!("不支持的配置版本");
    }

    if config.application.name.trim().is_empty() {
        bail!("application.name 不能为空");
    }

    let mut ids = HashSet::new();
    let mut server_endpoints = HashSet::new();
    // 一个进程只允许一个内置 LDS；记录已启用的连接 ID，便于在第二个连接处明确报错。
    let mut lds_owner: Option<&str> = None;

    for connection in &config.connections {
        let id = connection.id();

        if id.trim().is_empty() {
            bail!("连接 ID 不能为空");
        }

        if !ids.insert(id) {
            bail!("连接 ID 重复: {id}");
        }

        // mDNS：Server 注册、Client 浏览，同一段配置按角色分别生效。
        if let Some(mdns) = connection_mdns(connection)
            && mdns.enabled
        {
            let service_type = mdns.service_type();
            if service_type.contains(char::is_whitespace) {
                bail!("{id}: mdns.service_type 不能包含空白: {service_type}");
            }
            if !service_type.starts_with('_')
                || !(service_type.contains("._tcp.") || service_type.contains("._udp."))
            {
                bail!(
                    "{id}: mdns.service_type 需要形如 _opcua-tcp._tcp.local.（实际 {service_type}）"
                );
            }
            if let Some(raw) = mdns.timeout_ms
                && !(100..=30_000).contains(&raw)
            {
                bail!("{id}: mdns.timeout_ms 需在 100..=30000 之间（现为 {raw}）");
            }
            if let Some(instance) = mdns.instance.as_deref()
                && instance.trim().chars().count() > 63
            {
                bail!("{id}: mdns.instance 最长 63 个字符（DNS 单标签上限）");
            }
        }

        // LDS：Server 注册、Client 查询，同一段配置按角色分别生效。
        if let ConnectionConfig::Opcua { opcua, .. } = connection
            && let Some(lds) = opcua
                .discovery
                .as_ref()
                .and_then(|discovery| discovery.lds.as_ref())
            && lds.enabled
        {
            let url = lds.url();
            if !url.starts_with("opc.tcp://") || url.contains(char::is_whitespace) {
                bail!("{id}: lds.url 需要形如 opc.tcp://host:4840（实际 {url}）");
            }
            if let Some(raw) = lds.timeout_ms
                && !(100..=30_000).contains(&raw)
            {
                bail!("{id}: lds.timeout_ms 需在 100..=30000 之间（现为 {raw}）");
            }
            if let Some(raw) = lds.register_interval_secs
                && !(5..=3_600).contains(&raw)
            {
                bail!("{id}: lds.register_interval_secs 需在 5..=3600 之间（现为 {raw}）");
            }
        }

        // 设备分组标签：显式配置，仅用于展示/批量操作，不能是空白串。
        if let Some(group) = connection.group() {
            let group = group.trim();
            if group.is_empty() {
                bail!("{id}: connection.group 不能为空白");
            }
            if group.chars().count() > 32 {
                bail!(
                    "{id}: connection.group 最长 32 个字符（现为 {}）",
                    group.chars().count()
                );
            }
        }

        match connection {
            ConnectionConfig::Opcua {
                role,
                enabled,
                opcua,
                ..
            } => {
                if !opcua.endpoint.starts_with("opc.tcp://") {
                    bail!("{id}: OPC UA Endpoint 必须使用 opc.tcp://");
                }

                // 同一个进程内的 Server 不能共用端点；Client 连接不受此限制。
                if *role == OpcuaRole::Server
                    && *enabled
                    && !server_endpoints.insert(opcua.endpoint.trim())
                {
                    bail!("{id}: Server Endpoint 重复: {}", opcua.endpoint.trim());
                }

                if opcua.application_uri.trim().is_empty() {
                    bail!("{id}: Application URI 不能为空");
                }
                validate_opcua_namespaces(id, opcua)?;

                if let Some(lds) = &opcua.lds_server
                    && lds.enabled
                {
                    if *role != OpcuaRole::Server {
                        bail!("{id}: lds_server 只用于 Server 角色");
                    }
                    if let Some(first) = lds_owner {
                        bail!(
                            "{id}: 只支持一个内置 LDS（连接 {first} 已启用 lds_server，不能重复开启）"
                        );
                    }
                    lds_owner = Some(id);
                    if lds.port == Some(0) {
                        bail!("{id}: lds_server.port 不能为 0");
                    }
                    if lds
                        .application_uri
                        .as_deref()
                        .is_some_and(|uri| uri.trim().is_empty())
                    {
                        bail!("{id}: lds_server.application_uri 不能为空字符串");
                    }
                    // open62541 用 SO_REUSEPORT，同端口不报错但两个 Server 抢连接，必须提前拦。
                    let endpoint_port = opcua
                        .endpoint
                        .trim()
                        .rsplit_once(':')
                        .and_then(|(_, port)| port.parse::<u16>().ok())
                        .unwrap_or(4840);
                    if lds.port() == endpoint_port {
                        bail!("{id}: lds_server.port 不能与 endpoint 端口相同（{endpoint_port}）");
                    }
                }

                if let Some(events) = &opcua.events {
                    if *role == OpcuaRole::Server {
                        bail!("{id}: events 只用于 Client 角色");
                    }
                    if events.min_severity > 1000 {
                        bail!(
                            "{id}: events.min_severity 需在 0..=1000 之间（现为 {}）",
                            events.min_severity
                        );
                    }
                    let mut extra_names = HashSet::new();
                    for name in &events.extra_fields {
                        if name.trim().is_empty() {
                            bail!("{id}: events.extra_fields 字段名不能为空");
                        }
                        if !extra_names.insert(name.as_str()) {
                            bail!("{id}: events.extra_fields 字段名重复: {name}");
                        }
                    }
                }

                let policy_supported = matches!(
                    opcua.security_policy.as_str(),
                    "None" | "Basic256Sha256" | "Aes128_Sha256_RsaOaep" | "Aes256_Sha256_RsaPss"
                );
                if !policy_supported {
                    bail!(
                        "{id}: 不支持 SecurityPolicy {}（可用: None / Basic256Sha256 / Aes128_Sha256_RsaOaep / Aes256_Sha256_RsaPss）",
                        opcua.security_policy
                    );
                }

                match (opcua.security_policy.as_str(), opcua.security_mode.as_str()) {
                    ("None", "None") => {}
                    ("None", _) => {
                        bail!("{id}: SecurityPolicy None 必须搭配 SecurityMode None");
                    }
                    (_, "Sign" | "SignAndEncrypt") => {}
                    (_, mode) => {
                        bail!(
                            "{id}: 不支持 SecurityMode {mode}（可用: None / Sign / SignAndEncrypt）"
                        );
                    }
                }

                if let Some(discovery) = &opcua.discovery {
                    // 端点发现是客户端行为：服务端不会去连别人。
                    if *role == OpcuaRole::Server && discovery.enabled {
                        bail!("{id}: 端点发现只用于 Client 角色");
                    }

                    if discovery.timeout_ms == Some(0) {
                        bail!("{id}: discovery.timeout_ms 必须大于 0");
                    }

                    // 覆盖项与配置合并后仍必须是一对合法组合。
                    let policy = discovery
                        .security_policy
                        .as_deref()
                        .unwrap_or(&opcua.security_policy);
                    let mode = discovery
                        .security_mode
                        .as_deref()
                        .unwrap_or(&opcua.security_mode);
                    let policy_supported = matches!(
                        policy,
                        "None"
                            | "Basic256Sha256"
                            | "Aes128_Sha256_RsaOaep"
                            | "Aes256_Sha256_RsaPss"
                    );
                    if !policy_supported {
                        bail!("{id}: discovery 指定的安全策略不受支持: {policy}");
                    }

                    match (policy, mode) {
                        ("None", "None") => {}
                        ("None", other) => {
                            bail!(
                                "{id}: discovery 生效后策略为 None，模式必须为 None（现为 {other}）"
                            );
                        }
                        (_, "Sign" | "SignAndEncrypt") => {}
                        (_, other) => {
                            bail!("{id}: discovery 生效后模式不受支持: {other}");
                        }
                    }

                    if let Some(scan) = &discovery.scan
                        && scan.enabled
                    {
                        // 扫描同样是客户端行为：服务端不去扫别人。
                        if *role == OpcuaRole::Server {
                            bail!("{id}: 局域网扫描只用于 Client 角色");
                        }

                        if scan.ports().contains(&0) {
                            bail!("{id}: discovery.scan.ports 不能包含 0");
                        }

                        if let Some(0) = scan.timeout_ms {
                            bail!("{id}: discovery.scan.timeout_ms 必须大于 0");
                        }

                        let concurrency = scan.concurrency.unwrap_or(64);
                        if !(1..=256).contains(&concurrency) {
                            bail!(
                                "{id}: discovery.scan.concurrency 必须在 1..=256（现为 {concurrency}）"
                            );
                        }

                        if let Some(cidr) = scan.cidr.as_deref() {
                            crate::model::cidr_hosts(cidr)
                                .map_err(|message| anyhow::anyhow!("{id}: {message}"))?;
                        }
                    }
                }
            }

            ConnectionConfig::Mqtt { mqtt, .. } => {
                if mqtt.broker.trim().is_empty() {
                    bail!("{id}: MQTT Broker 不能为空");
                }

                if mqtt.port == 0 {
                    bail!("{id}: MQTT 端口不能为 0");
                }

                if mqtt.qos > 2 {
                    bail!("{id}: MQTT QoS 必须为 0、1 或 2");
                }

                if mqtt.keep_alive_secs == 0 {
                    bail!("{id}: MQTT KeepAlive 必须大于 0");
                }

                if mqtt.client_id.trim().is_empty() {
                    bail!("{id}: MQTT ClientId 不能为空");
                }

                if mqtt.topic_prefix.contains('+') || mqtt.topic_prefix.contains('#') {
                    bail!("{id}: 发布 Topic 前缀不能包含通配符");
                }

                if let Some(raw) = mqtt.flush_interval_ms
                    && !(1..=60_000).contains(&raw)
                {
                    bail!("{id}: MQTT flush_interval_ms 需在 1..=60000 之间（现为 {raw}）");
                }

                if mqtt.password.is_some() && mqtt.username.is_none() {
                    bail!("{id}: MQTT 配置了 password 但缺少 username");
                }

                if let Some(tls) = &mqtt.tls {
                    let cert = tls.client_cert_file.is_some();
                    let key = tls.client_key_file.is_some();
                    if cert != key {
                        bail!("{id}: MQTT TLS client_cert_file 与 client_key_file 必须同时配置");
                    }
                    if let Some(path) = &tls.ca_file
                        && path.trim().is_empty()
                    {
                        bail!("{id}: MQTT TLS ca_file 不能为空字符串");
                    }
                }
            }

            ConnectionConfig::ModbusTcp { modbus_tcp, .. } => {
                if modbus_tcp.bind.trim().is_empty() {
                    bail!("{id}: Modbus TCP bind 不能为空");
                }

                if let Some(raw) = modbus_tcp.poll_interval_ms
                    && !(1..=60_000).contains(&raw)
                {
                    bail!("{id}: Modbus poll_interval_ms 需在 1..=60000 之间（现为 {raw}）");
                }

                if let Some(raw) = modbus_tcp.timeout_ms
                    && !(1..=60_000).contains(&raw)
                {
                    bail!("{id}: Modbus timeout_ms 需在 1..=60000 之间（现为 {raw}）");
                }
            }
        }
    }

    Ok(())
}

/// 校验与端点无关的点位配置：ID 唯一、父对象/引用目标存在、字段形态与业务约束。
///
/// 父子/方法/View 的跨 namespace 一致性依赖端点实际暴露的 URI 子集，
#[cfg(test)]
mod tests {
    use super::*;

    fn mqtt_app_toml(extra: &str) -> String {
        format!(
            r#"[application]
name = "test"
config_version = 1

[[connections]]
id = "edge"
protocol = "mqtt"
role = "both"
enabled = true

[connections.mqtt]
broker = "127.0.0.1"
port = 8883
client_id = "edge-1"
keep_alive_secs = 30
topic_prefix = "dtsp/process"
qos = 1
retain = false
{extra}
"#
        )
    }

    fn validate_mqtt(extra: &str) -> anyhow::Result<()> {
        let app: crate::AppConfig =
            toml::from_str(&mqtt_app_toml(extra)).expect("MQTT 测试 TOML 解析失败");
        validate_config(&app)
    }

    #[test]
    fn mqtt_credentials_and_tls_are_validated() {
        validate_mqtt("username = \"edge\"\npassword = \"secret\"").expect("用户名密码应合法");

        let error = validate_mqtt("password = \"secret\"").expect_err("缺用户名应被拒");
        assert!(error.to_string().contains("缺少 username"), "{error}");

        let cert_only = r#"username = "edge"
[connections.mqtt.tls]
client_cert_file = "/tmp/client.pem"
"#;
        let error = validate_mqtt(cert_only).expect_err("证书缺私钥应被拒");
        assert!(error.to_string().contains("必须同时配置"), "{error}");

        let both = r#"username = "edge"
[connections.mqtt.tls]
ca_file = "/tmp/ca.pem"
client_cert_file = "/tmp/client.pem"
client_key_file = "/tmp/client.key"
"#;
        validate_mqtt(both).expect("CA + 双向证书应合法");
    }

    fn modbus_connection(poll: &str, timeout: &str) -> AppConfig {
        toml::from_str(&format!(
            r#"[application]
name = "test"
config_version = 1

[[connections]]
id = "plc"
protocol = "modbus_tcp"
role = "client"
enabled = true

[connections.modbus_tcp]
bind = "127.0.0.1:502"
unit_id = 1
poll_interval_ms = {poll}
timeout_ms = {timeout}
"#
        ))
        .expect("测试 TOML 解析失败")
    }

    #[test]
    fn modbus_zero_intervals_are_rejected() {
        let error =
            validate_config(&modbus_connection("0", "1000")).expect_err("轮询周期 0 应报错");
        assert!(error.to_string().contains("poll_interval_ms"), "{error}");

        let error = validate_config(&modbus_connection("200", "0")).expect_err("超时 0 应报错");
        assert!(error.to_string().contains("timeout_ms"), "{error}");

        validate_config(&modbus_connection("200", "1000")).expect("合法配置应通过");
    }

    #[test]
    fn duplicate_server_endpoints_are_rejected() {
        let config: AppConfig = toml::from_str(
            r#"[application]
name = "test"
config_version = 1

[[connections]]
id = "server-a"
protocol = "opcua"
role = "server"
enabled = true

[connections.opcua]
endpoint = "opc.tcp://127.0.0.1:4840"
application_uri = "urn:test:a"
namespace_uri = "urn:test:ns"
security_policy = "None"
security_mode = "None"

[[connections]]
id = "server-b"
protocol = "opcua"
role = "server"
enabled = true

[connections.opcua]
endpoint = "opc.tcp://127.0.0.1:4840"
application_uri = "urn:test:b"
namespace_uri = "urn:test:ns"
security_policy = "None"
security_mode = "None"
"#,
        )
        .expect("测试 TOML 解析失败");

        let error = validate_config(&config).expect_err("重复端点应报错");
        assert!(error.to_string().contains("Server Endpoint 重复"));
    }

    fn config_with_events(role: &str, min_severity: u16) -> AppConfig {
        toml::from_str(&format!(
            r#"[application]
name = "test"
config_version = 1

[[connections]]
id = "conn"
protocol = "opcua"
role = "{role}"
enabled = true

[connections.opcua]
endpoint = "opc.tcp://127.0.0.1:4840"
application_uri = "urn:test:a"
namespace_uri = "urn:test:ns"
security_policy = "None"
security_mode = "None"

[connections.opcua.events]
min_severity = {min_severity}
"#
        ))
        .expect("测试 TOML 解析失败")
    }

    #[test]
    fn event_severity_filter_is_client_only_and_bounded() {
        validate_config(&config_with_events("client", 500)).expect("合法 severity 应通过");

        let error = validate_config(&config_with_events("client", 1001))
            .expect_err("severity 超过 1000 应报错");
        assert!(error.to_string().contains("events.min_severity"));

        let error = validate_config(&config_with_events("server", 500))
            .expect_err("Server 不应配置 events");
        assert!(error.to_string().contains("events 只用于 Client"));
    }

    fn config_with_discovery(role: &str, discovery: &str) -> AppConfig {
        toml::from_str(&format!(
            r#"[application]
name = "test"
config_version = 1

[[connections]]
id = "conn"
protocol = "opcua"
role = "{role}"
enabled = true

[connections.opcua]
endpoint = "opc.tcp://127.0.0.1:4840"
application_uri = "urn:test:a"
namespace_uri = "urn:test:ns"
security_policy = "None"
security_mode = "None"

{discovery}
"#
        ))
        .expect("测试 TOML 解析失败")
    }

    #[test]
    fn discovery_rejects_zero_timeout() {
        let error = validate_config(&config_with_discovery(
            "client",
            "[connections.opcua.discovery]\nenabled = true\ntimeout_ms = 0",
        ))
        .expect_err("timeout_ms = 0 应报错");
        assert!(error.to_string().contains("timeout_ms"));
    }

    #[test]
    fn discovery_policy_and_mode_must_stay_consistent() {
        let error = validate_config(&config_with_discovery(
            "client",
            "[connections.opcua.discovery]\nenabled = true\nsecurity_mode = \"SignAndEncrypt\"",
        ))
        .expect_err("None 策略不能配加密模式");
        assert!(error.to_string().contains("模式必须为 None"));

        let error = validate_config(&config_with_discovery(
            "client",
            "[connections.opcua.discovery]\nenabled = true\nsecurity_policy = \"Basic256Sha256\"",
        ))
        .expect_err("加密策略不能沿用 None 模式");
        assert!(error.to_string().contains("模式不受支持"));
    }

    #[test]
    fn discovery_is_client_only() {
        let error = validate_config(&config_with_discovery(
            "server",
            "[connections.opcua.discovery]\nenabled = true",
        ))
        .expect_err("Server 角色不应启用端点发现");
        assert!(error.to_string().contains("只用于 Client"));
    }

    #[test]
    fn valid_discovery_pair_passes() {
        validate_config(&config_with_discovery(
            "client",
            "[connections.opcua.discovery]\nenabled = true\nsecurity_policy = \"Basic256Sha256\"\nsecurity_mode = \"SignAndEncrypt\"",
        ))
        .expect("合法发现配置应通过校验");
    }

    #[test]
    fn lds_server_is_server_only_and_validated() {
        validate_config(&config_with_discovery(
            "server",
            "[connections.opcua.lds_server]\nenabled = true\nport = 4841",
        ))
        .expect("合法 LDS 配置应通过");

        let error = validate_config(&config_with_discovery(
            "client",
            "[connections.opcua.lds_server]\nenabled = true",
        ))
        .expect_err("Client 角色不应启动 LDS");
        assert!(error.to_string().contains("只用于 Server"));

        let error = validate_config(&config_with_discovery(
            "server",
            "[connections.opcua.lds_server]\nenabled = true\nport = 0",
        ))
        .expect_err("显式端口 0 应报错");
        assert!(error.to_string().contains("port 不能为 0"));

        let error = validate_config(&config_with_discovery(
            "server",
            "[connections.opcua.lds_server]\nenabled = true\napplication_uri = \"  \"",
        ))
        .expect_err("空白 URI 应报错");
        assert!(error.to_string().contains("application_uri"));

        let error = validate_config(&config_with_discovery(
            "server",
            "[connections.opcua.lds_server]\nenabled = true\nport = 4840",
        ))
        .expect_err("LDS 端口不能与 endpoint 相同");
        assert!(error.to_string().contains("不能与 endpoint 端口相同"));
    }

    #[test]
    fn only_one_enabled_builtin_lds_is_allowed() {
        let config: AppConfig = toml::from_str(
            r#"[application]
name = "test"
config_version = 1

[[connections]]
id = "srv-a"
protocol = "opcua"
role = "server"
enabled = true

[connections.opcua]
endpoint = "opc.tcp://127.0.0.1:4842"
application_uri = "urn:test:a"
namespace_uri = "urn:test:ns"
security_policy = "None"
security_mode = "None"

[connections.opcua.lds_server]
enabled = true
port = 4841

[[connections]]
id = "srv-b"
protocol = "opcua"
role = "server"
enabled = true

[connections.opcua]
endpoint = "opc.tcp://127.0.0.1:4843"
application_uri = "urn:test:b"
namespace_uri = "urn:test:ns"
security_policy = "None"
security_mode = "None"

[connections.opcua.lds_server]
enabled = true
port = 4844
"#,
        )
        .expect("测试 TOML 解析失败");
        let error = validate_config(&config).expect_err("多个连接开启内置 LDS 应报错");
        let message = error.to_string();
        assert!(message.contains("只支持一个内置 LDS"), "{message}");
        assert!(message.contains("srv-a"), "{message}");
        assert!(message.contains("不能重复开启"), "{message}");
    }

    #[test]
    fn scan_rejects_oversized_cidr_and_bad_numbers() {
        let too_wide = config_with_discovery(
            "client",
            r#"[connections.opcua.discovery]
enabled = true

[connections.opcua.discovery.scan]
enabled = true
cidr = "10.0.0.0/8"
"#,
        );
        let error = validate_config(&too_wide).expect_err("过大网段应报错");
        assert!(error.to_string().contains("20..=32"), "{error}");

        let zero_port = config_with_discovery(
            "client",
            r#"[connections.opcua.discovery.scan]
enabled = true
ports = [0]
"#,
        );
        let error = validate_config(&zero_port).expect_err("端口 0 应报错");
        assert!(error.to_string().contains("不能包含 0"), "{error}");

        let bad_concurrency = config_with_discovery(
            "client",
            r#"[connections.opcua.discovery.scan]
enabled = true
concurrency = 1000
"#,
        );
        let error = validate_config(&bad_concurrency).expect_err("并发超限应报错");
        assert!(error.to_string().contains("1..=256"), "{error}");

        let zero_timeout = config_with_discovery(
            "client",
            r#"[connections.opcua.discovery.scan]
enabled = true
timeout_ms = 0
"#,
        );
        let error = validate_config(&zero_timeout).expect_err("超时 0 应报错");
        assert!(error.to_string().contains("timeout_ms"), "{error}");
    }

    #[test]
    fn scan_is_client_only() {
        let server = config_with_discovery(
            "server",
            r#"[connections.opcua.discovery.scan]
enabled = true
"#,
        );
        let error = validate_config(&server).expect_err("Server 角色不允许扫描");
        assert!(error.to_string().contains("只用于 Client"), "{error}");
    }

    #[test]
    fn valid_scan_config_passes() {
        let client = config_with_discovery(
            "client",
            r#"[connections.opcua.discovery]
enabled = true

[connections.opcua.discovery.scan]
enabled = true
cidr = "192.168.1.0/24"
ports = [4840]
concurrency = 32
timeout_ms = 500
"#,
        );
        validate_config(&client).expect("合法扫描配置应通过校验");
    }

    fn config_with_group(group: &str) -> AppConfig {
        toml::from_str(&format!(
            r#"[application]
name = "test"
config_version = 1

[[connections]]
id = "conn"
protocol = "opcua"
role = "client"
enabled = true
group = "{group}"

[connections.opcua]
endpoint = "opc.tcp://127.0.0.1:4840"
application_uri = "urn:test:a"
namespace_uri = "urn:test:ns"
security_policy = "None"
security_mode = "None"
"#
        ))
        .expect("测试 TOML 解析失败")
    }

    #[test]
    fn group_label_is_optional_and_validated() {
        let config = config_with_group("车间A");
        assert_eq!(config.connections[0].group(), Some("车间A"));
        validate_config(&config).expect("合法分组应通过");

        let blank = config_with_group("   ");
        let error = validate_config(&blank).expect_err("空白分组应报错");
        assert!(error.to_string().contains("group 不能为空白"));

        let too_long = config_with_group(&"组".repeat(33));
        let error = validate_config(&too_long).expect_err("超长分组应报错");
        assert!(error.to_string().contains("最长 32 个字符"));
    }

    fn config_with_mdns(mdns: &str) -> AppConfig {
        config_with_discovery(
            "server",
            &format!("[connections.opcua.discovery.mdns]\n{mdns}"),
        )
    }

    #[test]
    fn mdns_config_is_validated_for_server_and_client() {
        // Server 注册也走同一段配置：默认服务类型合法。
        validate_config(&config_with_mdns("enabled = true")).expect("标准 mDNS 配置应通过");
        validate_config(&config_with_mdns(
            "enabled = true\nservice_type = \"_opcua-tcp._tcp.local.\"\ntimeout_ms = 3000",
        ))
        .expect("显式服务类型应通过");

        let error = validate_config(&config_with_mdns(
            "enabled = true\nservice_type = \"opcua-tcp.\"",
        ))
        .expect_err("非 DNS-SD 服务类型应报错");
        assert!(error.to_string().contains("mdns.service_type"));

        let error = validate_config(&config_with_mdns("enabled = true\ntimeout_ms = 50"))
            .expect_err("过短的浏览时长应报错");
        assert!(error.to_string().contains("mdns.timeout_ms"));
    }

    #[test]
    fn client_role_mdns_is_reported_as_server_side_warning() {
        let config = config_with_discovery(
            "client",
            "[connections.opcua.discovery.mdns]\nenabled = true",
        );
        let warnings = config_warnings(&config, OpcuaRole::Server);
        assert_eq!(warnings.len(), 1, "服务端应提示 Client 角色的 mDNS 不生效");
        assert!(warnings[0].contains("Client 角色"));
        assert!(config_warnings(&config, OpcuaRole::Client).is_empty());
    }

    fn app_with_namespaces(namespace: &str, aliases: &str) -> AppConfig {
        toml::from_str(&format!(
            r#"[application]
name = "test"
config_version = 1

[[connections]]
id = "server-a"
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
        ))
        .expect("测试 AppConfig 解析失败")
    }

    #[test]
    fn namespace_uris_reject_empty_and_duplicate_entries() {
        let empty = app_with_namespaces("namespace_uris = [\"\"]", "");
        let error = validate_config(&empty).expect_err("空 URI 应失败");
        assert!(error.to_string().contains("不能为空"), "{error}");

        let duplicate = app_with_namespaces("namespace_uris = [\"urn:a\", \"urn:a\"]", "");
        let error = validate_config(&duplicate).expect_err("重复 URI 应失败");
        assert!(error.to_string().contains("重复"), "{error}");

        let empty_list = app_with_namespaces("namespace_uris = []", "");
        let error = validate_config(&empty_list).expect_err("空数组应失败");
        assert!(error.to_string().contains("不能为空"), "{error}");
    }

    #[test]
    fn namespace_aliases_reject_empty_duplicate_and_hash() {
        let duplicate = app_with_namespaces(
            "namespace_uris = [\"urn:a\", \"urn:b\"]",
            "namespace_aliases = { \"urn:a\" = \"x\", \"urn:b\" = \"x\" }",
        );
        let error = validate_config(&duplicate).expect_err("别名重复应失败");
        assert!(error.to_string().contains("别名重复"), "{error}");

        let hash = app_with_namespaces(
            "namespace_uris = [\"urn:a\", \"urn:b\"]",
            "namespace_aliases = { \"urn:b\" = \"b#ad\" }",
        );
        let error = validate_config(&hash).expect_err("别名含 # 应失败");
        assert!(error.to_string().contains('#'), "{error}");

        let empty = app_with_namespaces(
            "namespace_uris = [\"urn:a\", \"urn:b\"]",
            "namespace_aliases = { \"urn:b\" = \"\" }",
        );
        let error = validate_config(&empty).expect_err("空别名应失败");
        assert!(error.to_string().contains("别名不能为空"), "{error}");
    }
}
