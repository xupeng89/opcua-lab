use crate::model::*;
use crate::points::PointsConfig;
use crate::points::{PointConfig, PointDataType};
use anyhow::{Result, bail};
use std::collections::HashSet;

pub fn validate_config(config: &AppConfig) -> Result<()> {
    if config.application.config_version != 1 {
        bail!("不支持的配置版本");
    }

    if config.application.name.trim().is_empty() {
        bail!("application.name 不能为空");
    }

    let mut ids = HashSet::new();
    let mut server_endpoints = HashSet::new();

    for connection in &config.connections {
        let id = connection.id();

        if id.trim().is_empty() {
            bail!("连接 ID 不能为空");
        }

        if !ids.insert(id) {
            bail!("连接 ID 重复: {id}");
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

                if opcua.application_uri.trim().is_empty() || opcua.namespace_uri.trim().is_empty()
                {
                    bail!("{id}: Application URI 和 Namespace URI 不能为空");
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
            }

            ConnectionConfig::ModbusTcp { modbus_tcp, .. } => {
                if modbus_tcp.bind.trim().is_empty() {
                    bail!("{id}: Modbus TCP bind 不能为空");
                }
            }
        }
    }

    Ok(())
}

pub fn validate_points(config: &PointsConfig) -> Result<()> {
    let mut ids = HashSet::new();
    let mut object_ids = HashSet::new();

    for object in &config.objects {
        if object.id.trim().is_empty() || object.browse_name.trim().is_empty() {
            bail!("Object ID 和 BrowseName 不能为空");
        }

        if !ids.insert(object.id.as_str()) {
            bail!("节点 ID 重复: {}", object.id);
        }

        object_ids.insert(object.id.as_str());
    }

    // 父对象必须已定义，且不能形成环（对象只能挂在对象上，不能挂到点位）。
    for object in &config.objects {
        let Some(parent) = object.parent.as_deref() else {
            continue;
        };

        if parent == object.id {
            bail!("对象 {} 的 parent 不能指向自己", object.id);
        }

        if !object_ids.contains(parent) {
            bail!("对象 {} 引用了不存在的父对象 {}", object.id, parent);
        }

        let mut seen = HashSet::new();
        let mut current = Some(parent);

        while let Some(id) = current {
            if !seen.insert(id) {
                bail!("对象 {} 的 parent 存在循环依赖", object.id);
            }

            current = config
                .objects
                .iter()
                .find(|candidate| candidate.id == id)
                .and_then(|candidate| candidate.parent.as_deref());
        }
    }

    for point in &config.points {
        if point.id.trim().is_empty() || point.browse_name.trim().is_empty() {
            bail!("Point ID 和 BrowseName 不能为空");
        }

        if !ids.insert(point.id.as_str()) {
            bail!("节点 ID 重复: {}", point.id);
        }

        if !object_ids.contains(point.parent.as_str()) {
            bail!("点位 {} 引用了不存在的父对象 {}", point.id, point.parent);
        }

        if let Err(message) = validate_initial_value(point) {
            bail!("{}: {}", point.id, message);
        }

        if let Some(sim) = &point.simulation {
            if point.data_type != PointDataType::Double {
                bail!("{}: Simulation 当前只支持 Double 类型", point.id);
            }
            if sim.enabled {
                if sim.interval_ms == 0 {
                    bail!("{}: 更新周期必须大于 0", point.id);
                }

                if !sim.min.is_finite()
                    || !sim.max.is_finite()
                    || !sim.step.is_finite()
                    || sim.step <= 0.0
                    || sim.min >= sim.max
                {
                    bail!("{}: 模拟参数无效", point.id);
                }

                if let Some(initial) = point
                    .initial_value
                    .as_float()
                    .or_else(|| point.initial_value.as_integer().map(|n| n as f64))
                    && (initial < sim.min || initial > sim.max)
                {
                    bail!("{}: 初始值超出模拟范围", point.id);
                }
            }
        }

        if let Some(limits) = &point.limits {
            if point.data_type != PointDataType::Double {
                bail!("{}: limits 当前只支持 Double 类型", point.id);
            }
            if !limits.min.is_finite() || !limits.max.is_finite() || limits.min > limits.max {
                bail!("{}: limits 参数无效", point.id);
            }
        }
    }

    Ok(())
}

fn validate_initial_value(point: &PointConfig) -> Result<(), String> {
    let value = &point.initial_value;

    match point.data_type {
        PointDataType::Boolean => {
            if value.as_bool().is_none() {
                return Err("Boolean 初始值必须为 true/false".into());
            }
        }

        PointDataType::Int32 => {
            let n = value.as_integer().ok_or("Int32 初始值必须为整数")?;

            i32::try_from(n).map_err(|_| "Int32 初始值超出范围")?;
        }

        PointDataType::Int64 => {
            if value.as_integer().is_none() {
                return Err("Int64 初始值必须为整数".into());
            }
        }

        PointDataType::Double => {
            let n = value
                .as_float()
                .or_else(|| value.as_integer().map(|n| n as f64))
                .ok_or("Double 初始值必须为数字")?;

            if !n.is_finite() {
                return Err("Double 初始值必须是有限数".into());
            }
        }

        PointDataType::String => {
            if value.as_str().is_none() {
                return Err("String 初始值必须为字符串".into());
            }
        }
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(toml: &str) -> PointsConfig {
        toml::from_str(toml).expect("测试 TOML 解析失败")
    }

    fn nested_points(parent_of_line: &str) -> String {
        format!(
            r#"[[objects]]
id = "Plant"
browse_name = "Plant"
display_name = "Plant"

[[objects]]
id = "Line1"
parent = "{parent_of_line}"
browse_name = "Line1"
display_name = "Line 1"

[[points]]
id = "Temperature"
parent = "Line1"
browse_name = "Temperature"
display_name = "温度"
data_type = "double"
initial_value = 25.0
access = "read_only"
"#
        )
    }

    #[test]
    fn nested_objects_are_valid() {
        validate_points(&parse(&nested_points("Plant"))).expect("分层对象应通过校验");
    }

    #[test]
    fn limits_range_is_validated() {
        let valid = format!(
            "{}
[points.limits]
min = 0.0
max = 100.0
",
            nested_points("Plant")
        );
        validate_points(&parse(&valid)).expect("合法 limits 应通过校验");

        let invalid = format!(
            "{}
[points.limits]
min = 100.0
max = 0.0
",
            nested_points("Plant")
        );
        let error = validate_points(&parse(&invalid)).expect_err("min > max 应报错");
        assert!(error.to_string().contains("limits 参数无效"));
    }

    #[test]
    fn non_double_limits_are_rejected() {
        let config = parse(
            r#"[[objects]]
id = "Process"
browse_name = "Process"
display_name = "Process"

[[points]]
id = "PumpRunning"
parent = "Process"
browse_name = "PumpRunning"
display_name = "PumpRunning"
data_type = "boolean"
initial_value = false
access = "read_write"

[points.limits]
min = 0.0
max = 1.0
"#,
        );
        let error = validate_points(&config).expect_err("Boolean 不支持 limits");
        assert!(error.to_string().contains("只支持 Double"));
    }

    #[test]
    fn missing_parent_is_rejected() {
        let error =
            validate_points(&parse(&nested_points("Missing"))).expect_err("父对象不存在时应报错");
        assert!(error.to_string().contains("不存在的父对象"));
    }

    #[test]
    fn parent_cycle_is_rejected() {
        let config = parse(
            r#"[[objects]]
id = "A"
parent = "B"
browse_name = "A"
display_name = "A"

[[objects]]
id = "B"
parent = "A"
browse_name = "B"
display_name = "B"
"#,
        );
        let error = validate_points(&config).expect_err("父子环应报错");
        assert!(error.to_string().contains("循环依赖"));
    }

    #[test]
    fn self_parent_is_rejected() {
        let config = parse(
            r#"[[objects]]
id = "A"
parent = "A"
browse_name = "A"
display_name = "A"
"#,
        );
        let error = validate_points(&config).expect_err("parent 指向自己应报错");
        assert!(error.to_string().contains("不能指向自己"));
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
}
