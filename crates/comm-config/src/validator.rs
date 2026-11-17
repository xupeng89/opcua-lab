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

                if let Some(initial) = point.initial_value.as_ref().and_then(|value| {
                    value
                        .as_float()
                        .or_else(|| value.as_integer().map(|n| n as f64))
                }) && (initial < sim.min || initial > sim.max)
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
    if point.data_type == PointDataType::Struct {
        return Err("结构体点位请通过 load_points 加载（需要展开为对象与子点位）".into());
    }

    let value = point.initial_value.as_ref().ok_or("缺少 initial_value")?;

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

        PointDataType::DoubleArray => {
            let items = value.as_array().ok_or("DoubleArray 初始值必须是数组")?;
            if items.is_empty() {
                return Err("DoubleArray 初始值不能为空数组".into());
            }
            for item in items {
                let n = item
                    .as_float()
                    .or_else(|| item.as_integer().map(|n| n as f64))
                    .ok_or("DoubleArray 元素必须是数字")?;
                if !n.is_finite() {
                    return Err("DoubleArray 元素不能是 NaN/Infinity".into());
                }
            }
        }

        PointDataType::Int32Array => {
            let items = value.as_array().ok_or("Int32Array 初始值必须是数组")?;
            if items.is_empty() {
                return Err("Int32Array 初始值不能为空数组".into());
            }
            for item in items {
                let n = item.as_integer().ok_or("Int32Array 元素必须是整数")?;
                i32::try_from(n).map_err(|_| "Int32Array 元素超出 Int32 范围")?;
            }
        }

        PointDataType::Struct => unreachable!("结构体在上方已拦截"),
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
    fn array_initial_values_are_validated() {
        let valid = format!(
            "{}{}",
            nested_points("Plant"),
            r#"
[[points]]
id = "Trend"
parent = "Line1"
browse_name = "Trend"
display_name = "趋势"
data_type = "double_array"
initial_value = [1.0, 2, 3.5]
access = "read_only"

[[points]]
id = "Counters"
parent = "Line1"
browse_name = "Counters"
display_name = "计数"
data_type = "int32_array"
initial_value = [1, 2, 3]
access = "read_only"
"#
        );
        validate_points(&parse(&valid)).expect("数组初始值应通过校验");

        let empty = format!(
            "{}{}",
            nested_points("Plant"),
            r#"
[[points]]
id = "Trend"
parent = "Line1"
browse_name = "Trend"
display_name = "趋势"
data_type = "double_array"
initial_value = []
access = "read_only"
"#
        );
        let error = validate_points(&parse(&empty)).expect_err("空数组应报错");
        assert!(error.to_string().contains("不能为空数组"), "{error}");

        let wrong_type = format!(
            "{}{}",
            nested_points("Plant"),
            r#"
[[points]]
id = "Counters"
parent = "Line1"
browse_name = "Counters"
display_name = "计数"
data_type = "int32_array"
initial_value = [1.5]
access = "read_only"
"#
        );
        let error = validate_points(&parse(&wrong_type)).expect_err("非整数元素应报错");
        assert!(error.to_string().contains("必须是整数"), "{error}");
    }

    #[test]
    fn scalar_point_requires_initial_value() {
        let missing = format!(
            "{}{}",
            nested_points("Plant"),
            r#"
[[points]]
id = "NoValue"
parent = "Line1"
browse_name = "NoValue"
display_name = "无初值"
data_type = "double"
access = "read_only"
"#
        );
        let error = validate_points(&parse(&missing)).expect_err("缺少初始值应报错");
        assert!(error.to_string().contains("缺少 initial_value"), "{error}");
    }

    #[test]
    fn struct_points_expand_into_object_and_fields() {
        let config = parse(&format!(
            "{}{}",
            nested_points("Plant"),
            r#"
[[points]]
id = "Motor"
parent = "Line1"
browse_name = "Motor"
display_name = "电机"
data_type = "struct"
access = "read_only"

[[points.struct.fields]]
id = "Speed"
display_name = "转速"
data_type = "double"
initial_value = 1500.0
access = "read_write"

[[points.struct.fields]]
id = "Running"
display_name = "运行"
data_type = "boolean"
initial_value = true
access = "read_only"
"#
        ));
        let expanded = config.expand_structs().expect("结构体应能展开");

        validate_points(&expanded).expect("展开后的配置应通过校验");

        assert!(
            expanded.objects.iter().any(|object| object.id == "Motor"),
            "结构体应生成同名对象"
        );
        assert!(
            !expanded
                .points
                .iter()
                .any(|point| point.data_type == PointDataType::Struct),
            "展开后不应残留结构体点位"
        );

        let speed = expanded
            .points
            .iter()
            .find(|point| point.id == "Motor.Speed")
            .expect("字段应展开为子点位");
        assert_eq!(speed.parent, "Motor");
        assert_eq!(speed.data_type, PointDataType::Double);
        assert_eq!(speed.display_name, "转速");
    }

    #[test]
    fn struct_requires_fields_and_respects_field_rules() {
        let no_fields = parse(&format!(
            "{}{}",
            nested_points("Plant"),
            r#"
[[points]]
id = "Motor"
parent = "Line1"
browse_name = "Motor"
display_name = "电机"
data_type = "struct"
access = "read_only"
"#
        ));
        let error = no_fields.expand_structs().expect_err("缺少 fields 应报错");
        assert!(error.contains("结构体"), "{error}");

        let nested = parse(&format!(
            "{}{}",
            nested_points("Plant"),
            r#"
[[points]]
id = "Motor"
parent = "Line1"
browse_name = "Motor"
display_name = "电机"
data_type = "struct"
access = "read_only"

[[points.struct.fields]]
id = "Inner"
data_type = "struct"
initial_value = 0
access = "read_only"
"#
        ));
        let error = nested.expand_structs().expect_err("嵌套结构体应报错");
        assert!(error.contains("不支持嵌套"), "{error}");

        let with_value = parse(&format!(
            "{}{}",
            nested_points("Plant"),
            r#"
[[points]]
id = "Motor"
parent = "Line1"
browse_name = "Motor"
display_name = "电机"
data_type = "struct"
initial_value = 0
access = "read_only"

[[points.struct.fields]]
id = "Speed"
data_type = "double"
initial_value = 0.0
access = "read_only"
"#
        ));
        let error = with_value
            .expand_structs()
            .expect_err("结构体自带 initial_value 应报错");
        assert!(error.contains("initial_value"), "{error}");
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
}
