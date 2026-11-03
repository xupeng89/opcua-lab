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

    for connection in &config.connections {
        let id = connection.id();

        if id.trim().is_empty() {
            bail!("连接 ID 不能为空");
        }

        if !ids.insert(id) {
            bail!("连接 ID 重复: {id}");
        }

        match connection {
            ConnectionConfig::Opcua { opcua, .. } => {
                if !opcua.endpoint.starts_with("opc.tcp://") {
                    bail!("{id}: OPC UA Endpoint 必须使用 opc.tcp://");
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
