//! 运行时在线增删点位（增量热更新）的进程级回归：
//! 会话与订阅保持、增删点位与元数据更新生效、不兼容变更被拒绝且不重启 Server。

mod common;

use anyhow::{Context, Result};
use comm_opcua::client::{
    EventOptions, EventSession, MAX_BROWSE_DEPTH, StructFieldKind, StructSchema,
    SubscriptionOptions, SubscriptionSession, browse_tree, read_data_type, read_enum_values,
    read_point_metadata, read_raw_history, read_typed_value, read_typed_value_with_schema,
    read_value_rank, resolve_namespace, write_typed_value,
};
use common::{TempConfig, free_port, wait_connectable};
use open62541::ua;
use open62541_sys::{
    UA_NS0ID_AGGREGATES, UA_NS0ID_ANALOGITEMTYPE, UA_NS0ID_AUDITEVENTTYPE, UA_NS0ID_BOOLEAN,
    UA_NS0ID_DOUBLE, UA_NS0ID_EUINFORMATION, UA_NS0ID_FOLDERTYPE, UA_NS0ID_HASSUBTYPE,
    UA_NS0ID_HASTYPEDEFINITION, UA_NS0ID_INT32, UA_NS0ID_INT64, UA_NS0ID_STRING,
};
use std::{
    io::{BufRead, BufReader},
    path::Path,
    process::{Child, Command, Stdio},
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use tokio::{sync::mpsc, time::timeout};

const POINTS_INITIAL: &str = r#"[[objects]]
id = "Process"
browse_name = "Process"
display_name = "DTSP Process"

[[points]]
id = "Temperature"
parent = "Process"
browse_name = "Temperature"
display_name = "Temperature"
description = "old description"
data_type = "double"
initial_value = 25.0
access = "read_write"
limits = { min = 0.0, max = 100.0 }

[[points]]
id = "Valve"
parent = "Process"
browse_name = "Valve"
display_name = "Valve"
data_type = "double"
initial_value = 50.0
access = "read_write"
"#;

/// 增量热重载：删除 Valve、新增 Pressure（只读）、更新 Temperature 元数据。
const POINTS_UPDATED: &str = r#"[[objects]]
id = "Process"
browse_name = "Process"
display_name = "DTSP Process"

[[points]]
id = "Temperature"
parent = "Process"
browse_name = "Temperature"
display_name = "温度"
description = "new description"
io_type = "ai"
engineering_unit = "°C"
data_type = "double"
initial_value = 25.0
access = "read_write"
limits = { min = -10.0, max = 120.0 }

[[points]]
id = "Pressure"
parent = "Process"
browse_name = "Pressure"
display_name = "Pressure"
data_type = "double"
initial_value = 30.5
access = "read_only"
"#;

fn spawn_server_capture(cwd: &Path) -> Result<(Child, mpsc::UnboundedReceiver<String>)> {
    let mut child = Command::new(env!("CARGO_BIN_EXE_opcua-server"))
        .current_dir(cwd)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .context("启动 opcua-server 失败")?;
    let stdout = child.stdout.take().context("读取 Server stdout 失败")?;
    let stderr = child.stderr.take().context("读取 Server stderr 失败")?;
    let (tx, rx) = mpsc::unbounded_channel();
    for reader in [
        Box::new(stdout) as Box<dyn std::io::Read + Send>,
        Box::new(stderr),
    ] {
        let tx = tx.clone();
        std::thread::spawn(move || {
            for line in BufReader::new(reader).lines() {
                let Ok(line) = line else { break };
                if tx.send(line).is_err() {
                    break;
                }
            }
        });
    }
    Ok((child, rx))
}

async fn read_historizing(client: &open62541::AsyncClient, node: &ua::NodeId) -> Result<bool> {
    let attr = client
        .read_attribute(node, ua::AttributeId::HISTORIZING_T)
        .await?;
    Ok(attr
        .value()
        .and_then(|variant| variant.to_scalar::<ua::Boolean>())
        .map(|value| value.value())
        .unwrap_or(false))
}

async fn wait_for_line(
    logs: &mut mpsc::UnboundedReceiver<String>,
    tag: &str,
    expected: &str,
) -> Result<String> {
    let mut seen = Vec::new();
    let result = timeout(Duration::from_secs(10), async {
        while let Some(line) = logs.recv().await {
            seen.push(line.clone());
            if line.contains(tag) && line.contains(expected) {
                return Ok(line);
            }
        }
        anyhow::bail!("日志通道提前关闭")
    })
    .await;
    match result {
        Ok(Ok(line)) => Ok(line),
        Ok(Err(error)) => {
            anyhow::bail!("{error}; 已见日志: {}", seen.join(" | "))
        }
        Err(_) => anyhow::bail!(
            "等待日志 {tag}/{expected} 超时; 已见日志: {}",
            seen.join(" | ")
        ),
    }
}

/// View 配置增量热重载：新增/修改/删除 View 不重建 Server，目标点位节点不受影响。
#[tokio::test]
async fn views_change_hot_reloads_incrementally() -> Result<()> {
    let port = free_port()?;
    let endpoint = format!("opc.tcp://127.0.0.1:{port}");
    let base = format!(
        r#"{POINTS_INITIAL}

[[views]]
id = "DataAccess"
display_name = "Data Access"
description = "温度"
nodes = ["Temperature"]
"#
    );
    let updated = format!(
        r#"{POINTS_INITIAL}

[[views]]
id = "DataAccess"
display_name = "Data Access"
description = "温度与阀门"
nodes = ["Temperature", "Valve"]

[[views]]
id = "ValveOnly"
display_name = "Valve Only"
nodes = ["Valve"]
"#
    );
    let config = TempConfig::write(port, &common::server_toml(port), &base)?;
    let points_file = config.dir().join("config").join("points.toml");
    let (mut server, mut logs) = spawn_server_capture(config.dir())?;

    let client = wait_connectable(&endpoint).await?;
    let ns = resolve_namespace(&client, "urn:dtsp:opcua:lab").await?;
    let temperature = ua::NodeId::string(ns, "Temperature");
    let valve = ua::NodeId::string(ns, "Valve");

    let find_view = |tree: &[comm_opcua::client::BrowseNode], id: &str| {
        tree.iter()
            .find(|node| node.browse_name.ends_with(id))
            .cloned()
    };
    let views = browse_tree(&client, ua::NodeId::ns0(87), ns, MAX_BROWSE_DEPTH).await?;
    let view = find_view(&views, "DataAccess").context("初始 DataAccess View 应存在")?;
    assert_eq!(view.children.len(), 1);

    // 修改 + 新增 View：同一会话直接浏览新结构。
    std::fs::write(&points_file, &updated)?;
    let applied = wait_for_line(&mut logs, "[ConfigReload]", "点位配置已增量应用").await?;
    assert!(applied.contains("会话与订阅保持"), "{applied}");

    let views = browse_tree(&client, ua::NodeId::ns0(87), ns, MAX_BROWSE_DEPTH).await?;
    let view = find_view(&views, "DataAccess").context("修改后 DataAccess View 应存在")?;
    assert_eq!(
        view.children.len(),
        2,
        "DataAccess 应引用 Temperature 与 Valve"
    );
    let v2 = find_view(&views, "ValveOnly").context("新增 ValveOnly View 应存在")?;
    assert_eq!(v2.children.len(), 1);
    // 删除旧 View 节点时不能误删目标点位。
    assert_eq!(read_typed_value(&client, &temperature).await?, "25.000");
    assert_eq!(read_typed_value(&client, &valve).await?, "50.000");

    // 删除全部 View：View 节点消失，点位仍可读。
    std::fs::write(&points_file, POINTS_INITIAL)?;
    wait_for_line(&mut logs, "[ConfigReload]", "点位配置已增量应用").await?;
    let views = browse_tree(&client, ua::NodeId::ns0(87), ns, MAX_BROWSE_DEPTH).await?;
    assert!(
        find_view(&views, "DataAccess").is_none(),
        "删除后的 View 不应还在"
    );
    assert!(find_view(&views, "ValveOnly").is_none());
    assert_eq!(read_typed_value(&client, &temperature).await?, "25.000");

    let _ = server.kill();
    let _ = server.wait();
    Ok(())
}

/// 已有点位/对象更换为带成员的自定义类型时，在线移除旧成员并实例化新成员。
#[tokio::test]
async fn member_type_definition_change_hot_reloads_incrementally() -> Result<()> {
    let port = free_port()?;
    let endpoint = format!("opc.tcp://127.0.0.1:{port}");
    let initial = r#"[[objects]]
id = "Process"
browse_name = "Process"
display_name = "DTSP Process"

[[enums]]
id = "ProcessMode"
browse_name = "ProcessMode"
display_name = "过程模式"
variants = [
  { name = "Idle", value = 0 },
  { name = "Run", value = 1 },
]

[[object_types]]
id = "TankType"
display_name = "储罐类型"
members = [
  { browse_name = "Setpoint", display_name = "设定值", data_type = "double", access = "read_write" },
  { browse_name = "AlarmThreshold", display_name = "报警阈值", data_type = "double", property = true, engineering_unit = "°C", engineering_unit_id = 4408652 },
]

[[objects]]
id = "Tank1"
parent = "Process"
browse_name = "Tank1"
display_name = "1 号罐"
type_definition = "TankType"

[[variable_types]]
id = "TemperatureType"
display_name = "温度类型"
data_type = "double"
members = [
  { browse_name = "AlarmLevel", display_name = "报警等级", data_type = "int32", property = true },
]

[[points]]
id = "Temperature"
parent = "Process"
browse_name = "Temperature"
display_name = "温度"
data_type = "double"
initial_value = 25.0
access = "read_only"
type_definition = "TemperatureType"
"#;
    let switched = format!(
        r#"{initial}

[[object_types]]
id = "TankType2"
display_name = "储罐类型 2"
members = [
  {{ browse_name = "Flow", display_name = "流量", data_type = "double", initial_value = 7.5 }},
  {{ browse_name = "Mode", display_name = "模式", data_type = "enum", enum_type = "ProcessMode", initial_value = "Run" }},
]

[[variable_types]]
id = "TemperatureType2"
display_name = "温度类型 2"
data_type = "double"
members = [
  {{ browse_name = "Quality", display_name = "质量", data_type = "string", property = true }},
]
"#
    )
    .replace(
        "type_definition = \"TankType\"",
        "type_definition = \"TankType2\"",
    )
    .replace(
        "type_definition = \"TemperatureType\"",
        "type_definition = \"TemperatureType2\"",
    );
    let config = TempConfig::write(port, &common::server_toml(port), initial)?;
    let points_file = config.dir().join("config").join("points.toml");
    let (mut server, mut logs) = spawn_server_capture(config.dir())?;

    let client = wait_connectable(&endpoint).await?;
    let ns = resolve_namespace(&client, "urn:dtsp:opcua:lab").await?;
    let tank = ua::NodeId::string(ns, "Tank1");
    let temperature = ua::NodeId::string(ns, "Temperature");
    let mut tank_children = child_names(&client, &tank).await?;
    tank_children.sort();
    assert_eq!(
        tank_children,
        vec!["AlarmThreshold".to_owned(), "Setpoint".to_owned()],
        "初始 Tank1 应实例化 TankType 成员"
    );
    let mut point_children = child_names(&client, &temperature).await?;
    point_children.sort();
    assert_eq!(
        point_children,
        vec![
            "AlarmLevel".to_owned(),
            "Description".to_owned(),
            "PointKind".to_owned()
        ],
        "初始 Temperature 应实例化 TemperatureType 成员"
    );

    // 在线更换为新类型：旧成员删除，新类型成员实例化。
    std::fs::write(&points_file, &switched)?;
    let applied = wait_for_line(&mut logs, "[ConfigReload]", "点位配置已增量应用").await?;
    assert!(applied.contains("会话与订阅保持"), "{applied}");
    let mut tank_children = child_names(&client, &tank).await?;
    tank_children.sort();
    assert_eq!(
        tank_children,
        vec!["Flow".to_owned(), "Mode".to_owned()],
        "切换 TankType2 后应只保留 Flow 与枚举成员 Mode"
    );
    {
        let (references, _) = client
            .browse(
                &ua::BrowseDescription::default()
                    .with_node_id(&tank)
                    .with_reference_type_id(&ua::NodeId::ns0(open62541_sys::UA_NS0ID_AGGREGATES))
                    .with_include_subtypes(true),
            )
            .await?;
        let mode = references
            .iter()
            .find(|reference| reference.browse_name().name().as_str() == Some("Mode"))
            .map(|reference| reference.node_id().node_id().clone())
            .expect("Tank1 应同步枚举成员 Mode");
        let flow = references
            .iter()
            .find(|reference| reference.browse_name().name().as_str() == Some("Flow"))
            .map(|reference| reference.node_id().node_id().clone())
            .expect("Tank1 应同步成员 Flow");
        let value = client
            .read_attribute(&mode, ua::AttributeId::DATATYPE_T)
            .await?;
        assert_eq!(
            value
                .value()
                .and_then(|variant| variant.to_scalar::<ua::NodeId>()),
            Some(ua::NodeId::string(ns, "ProcessMode")),
            "增量同步的枚举成员 DataType 应指向配置内枚举节点"
        );
        let flow_value = client.read_value(&flow).await?;
        assert_eq!(
            flow_value
                .value()
                .and_then(|variant| variant.to_scalar::<ua::Double>())
                .map(|value| value.value()),
            Some(7.5),
            "增量同步的成员应写入 initial_value"
        );
        let mode_value = client.read_value(&mode).await?;
        assert_eq!(
            mode_value
                .value()
                .and_then(|variant| variant.to_scalar::<ua::Int32>())
                .map(|value| value.value()),
            Some(1),
            "枚举成员初始值应按枚举值写入实例"
        );
    }
    let mut point_children = child_names(&client, &temperature).await?;
    point_children.sort();
    assert_eq!(
        point_children,
        vec![
            "Description".to_owned(),
            "PointKind".to_owned(),
            "Quality".to_owned()
        ],
        "切换 TemperatureType2 后应只保留 Quality 成员"
    );

    // 同一轮同时移除类型引用与类型定义：先清空成员，再删除不再被引用的类型节点。
    let plain = r#"[[objects]]
id = "Process"
browse_name = "Process"
display_name = "DTSP Process"

[[objects]]
id = "Tank1"
parent = "Process"
browse_name = "Tank1"
display_name = "1 号罐"

[[points]]
id = "Temperature"
parent = "Process"
browse_name = "Temperature"
display_name = "温度"
data_type = "double"
initial_value = 25.0
access = "read_only"
"#;
    std::fs::write(&points_file, plain)?;
    let applied = wait_for_line(&mut logs, "[ConfigReload]", "点位配置已增量应用").await?;
    assert!(applied.contains("会话与订阅保持"), "{applied}");
    assert!(
        child_names(&client, &tank).await?.is_empty(),
        "移除类型定义后 Tank1 不应残留类型成员"
    );
    let mut point_children = child_names(&client, &temperature).await?;
    point_children.sort();
    assert_eq!(
        point_children,
        vec!["Description".to_owned(), "PointKind".to_owned()],
        "移除类型定义后 Temperature 只保留点位固有属性"
    );

    let _ = client.disconnect().await;
    let _ = server.kill();
    let _ = server.wait();
    Ok(())
}

/// 结构类型与引用它的类型成员在同一轮热更新中新增：先注册结构节点，再实例化结构成员。
#[tokio::test]
async fn struct_type_members_hot_reload_incrementally() -> Result<()> {
    let port = free_port()?;
    let endpoint = format!("opc.tcp://127.0.0.1:{port}");
    let initial = format!(
        r#"{POINTS_INITIAL}

[[enums]]
id = "ProcessMode"
display_name = "过程模式"
variants = [
  {{ name = "Idle", value = 0 }},
  {{ name = "Run", value = 1 }},
]

[[object_types]]
id = "TankType"
display_name = "储罐类型"
members = [
  {{ browse_name = "Setpoint", display_name = "设定值", data_type = "double" }},
]

[[objects]]
id = "Tank1"
parent = "Process"
browse_name = "Tank1"
display_name = "1 号罐"
type_definition = "TankType"

[[variable_types]]
id = "TemperatureType"
display_name = "温度类型"
data_type = "double"
members = [
  {{ browse_name = "Offset", display_name = "偏移", data_type = "double" }},
]

[[points]]
id = "TypedTemp"
parent = "Process"
browse_name = "TypedTemp"
display_name = "类型化温度"
data_type = "double"
initial_value = 27.0
access = "read_only"
type_definition = "TemperatureType"
"#
    );
    let reloaded = format!(
        r#"{initial}

[[struct_types]]
id = "PidParam"
display_name = "PID 参数"
fields = [
  {{ name = "Kp", data_type = "double" }},
  {{ name = "Mode", data_type = "enum", enum_type = "ProcessMode" }},
]
"#
    )
    .replace(
        "  { browse_name = \"Setpoint\", display_name = \"设定值\", data_type = \"double\" },",
        "  { browse_name = \"Setpoint\", display_name = \"设定值\", data_type = \"double\" },\n  { browse_name = \"Pid\", display_name = \"PID 参数\", data_type = \"structure\", struct_type = \"PidParam\", initial_value = { Kp = 1.0, Mode = \"Run\" } },",
    )
    .replace(
        "  { browse_name = \"Offset\", display_name = \"偏移\", data_type = \"double\" },",
        "  { browse_name = \"Offset\", display_name = \"偏移\", data_type = \"double\" },\n  { browse_name = \"RunPid\", display_name = \"运行 PID\", data_type = \"structure\", struct_type = \"PidParam\", property = true, initial_value = { Kp = 2.0, Mode = \"Idle\" } },",
    );
    let config = TempConfig::write(port, &common::server_toml(port), &initial)?;
    let points_file = config.dir().join("config").join("points.toml");
    let (mut server, mut logs) = spawn_server_capture(config.dir())?;

    let client = wait_connectable(&endpoint).await?;
    let ns = resolve_namespace(&client, "urn:dtsp:opcua:lab").await?;
    let tank = ua::NodeId::string(ns, "Tank1");
    let typed_temp = ua::NodeId::string(ns, "TypedTemp");
    assert_eq!(
        child_names(&client, &tank).await?,
        vec!["Setpoint".to_owned()],
        "初始 Tank1 只应有 Setpoint 成员"
    );

    std::fs::write(&points_file, &reloaded)?;
    let applied = wait_for_line(&mut logs, "[ConfigReload]", "点位配置已增量应用").await?;
    assert!(applied.contains("会话与订阅保持"), "{applied}");

    let structure_node = ua::NodeId::string(ns, "PidParam");
    let find_child = |names: &[String], wanted: &str| names.iter().any(|name| name == wanted);

    // 对象类型实例：Tank1 同步结构成员 Pid。
    let tank_children = child_names(&client, &tank).await?;
    assert!(
        find_child(&tank_children, "Setpoint") && find_child(&tank_children, "Pid"),
        "Tank1 应同时包含 Setpoint 与 Pid 结构成员: {tank_children:?}"
    );
    let (references, _) = client
        .browse(
            &ua::BrowseDescription::default()
                .with_node_id(&tank)
                .with_reference_type_id(&ua::NodeId::ns0(UA_NS0ID_AGGREGATES))
                .with_include_subtypes(true),
        )
        .await?;
    let pid = references
        .iter()
        .find(|reference| reference.browse_name().name().as_str() == Some("Pid"))
        .map(|reference| reference.node_id().node_id().clone())
        .expect("Tank1 应同步结构成员 Pid");
    assert_eq!(
        read_data_type(&client, &pid).await?,
        structure_node,
        "热更新后结构成员 DataType 应指向新增的结构节点"
    );
    let metadata = read_point_metadata(&client, &pid).await?;
    let schema = metadata
        .struct_schema
        .as_ref()
        .expect("Pid 应带 struct_schema");
    let text = read_typed_value_with_schema(&client, &pid, Some(schema)).await?;
    assert!(text.contains("\"Kp\":1.0"), "{text}");
    assert!(text.contains("\"Mode\":1"), "{text}");

    // 变量类型实例：TypedTemp 同步结构属性 RunPid。
    let point_children = child_names(&client, &typed_temp).await?;
    assert!(
        find_child(&point_children, "Offset") && find_child(&point_children, "RunPid"),
        "TypedTemp 应同时包含 Offset 与 RunPid 结构成员: {point_children:?}"
    );
    let (references, _) = client
        .browse(
            &ua::BrowseDescription::default()
                .with_node_id(&typed_temp)
                .with_reference_type_id(&ua::NodeId::ns0(UA_NS0ID_AGGREGATES))
                .with_include_subtypes(true),
        )
        .await?;
    let run_pid = references
        .iter()
        .find(|reference| reference.browse_name().name().as_str() == Some("RunPid"))
        .map(|reference| reference.node_id().node_id().clone())
        .expect("TypedTemp 应同步结构成员 RunPid");
    assert_eq!(read_data_type(&client, &run_pid).await?, structure_node);
    let metadata = read_point_metadata(&client, &run_pid).await?;
    let schema = metadata
        .struct_schema
        .as_ref()
        .expect("RunPid 应带 struct_schema");
    let text = read_typed_value_with_schema(&client, &run_pid, Some(schema)).await?;
    assert!(text.contains("\"Kp\":2.0"), "{text}");
    assert!(text.contains("\"Mode\":0"), "{text}");

    let _ = client.disconnect().await;
    let _ = server.kill();
    let _ = server.wait();
    Ok(())
}

async fn child_names(client: &open62541::AsyncClient, node_id: &ua::NodeId) -> Result<Vec<String>> {
    let browse = ua::BrowseDescription::default()
        .with_node_id(node_id)
        .with_reference_type_id(&ua::NodeId::ns0(UA_NS0ID_AGGREGATES))
        .with_include_subtypes(true);
    let (references, _) = client.browse(&browse).await?;
    Ok(references
        .iter()
        .filter_map(|reference| reference.browse_name().name().as_str().map(str::to_owned))
        .collect())
}

async fn read_browse_name_text(
    client: &open62541::AsyncClient,
    node_id: &ua::NodeId,
) -> Result<Option<String>> {
    let attr = client
        .read_attribute(node_id, ua::AttributeId::BROWSENAME_T)
        .await?;
    Ok(attr
        .value()
        .and_then(|variant| variant.to_scalar::<ua::QualifiedName>())
        .and_then(|value| value.name().as_str().map(str::to_owned)))
}

async fn type_definition_of(
    client: &open62541::AsyncClient,
    node_id: &ua::NodeId,
) -> Result<Option<ua::NodeId>> {
    let (references, _) = client
        .browse(
            &ua::BrowseDescription::default()
                .with_node_id(node_id)
                .with_reference_type_id(&ua::NodeId::ns0(UA_NS0ID_HASTYPEDEFINITION))
                .with_browse_direction(&ua::BrowseDirection::FORWARD)
                .with_include_subtypes(false),
        )
        .await?;
    Ok(references
        .first()
        .map(|reference| reference.node_id().node_id().clone()))
}

async fn subtype_parents(
    client: &open62541::AsyncClient,
    node_id: &ua::NodeId,
) -> Result<Vec<ua::NodeId>> {
    let (parents, _) = client
        .browse(
            &ua::BrowseDescription::default()
                .with_node_id(node_id)
                .with_reference_type_id(&ua::NodeId::ns0(UA_NS0ID_HASSUBTYPE))
                .with_browse_direction(&ua::BrowseDirection::INVERSE)
                .with_include_subtypes(true),
        )
        .await?;
    Ok(parents
        .iter()
        .map(|reference| reference.node_id().node_id().clone())
        .collect())
}

async fn type_definition_refs(
    client: &open62541::AsyncClient,
    node_id: &ua::NodeId,
) -> Result<Vec<ua::NodeId>> {
    let (references, _) = client
        .browse(
            &ua::BrowseDescription::default()
                .with_node_id(node_id)
                .with_reference_type_id(&ua::NodeId::ns0(UA_NS0ID_HASTYPEDEFINITION))
                .with_browse_direction(&ua::BrowseDirection::FORWARD)
                .with_include_subtypes(false),
        )
        .await?;
    Ok(references
        .iter()
        .map(|reference| reference.node_id().node_id().clone())
        .collect())
}

/// 枚举变体变更：原地替换自定义 UA_DataType 并刷新 EnumValues/EnumStrings，
/// 枚举/引用该枚举的结构点位、已有会话与订阅保持。
#[tokio::test]
async fn enum_variants_change_hot_reloads_incrementally() -> Result<()> {
    tokio::task::LocalSet::new()
        .run_until(Box::pin(
            enum_variants_change_hot_reloads_incrementally_inner(),
        ))
        .await
}

async fn enum_variants_change_hot_reloads_incrementally_inner() -> Result<()> {
    let port = free_port()?;
    let endpoint = format!("opc.tcp://127.0.0.1:{port}");
    let initial = r#"[[objects]]
id = "Process"
browse_name = "Process"
display_name = "DTSP Process"

[[enums]]
id = "Mode"
browse_name = "Mode"
display_name = "模式"
variants = [
  { name = "Idle", value = 0 },
  { name = "Run", value = 1 },
]

[[struct_types]]
id = "RunInfo"
browse_name = "RunInfo"
display_name = "运行信息"
fields = [
  { name = "Kp", data_type = "double" },
  { name = "Mode", data_type = "enum", enum_type = "Mode" },
]

[[points]]
id = "ModePoint"
parent = "Process"
browse_name = "ModePoint"
display_name = "模式点位"
data_type = "enum"
enum_type = "Mode"
initial_value = "Run"
access = "read_write"

[[points]]
id = "RunInfoPoint"
parent = "Process"
browse_name = "RunInfoPoint"
display_name = "运行信息点位"
data_type = "structure"
struct_type = "RunInfo"
initial_value = { Kp = 1.0, Mode = "Run" }
access = "read_write"
"#;
    let expanded = initial.replace(
        r#"  { name = "Idle", value = 0 },
  { name = "Run", value = 1 },"#,
        r#"  { name = "Idle", value = 0 },
  { name = "Run", display_name = "运行中", value = 1 },
  { name = "Fault", value = 2 },"#,
    );
    let sparse = initial
        .replace(
            r#"  { name = "Idle", value = 0 },
  { name = "Run", value = 1 },"#,
            r#"  { name = "Idle", value = 0 },
  { name = "Fault", value = 2 },
  { name = "Paused", value = 5 },"#,
        )
        .replace(r#"initial_value = "Run""#, r#"initial_value = "Fault""#)
        .replace(
            r#"initial_value = { Kp = 1.0, Mode = "Run" }"#,
            r#"initial_value = { Kp = 1.0, Mode = "Fault" }"#,
        );
    assert!(expanded.contains("Fault"), "测试配置替换失败");
    assert!(sparse.contains("Paused"), "测试配置替换失败");

    let config = TempConfig::write(port, &common::server_toml(port), initial)?;
    let points_file = config.dir().join("config").join("points.toml");
    let (mut server, mut logs) = spawn_server_capture(config.dir())?;

    let client = wait_connectable(&endpoint).await?;
    let ns = resolve_namespace(&client, "urn:dtsp:opcua:lab").await?;
    let mode_type = ua::NodeId::string(ns, "Mode");
    let mode_point = ua::NodeId::string(ns, "ModePoint");
    let run_info_point = ua::NodeId::string(ns, "RunInfoPoint");
    assert_eq!(read_typed_value(&client, &mode_point).await?, "1");

    let (sub_tx, mut sub_rx) = mpsc::unbounded_channel();
    let subscription = SubscriptionSession::start(
        &client,
        &[
            ("ModePoint".to_owned(), mode_point.clone()),
            ("RunInfoPoint".to_owned(), run_info_point.clone()),
        ],
        sub_tx,
        SubscriptionOptions::default(),
    )
    .await?;

    // 新增变体并修改已有变体标签：枚举定义属性与自定义 UA_DataType 同步更新。
    std::fs::write(&points_file, &expanded)?;
    let applied = wait_for_line(&mut logs, "[ConfigReload]", "点位配置已增量应用").await?;
    assert!(applied.contains("会话与订阅保持"), "{applied}");

    let values = read_enum_values(&client, &mode_type)
        .await?
        .context("枚举类型应仍带 EnumValues")?;
    assert_eq!(
        values
            .iter()
            .map(|entry| (entry.value, entry.label.as_str()))
            .collect::<Vec<_>>(),
        vec![(0, "Idle"), (1, "运行中"), (2, "Fault")]
    );
    let definition = client
        .read_attribute(&mode_type, &ua::AttributeId::DATATYPEDEFINITION)
        .await?;
    let definition = definition
        .value()
        .and_then(|variant| variant.to_scalar::<ua::EnumDefinition>())
        .context("枚举 DataTypeDefinition 应可读")?;
    let fields = definition.fields().context("枚举定义应包含字段")?;
    assert_eq!(
        fields
            .iter()
            .map(|field| {
                (
                    field.name().as_str().unwrap_or_default().to_owned(),
                    field.value(),
                )
            })
            .collect::<Vec<_>>(),
        vec![
            ("Idle".to_owned(), 0),
            ("Run".to_owned(), 1),
            ("Fault".to_owned(), 2),
        ],
        "DataTypeDefinition 应反映新的枚举变体"
    );
    assert_eq!(
        read_typed_value(&client, &mode_point).await?,
        "1",
        "枚举点位当前值应保持不变"
    );

    // 原数据订阅保持，新变体可按标签写入；引用同一枚举的结构点位仍可读写。
    write_typed_value(&client, &mode_point, "Fault").await?;
    assert_eq!(read_typed_value(&client, &mode_point).await?, "2");
    let notified = timeout(Duration::from_secs(5), async {
        while let Some(update) = sub_rx.recv().await {
            if update.point_id == "ModePoint"
                && update
                    .value
                    .as_deref()
                    .is_some_and(|value| value.starts_with('2'))
            {
                return true;
            }
        }
        false
    })
    .await
    .unwrap_or(false);
    assert!(notified, "枚举变体更新后原订阅应继续收到 ModePoint 更新");

    write_typed_value(&client, &run_info_point, r#"{"Kp":2.5,"Mode":"Fault"}"#).await?;
    let metadata = read_point_metadata(&client, &run_info_point).await?;
    let schema = metadata
        .struct_schema
        .as_ref()
        .context("RunInfoPoint 应带 struct_schema")?;
    assert!(
        schema.fields.iter().any(
            |field| field.kind == comm_opcua::client::StructFieldKind::Enum
                && field
                    .enum_values
                    .iter()
                    .any(|entry| entry.value == 2 && entry.label == "Fault")
        ),
        "结构字段枚举元数据应读取到新变体"
    );
    let text = read_typed_value_with_schema(&client, &run_info_point, Some(schema)).await?;
    assert!(text.contains("\"Kp\":2.5"), "{text}");
    assert!(text.contains("\"Mode\":2"), "{text}");

    // 连续取值改为稀疏取值：删除 EnumStrings，仅保留 EnumValues 与更新后的定义。
    std::fs::write(&points_file, &sparse)?;
    let applied = wait_for_line(&mut logs, "[ConfigReload]", "点位配置已增量应用").await?;
    assert!(applied.contains("会话与订阅保持"), "{applied}");
    let values = read_enum_values(&client, &mode_type)
        .await?
        .context("枚举类型应仍带 EnumValues")?;
    assert_eq!(
        values
            .iter()
            .map(|entry| (entry.value, entry.label.as_str()))
            .collect::<Vec<_>>(),
        vec![(0, "Idle"), (2, "Fault"), (5, "Paused")]
    );
    let children = child_names(&client, &mode_type).await?;
    assert!(
        !children.iter().any(|name| name == "EnumStrings"),
        "稀疏枚举不应保留 EnumStrings: {children:?}"
    );
    write_typed_value(&client, &mode_point, "Paused").await?;
    assert_eq!(read_typed_value(&client, &mode_point).await?, "5");
    let notified = timeout(Duration::from_secs(5), async {
        while let Some(update) = sub_rx.recv().await {
            if update.point_id == "ModePoint"
                && update
                    .value
                    .as_deref()
                    .is_some_and(|value| value.starts_with('5'))
            {
                return true;
            }
        }
        false
    })
    .await
    .unwrap_or(false);
    assert!(notified, "稀疏枚举更新后原订阅应继续收到 ModePoint 更新");

    drop(subscription);
    let _ = client.disconnect().await;
    let _ = server.kill();
    let _ = server.wait();
    Ok(())
}

/// 自定义类型定义（枚举/结构/ObjectType/VariableType）增量增删与元数据更新。
#[tokio::test]
async fn custom_type_definitions_hot_reload_incrementally() -> Result<()> {
    let port = free_port()?;
    let endpoint = format!("opc.tcp://127.0.0.1:{port}");
    let v1 = format!(
        r#"{POINTS_INITIAL}

[[enums]]
id = "ProcessMode"
display_name = "过程模式"
variants = [
  {{ name = "Idle", value = 0 }},
  {{ name = "Running", value = 1 }},
]

[[struct_types]]
id = "PidParam"
display_name = "PID 参数"
fields = [
  {{ name = "Kp", data_type = "double" }},
]

[[object_types]]
id = "TankType"
display_name = "储罐类型"
members = [
  {{ browse_name = "Level", display_name = "液位", data_type = "double", access = "read_write" }},
]

[[variable_types]]
id = "TemperatureType"
display_name = "温度类型"
data_type = "double"
members = [
  {{ browse_name = "Offset", display_name = "偏移", data_type = "double" }},
]

[[variable_types]]
id = "UnusedVarType"
display_name = "未引用变量类型"
data_type = "double"

[[variable_types]]
id = "UnusedEnumType"
display_name = "未引用枚举类型"
data_type = "enum"
enum_type = "ProcessMode"

[[variable_types]]
id = "UsedVarType"
display_name = "被引用变量类型"

[[objects]]
id = "Tank1"
parent = "Process"
browse_name = "Tank1"
display_name = "1 号罐"
type_definition = "TankType"

[[points]]
id = "Mode"
parent = "Process"
browse_name = "Mode"
display_name = "模式"
data_type = "enum"
enum_type = "ProcessMode"
initial_value = "Running"
access = "read_write"

[[points]]
id = "Pid"
parent = "Process"
browse_name = "Pid"
display_name = "PID"
data_type = "structure"
struct_type = "PidParam"
initial_value = {{ Kp = 1.0 }}
access = "read_only"

[[points]]
id = "TypedTemp"
parent = "Process"
browse_name = "TypedTemp"
display_name = "类型化温度"
data_type = "double"
initial_value = 27.0
access = "read_only"
type_definition = "TemperatureType"

[[points]]
id = "UsedValue"
parent = "Process"
browse_name = "UsedValue"
display_name = "被引用值"
data_type = "double"
initial_value = 3.5
access = "read_only"
type_definition = "UsedVarType"
"#
    );
    let v2 = v1
        .replace(
            "display_name = \"过程模式\"",
            "display_name = \"过程模式 v2\"",
        )
        .replace(
            "display_name = \"PID 参数\"",
            "display_name = \"PID 参数 v2\"",
        )
        .replace(
            "display_name = \"储罐类型\"",
            "display_name = \"储罐类型 v2\"",
        )
        .replace(
            "display_name = \"温度类型\"",
            "display_name = \"温度类型 v2\"",
        );
    let config = TempConfig::write(port, &common::server_toml(port), POINTS_INITIAL)?;
    let points_file = config.dir().join("config").join("points.toml");
    let (mut server, mut logs) = spawn_server_capture(config.dir())?;

    let client = wait_connectable(&endpoint).await?;
    let ns = resolve_namespace(&client, "urn:dtsp:opcua:lab").await?;

    // 在线新增四类自定义类型，并在同一次重载中新增引用它们的对象与点位。
    std::fs::write(&points_file, &v1)?;
    let applied = wait_for_line(&mut logs, "[ConfigReload]", "点位配置已增量应用").await?;
    assert!(applied.contains("会话与订阅保持"), "{applied}");
    assert_eq!(
        read_display_text(&client, &ua::NodeId::string(ns, "ProcessMode")).await?,
        Some("过程模式".to_owned())
    );
    assert_eq!(
        read_display_text(&client, &ua::NodeId::string(ns, "PidParam")).await?,
        Some("PID 参数".to_owned())
    );
    assert_eq!(
        read_display_text(&client, &ua::NodeId::string(ns, "TankType")).await?,
        Some("储罐类型".to_owned())
    );
    assert_eq!(
        read_display_text(&client, &ua::NodeId::string(ns, "TemperatureType")).await?,
        Some("温度类型".to_owned())
    );
    let mode = ua::NodeId::string(ns, "Mode");
    let mode_value = client.read_value(&mode).await?;
    assert_eq!(
        mode_value
            .value()
            .and_then(|variant| variant.to_scalar::<ua::Int32>())
            .map(|value| value.value()),
        Some(1),
        "新增枚举点位应使用新枚举初始值"
    );
    let mode_dt = client
        .read_attribute(&mode, ua::AttributeId::DATATYPE_T)
        .await?;
    assert_eq!(
        mode_dt
            .value()
            .and_then(|variant| variant.to_scalar::<ua::NodeId>()),
        Some(ua::NodeId::string(ns, "ProcessMode"))
    );
    let pid = ua::NodeId::string(ns, "Pid");
    let pid_value = client.read_value(&pid).await?;
    assert!(
        pid_value.status().is_none_or(|status| status.is_good()),
        "新增结构点位应可读: {:?}",
        pid_value.status()
    );
    let pid_dt = client
        .read_attribute(&pid, ua::AttributeId::DATATYPE_T)
        .await?;
    assert_eq!(
        pid_dt
            .value()
            .and_then(|variant| variant.to_scalar::<ua::NodeId>()),
        Some(ua::NodeId::string(ns, "PidParam"))
    );
    assert_eq!(
        child_names(&client, &ua::NodeId::string(ns, "Tank1")).await?,
        vec!["Level".to_owned()]
    );
    let mut typed_temp_children =
        child_names(&client, &ua::NodeId::string(ns, "TypedTemp")).await?;
    typed_temp_children.sort();
    assert_eq!(
        typed_temp_children,
        vec![
            "Description".to_owned(),
            "Offset".to_owned(),
            "PointKind".to_owned()
        ]
    );

    // 仅修改显示名/描述走元数据在线更新。
    std::fs::write(&points_file, &v2)?;
    let applied = wait_for_line(&mut logs, "[ConfigReload]", "点位配置已增量应用").await?;
    assert!(applied.contains("会话与订阅保持"), "{applied}");
    assert_eq!(
        read_display_text(&client, &ua::NodeId::string(ns, "ProcessMode")).await?,
        Some("过程模式 v2".to_owned())
    );
    assert_eq!(
        read_display_text(&client, &ua::NodeId::string(ns, "PidParam")).await?,
        Some("PID 参数 v2".to_owned())
    );
    assert_eq!(
        read_display_text(&client, &ua::NodeId::string(ns, "TankType")).await?,
        Some("储罐类型 v2".to_owned())
    );
    assert_eq!(
        read_display_text(&client, &ua::NodeId::string(ns, "TemperatureType")).await?,
        Some("温度类型 v2".to_owned())
    );

    // 结构变更：父类型、abstract、成员与实例成员同步在线更新。
    let v3 = format!(
        r#"{v2}

[[object_types]]
id = "BaseTankType"
display_name = "基础储罐类型"
is_abstract = true
members = [
  {{ browse_name = "Volume", display_name = "容积", data_type = "double" }},
]

[[variable_types]]
id = "BaseTemperatureType"
display_name = "基础温度类型"
data_type = "double"
members = [
  {{ browse_name = "BaseBias", display_name = "基础偏置", data_type = "double" }},
]
"#
    )
    .replace(
        "[[object_types]]\nid = \"TankType\"\ndisplay_name = \"储罐类型 v2\"",
        "[[object_types]]\nid = \"TankType\"\ndisplay_name = \"储罐类型 v3\"\nsuper_type = \"BaseTankType\"",
    )
    .replace(
        "{ browse_name = \"Level\", display_name = \"液位\", data_type = \"double\", access = \"read_write\" }",
        "{ browse_name = \"LevelPct\", display_name = \"液位百分比\", data_type = \"double\", access = \"read_write\" }",
    )
    .replace(
        "[[variable_types]]\nid = \"TemperatureType\"\ndisplay_name = \"温度类型 v2\"\ndata_type = \"double\"\nmembers = [\n  { browse_name = \"Offset\", display_name = \"偏移\", data_type = \"double\" },\n]",
        "[[variable_types]]\nid = \"TemperatureType\"\ndisplay_name = \"温度类型 v3\"\nsuper_type = \"BaseTemperatureType\"\ndata_type = \"double\"\nmembers = [\n  { browse_name = \"Scale\", display_name = \"比例\", data_type = \"double\" },\n]",
    );
    assert!(
        v3.contains("super_type = \"BaseTankType\""),
        "v3 应替换 TankType 结构"
    );
    assert!(
        v3.contains("super_type = \"BaseTemperatureType\""),
        "v3 应替换 TemperatureType 结构"
    );
    let v3 = v3.replace(
        "[[variable_types]]\nid = \"UnusedVarType\"\ndisplay_name = \"未引用变量类型\"\ndata_type = \"double\"",
        "[[variable_types]]\nid = \"UnusedVarType\"\ndisplay_name = \"未引用变量类型\"\ndata_type = \"int32\"\nis_abstract = true",
    );
    let v3 = v3.replace(
        "[[variable_types]]\nid = \"UnusedEnumType\"\ndisplay_name = \"未引用枚举类型\"\ndata_type = \"enum\"\nenum_type = \"ProcessMode\"",
        "[[variable_types]]\nid = \"UnusedEnumType\"\ndisplay_name = \"未引用枚举类型\"\ndata_type = \"structure\"\nstruct_type = \"PidParam\"",
    )
    .replace(
        "[[variable_types]]\nid = \"UsedVarType\"\ndisplay_name = \"被引用变量类型\"",
        "[[variable_types]]\nid = \"UsedVarType\"\ndisplay_name = \"被引用变量类型\"\ndata_type = \"double\"",
    );
    assert!(
        v3.contains("struct_type = \"PidParam\""),
        "v3 应将 UnusedEnumType 的 DataType 切换到结构类型"
    );
    assert!(
        v3.contains("data_type = \"int32\""),
        "v3 应替换 UnusedVarType 的数据类型"
    );
    std::fs::write(&points_file, &v3)?;
    let applied = wait_for_line(&mut logs, "[ConfigReload]", "点位配置已增量应用").await?;
    assert!(applied.contains("会话与订阅保持"), "{applied}");

    let tank_type = ua::NodeId::string(ns, "TankType");
    let base_tank_type = ua::NodeId::string(ns, "BaseTankType");
    assert_eq!(
        subtype_parents(&client, &tank_type).await?,
        vec![base_tank_type.clone()],
        "TankType 父类型应在线切换到 BaseTankType"
    );
    assert_eq!(
        child_names(&client, &tank_type).await?,
        vec!["LevelPct".to_owned()]
    );
    assert_eq!(
        child_names(&client, &base_tank_type).await?,
        vec!["Volume".to_owned()]
    );
    let mut tank1_children = child_names(&client, &ua::NodeId::string(ns, "Tank1")).await?;
    tank1_children.sort();
    assert_eq!(
        tank1_children,
        vec!["LevelPct".to_owned(), "Volume".to_owned()],
        "Tank1 应同步移除旧成员并继承新父类型成员"
    );

    let temperature_type = ua::NodeId::string(ns, "TemperatureType");
    let base_temperature_type = ua::NodeId::string(ns, "BaseTemperatureType");
    assert_eq!(
        subtype_parents(&client, &temperature_type).await?,
        vec![base_temperature_type.clone()],
        "TemperatureType 父类型应在线切换到 BaseTemperatureType"
    );
    assert_eq!(
        child_names(&client, &temperature_type).await?,
        vec!["Scale".to_owned()]
    );
    let mut typed_temp_children =
        child_names(&client, &ua::NodeId::string(ns, "TypedTemp")).await?;
    typed_temp_children.sort();
    assert_eq!(
        typed_temp_children,
        vec![
            "BaseBias".to_owned(),
            "Description".to_owned(),
            "PointKind".to_owned(),
            "Scale".to_owned()
        ],
        "TypedTemp 应同步移除旧成员并继承新父类型成员"
    );

    // 未被点位/子类型引用的 VariableType 可在线上更新数据类型与 ValueRank。
    let unused_type = ua::NodeId::string(ns, "UnusedVarType");
    let unused_dt = client
        .read_attribute(&unused_type, ua::AttributeId::DATATYPE_T)
        .await?;
    assert_eq!(
        unused_dt
            .value()
            .and_then(|variant| variant.to_scalar::<ua::NodeId>()),
        Some(ua::NodeId::ns0(UA_NS0ID_INT32)),
        "UnusedVarType DataType 应在线更新为 Int32"
    );
    let unused_rank = client
        .read_attribute(&unused_type, ua::AttributeId::VALUERANK_T)
        .await?;
    assert_eq!(
        unused_rank
            .value()
            .and_then(|variant| variant.to_scalar::<ua::Int32>())
            .map(|value| value.value()),
        Some(-1),
        "UnusedVarType ValueRank 应保持 -1"
    );

    let unused_enum_type = ua::NodeId::string(ns, "UnusedEnumType");
    let unused_enum_dt = client
        .read_attribute(&unused_enum_type, ua::AttributeId::DATATYPE_T)
        .await?;
    assert_eq!(
        unused_enum_dt
            .value()
            .and_then(|variant| variant.to_scalar::<ua::NodeId>()),
        Some(ua::NodeId::string(ns, "PidParam")),
        "UnusedEnumType DataType 应在线从枚举切换为结构类型节点"
    );

    let unused_abstract = client
        .read_attribute(&unused_type, ua::AttributeId::ISABSTRACT_T)
        .await?;
    assert_eq!(
        unused_abstract
            .value()
            .and_then(|variant| variant.to_scalar::<ua::Boolean>())
            .map(|value| value.value()),
        Some(true),
        "UnusedVarType IsAbstract 应在线更新"
    );

    // 被点位引用的 VariableType 在实例数据类型兼容时也可在线更新 DataType 并恢复类型引用。
    let used_type = ua::NodeId::string(ns, "UsedVarType");
    let used_dt = client
        .read_attribute(&used_type, ua::AttributeId::DATATYPE_T)
        .await?;
    assert_eq!(
        used_dt
            .value()
            .and_then(|variant| variant.to_scalar::<ua::NodeId>()),
        Some(ua::NodeId::ns0(open62541_sys::UA_NS0ID_DOUBLE)),
        "UsedVarType DataType 应在线从 BaseDataType 切换为 Double"
    );
    let used_value = ua::NodeId::string(ns, "UsedValue");
    assert_eq!(
        read_data_type(&client, &used_value).await?,
        ua::NodeId::ns0(open62541_sys::UA_NS0ID_DOUBLE)
    );
    assert_eq!(read_typed_value(&client, &used_value).await?, "3.500");
    let (used_type_refs, _) = client
        .browse(
            &ua::BrowseDescription::default()
                .with_node_id(&used_value)
                .with_reference_type_id(&ua::NodeId::ns0(UA_NS0ID_HASTYPEDEFINITION))
                .with_browse_direction(&ua::BrowseDirection::FORWARD),
        )
        .await?;
    assert_eq!(
        used_type_refs
            .iter()
            .map(|reference| reference.node_id().node_id().clone())
            .collect::<Vec<_>>(),
        vec![used_type],
        "UsedValue 应继续引用 UsedVarType"
    );

    // 删除引用后在线删除四类类型节点。
    std::fs::write(&points_file, POINTS_INITIAL)?;
    let applied = wait_for_line(&mut logs, "[ConfigReload]", "点位配置已增量应用").await?;
    assert!(applied.contains("会话与订阅保持"), "{applied}");
    for node in [
        ua::NodeId::string(ns, "ProcessMode"),
        ua::NodeId::string(ns, "PidParam"),
        ua::NodeId::string(ns, "TankType"),
        ua::NodeId::string(ns, "BaseTankType"),
        ua::NodeId::string(ns, "TemperatureType"),
        ua::NodeId::string(ns, "BaseTemperatureType"),
        ua::NodeId::string(ns, "UnusedVarType"),
    ] {
        let attr = client
            .read_attribute(&node, ua::AttributeId::DISPLAYNAME_T)
            .await?;
        assert!(
            attr.status().is_some_and(|status| !status.is_good()),
            "删除自定义类型后节点应不存在: {node:?} status={:?}",
            attr.status()
        );
    }

    let _ = client.disconnect().await;
    let _ = server.kill();
    let _ = server.wait();
    Ok(())
}

/// VariableType 存在子类型时，父子类型的数据类型同步切换到兼容类型可在线重建并保持实例引用；
/// 不兼容变更在线拒绝并继续使用旧配置，不重建 Server、不断开会话与订阅。
#[tokio::test]
async fn variable_type_data_type_change_with_compatible_subtype_hot_reloads_incrementally()
-> Result<()> {
    tokio::task::LocalSet::new()
        .run_until(Box::pin(
            variable_type_data_type_change_with_compatible_subtype_hot_reloads_incrementally_inner(
            ),
        ))
        .await
}

async fn variable_type_data_type_change_with_compatible_subtype_hot_reloads_incrementally_inner()
-> Result<()> {
    let port = free_port()?;
    let endpoint = format!("opc.tcp://127.0.0.1:{port}");
    let initial = r#"[[objects]]
id = "Process"
browse_name = "Process"
display_name = "DTSP Process"

[[variable_types]]
id = "BaseTempType"
browse_name = "BaseTempType"
display_name = "基础温度类型"

[[variable_types]]
id = "ChildTempType"
browse_name = "ChildTempType"
display_name = "子温度类型"
super_type = "BaseTempType"

[[points]]
id = "TypedTemp"
parent = "Process"
browse_name = "TypedTemp"
display_name = "类型化温度"
data_type = "double"
initial_value = 1.5
access = "read_write"
type_definition = "ChildTempType"
"#;
    let both_double = initial
        .replace(
            "display_name = \"基础温度类型\"",
            "display_name = \"基础温度类型\"\ndata_type = \"double\"",
        )
        .replace(
            "super_type = \"BaseTempType\"",
            "super_type = \"BaseTempType\"\ndata_type = \"double\"",
        );
    assert_eq!(
        both_double.matches("data_type = \"double\"").count(),
        3,
        "测试配置替换失败"
    );
    let parent_broadened = both_double.replace(
        "display_name = \"基础温度类型\"\ndata_type = \"double\"",
        "display_name = \"基础温度类型\"",
    );
    assert!(
        !parent_broadened.contains("基础温度类型\"\ndata_type"),
        "测试配置替换失败"
    );
    let incompatible = parent_broadened.replace(
        "display_name = \"基础温度类型\"",
        "display_name = \"基础温度类型\"\ndata_type = \"int32\"",
    );
    assert!(
        incompatible.contains("基础温度类型\"\ndata_type = \"int32\""),
        "测试配置替换失败"
    );

    let config = TempConfig::write(port, &common::server_toml(port), initial)?;
    let points_file = config.dir().join("config").join("points.toml");
    let (mut server, mut logs) = spawn_server_capture(config.dir())?;

    let client = wait_connectable(&endpoint).await?;
    let ns = resolve_namespace(&client, "urn:dtsp:opcua:lab").await?;
    let base_type = ua::NodeId::string(ns, "BaseTempType");
    let child_type = ua::NodeId::string(ns, "ChildTempType");
    let typed_temp = ua::NodeId::string(ns, "TypedTemp");
    assert_eq!(
        read_data_type(&client, &base_type).await?,
        ua::NodeId::ns0(open62541_sys::UA_NS0ID_BASEDATATYPE)
    );
    assert_eq!(
        read_data_type(&client, &child_type).await?,
        ua::NodeId::ns0(open62541_sys::UA_NS0ID_BASEDATATYPE)
    );

    let (sub_tx, mut sub_rx) = mpsc::unbounded_channel();
    let subscription = SubscriptionSession::start(
        &client,
        &[("TypedTemp".to_owned(), typed_temp.clone())],
        sub_tx,
        SubscriptionOptions::default(),
    )
    .await?;

    // 父类型与子类型同时收窄到 Double，类型节点重建后子类型与实例引用保持。
    std::fs::write(&points_file, &both_double)?;
    let applied = wait_for_line(&mut logs, "[ConfigReload]", "点位配置已增量应用").await?;
    assert!(applied.contains("会话与订阅保持"), "{applied}");
    assert_eq!(
        read_data_type(&client, &base_type).await?,
        ua::NodeId::ns0(open62541_sys::UA_NS0ID_DOUBLE)
    );
    assert_eq!(
        read_data_type(&client, &child_type).await?,
        ua::NodeId::ns0(open62541_sys::UA_NS0ID_DOUBLE)
    );
    assert_eq!(
        subtype_parents(&client, &child_type).await?,
        vec![base_type.clone()],
        "ChildTempType 的父类型引用应在父类型重建后恢复"
    );
    assert_eq!(
        type_definition_of(&client, &typed_temp).await?,
        Some(child_type.clone()),
        "TypedTemp 的类型定义引用应保持"
    );
    assert_eq!(
        read_data_type(&client, &typed_temp).await?,
        ua::NodeId::ns0(open62541_sys::UA_NS0ID_DOUBLE)
    );
    assert_eq!(read_typed_value(&client, &typed_temp).await?, "1.500");

    write_typed_value(&client, &typed_temp, "2.5").await?;
    let notified = timeout(Duration::from_secs(5), async {
        while let Some(update) = sub_rx.recv().await {
            if update.point_id == "TypedTemp"
                && update
                    .value
                    .as_deref()
                    .is_some_and(|value| value.starts_with("2.5"))
            {
                return true;
            }
        }
        false
    })
    .await
    .unwrap_or(false);
    assert!(
        notified,
        "VariableType 重建后原订阅应继续收到 TypedTemp 更新"
    );

    // 父类型放宽回 BaseDataType，子类型保持更具体的 Double 仍兼容。
    std::fs::write(&points_file, &parent_broadened)?;
    let applied = wait_for_line(&mut logs, "[ConfigReload]", "点位配置已增量应用").await?;
    assert!(applied.contains("会话与订阅保持"), "{applied}");
    assert_eq!(
        read_data_type(&client, &base_type).await?,
        ua::NodeId::ns0(open62541_sys::UA_NS0ID_BASEDATATYPE)
    );
    assert_eq!(
        read_data_type(&client, &child_type).await?,
        ua::NodeId::ns0(open62541_sys::UA_NS0ID_DOUBLE)
    );
    assert_eq!(
        subtype_parents(&client, &child_type).await?,
        vec![base_type.clone()],
        "父类型放宽后子类型父引用应保持"
    );
    write_typed_value(&client, &typed_temp, "3.5").await?;
    let notified = timeout(Duration::from_secs(5), async {
        while let Some(update) = sub_rx.recv().await {
            if update.point_id == "TypedTemp"
                && update
                    .value
                    .as_deref()
                    .is_some_and(|value| value.starts_with("3.5"))
            {
                return true;
            }
        }
        false
    })
    .await
    .unwrap_or(false);
    assert!(notified, "父类型放宽后原订阅应继续收到 TypedTemp 更新");

    // 父类型收窄到 Int32 而子类型仍为 Double 不兼容：在线拒绝变更，保留旧配置与当前会话订阅。
    std::fs::write(&points_file, &incompatible)?;
    let rejected = wait_for_line(&mut logs, "[ConfigReload]", "拒绝 points.toml 变更").await?;
    assert!(rejected.contains("VariableType"), "{rejected}");
    assert!(server.try_wait()?.is_none(), "配置被拒绝后进程不应退出");
    assert_eq!(
        read_data_type(&client, &base_type).await?,
        ua::NodeId::ns0(open62541_sys::UA_NS0ID_BASEDATATYPE),
        "被拒绝的变更不应生效，BaseTempType 应保持 BaseDataType"
    );
    assert_eq!(
        read_data_type(&client, &child_type).await?,
        ua::NodeId::ns0(open62541_sys::UA_NS0ID_DOUBLE)
    );
    assert_eq!(read_typed_value(&client, &typed_temp).await?, "3.500");

    write_typed_value(&client, &typed_temp, "4.5").await?;
    let notified = timeout(Duration::from_secs(5), async {
        while let Some(update) = sub_rx.recv().await {
            if update.point_id == "TypedTemp"
                && update
                    .value
                    .as_deref()
                    .is_some_and(|value| value.starts_with("4.5"))
            {
                return true;
            }
        }
        false
    })
    .await
    .unwrap_or(false);
    assert!(
        notified,
        "被拒绝的配置变更不应重建 Server，原订阅应继续收到 TypedTemp 更新"
    );

    let _ = client.disconnect().await;
    drop(subscription);
    let _ = server.kill();
    let _ = server.wait();
    Ok(())
}

async fn read_display_text(
    client: &open62541::AsyncClient,
    node_id: &ua::NodeId,
) -> Result<Option<String>> {
    let attr = client
        .read_attribute(node_id, ua::AttributeId::DISPLAYNAME_T)
        .await?;
    Ok(attr
        .value()
        .and_then(|variant| variant.to_scalar::<ua::LocalizedText>())
        .and_then(|value| value.text().as_str().map(str::to_owned)))
}

/// 五类自定义类型仅改 BrowseName、以及 StructType 改 super_type 时在线重建类型节点，
/// 已有实例引用、结构/枚举点位、事件规则与原会话订阅均保持。
#[tokio::test]
async fn custom_type_browse_names_and_struct_super_type_hot_reload_incrementally() -> Result<()> {
    tokio::task::LocalSet::new()
        .run_until(Box::pin(
            custom_type_browse_names_and_struct_super_type_hot_reload_incrementally_inner(),
        ))
        .await
}

async fn custom_type_browse_names_and_struct_super_type_hot_reload_incrementally_inner()
-> Result<()> {
    let port = free_port()?;
    let endpoint = format!("opc.tcp://127.0.0.1:{port}");
    let initial = r#"[[objects]]
id = "Process"
browse_name = "Process"
display_name = "DTSP Process"

[[enums]]
id = "ProcessMode"
browse_name = "ProcessMode"
display_name = "过程模式"
variants = [
  { name = "Idle", value = 0 },
  { name = "Running", value = 1 },
]

[[struct_types]]
id = "PidParam"
browse_name = "PidParam"
display_name = "PID 参数"
super_type = "i=22"
fields = [
  { name = "Kp", data_type = "double" },
  { name = "Mode", data_type = "enum", enum_type = "ProcessMode" },
]

[[object_types]]
id = "TankType"
browse_name = "TankType"
display_name = "储罐类型"
members = [
  { browse_name = "Level", display_name = "液位", data_type = "double" },
  { browse_name = "Mode", display_name = "模式", data_type = "enum", enum_type = "ProcessMode", initial_value = "Running" },
]

[[variable_types]]
id = "BaseTemperatureType"
browse_name = "BaseTemperatureType"
display_name = "基础温度类型"
data_type = "double"
members = [
  { browse_name = "BaseBias", display_name = "基础偏置", data_type = "double" },
]

[[variable_types]]
id = "TemperatureType"
browse_name = "TemperatureType"
display_name = "温度类型"
super_type = "BaseTemperatureType"
data_type = "double"
members = [
  { browse_name = "Offset", display_name = "偏移", data_type = "double" },
]

[[event_types]]
id = "BaseEvent"
browse_name = "BaseEvent"
display_name = "基础事件"
fields = [
  { name = "BaseField", data_type = "double" },
]

[[event_types]]
id = "Process.HighTemperature"
browse_name = "HighTemperature"
super_type = "BaseEvent"
display_name = "高温事件"
description = "温度越限"
fields = [
  { name = "CurrentValue", data_type = "double", description = "当前值" },
]

[[events]]
id = "CustomTemperatureHigh"
display_name = "Custom Temperature High"
source = "Process"
point = "Temperature"
condition = "above"
threshold = 30.0
severity = 700
message = "Custom temperature alarm"
event_type = "Process.HighTemperature"
fields = { CurrentValue = "{value}", BaseField = "1.0" }

[[objects]]
id = "Tank1"
parent = "Process"
browse_name = "Tank1"
display_name = "1 号罐"
type_definition = "TankType"

[[points]]
id = "Temperature"
parent = "Process"
browse_name = "Temperature"
display_name = "温度"
data_type = "double"
initial_value = 25.0
access = "read_write"

[[points]]
id = "Mode"
parent = "Process"
browse_name = "Mode"
display_name = "模式"
data_type = "enum"
enum_type = "ProcessMode"
initial_value = "Running"
access = "read_write"

[[points]]
id = "Pid"
parent = "Process"
browse_name = "Pid"
display_name = "PID"
data_type = "structure"
struct_type = "PidParam"
initial_value = { Kp = 1.0, Mode = "Running" }
access = "read_only"

[[points]]
id = "TypedTemp"
parent = "Process"
browse_name = "TypedTemp"
display_name = "类型化温度"
data_type = "double"
initial_value = 27.0
access = "read_only"
type_definition = "TemperatureType"
"#;
    let renamed = initial
        .replace(
            "browse_name = \"ProcessMode\"",
            "browse_name = \"ProcessModeV2\"",
        )
        .replace("browse_name = \"PidParam\"", "browse_name = \"PidParamV2\"")
        .replace("super_type = \"i=22\"", "super_type = \"i=887\"")
        .replace("browse_name = \"TankType\"", "browse_name = \"TankTypeV2\"")
        .replace(
            "browse_name = \"BaseTemperatureType\"",
            "browse_name = \"BaseTemperatureTypeV2\"",
        )
        .replace(
            "browse_name = \"TemperatureType\"",
            "browse_name = \"TemperatureTypeV2\"",
        )
        .replace(
            "browse_name = \"BaseEvent\"",
            "browse_name = \"BaseEventV2\"",
        )
        .replace(
            "browse_name = \"HighTemperature\"",
            "browse_name = \"HighTemperatureV2\"",
        );
    let config = TempConfig::write(port, &common::server_toml(port), initial)?;
    let points_file = config.dir().join("config").join("points.toml");
    let (mut server, mut logs) = spawn_server_capture(config.dir())?;

    let client = wait_connectable(&endpoint).await?;
    let ns = resolve_namespace(&client, "urn:dtsp:opcua:lab").await?;
    let process = ua::NodeId::string(ns, "Process");
    let temperature = ua::NodeId::string(ns, "Temperature");
    let mode = ua::NodeId::string(ns, "Mode");
    let pid = ua::NodeId::string(ns, "Pid");
    let tank1 = ua::NodeId::string(ns, "Tank1");
    let typed_temp = ua::NodeId::string(ns, "TypedTemp");

    let (sub_tx, mut sub_rx) = mpsc::unbounded_channel();
    let subscription = SubscriptionSession::start(
        &client,
        &[
            ("Temperature".to_owned(), temperature.clone()),
            ("Mode".to_owned(), mode.clone()),
        ],
        sub_tx,
        SubscriptionOptions::default(),
    )
    .await?;
    let (event_tx, mut event_rx) = mpsc::unbounded_channel();
    let options = EventOptions {
        extra_fields: vec!["CurrentValue".into()],
        ..EventOptions::default()
    };
    let _events = EventSession::start(&client, &process, event_tx, options).await?;

    std::fs::write(&points_file, &renamed)?;
    let applied = wait_for_line(&mut logs, "[ConfigReload]", "点位配置已增量应用").await?;
    assert!(applied.contains("会话与订阅保持"), "{applied}");

    // 五类类型的 BrowseName 已就地重建；StructType 父类型切换到 EUInformation。
    for (id, expected) in [
        ("ProcessMode", "ProcessModeV2"),
        ("PidParam", "PidParamV2"),
        ("TankType", "TankTypeV2"),
        ("BaseTemperatureType", "BaseTemperatureTypeV2"),
        ("TemperatureType", "TemperatureTypeV2"),
        ("BaseEvent", "BaseEventV2"),
        ("Process.HighTemperature", "HighTemperatureV2"),
    ] {
        let node_id = ua::NodeId::string(ns, id);
        assert_eq!(
            read_browse_name_text(&client, &node_id).await?,
            Some(expected.to_owned()),
            "节点 {id} 的 BrowseName 应在线更新"
        );
    }
    let pid_param = ua::NodeId::string(ns, "PidParam");
    assert_eq!(
        subtype_parents(&client, &pid_param).await?,
        vec![ua::NodeId::ns0(UA_NS0ID_EUINFORMATION)],
        "StructType 父类型应在线切换到 EUInformation"
    );
    let encoding_node = ua::NodeId::string(ns, "PidParam__Encoding_DefaultBinary");
    assert_eq!(
        read_browse_name_text(&client, &encoding_node).await?,
        Some("Default Binary".to_owned()),
        "StructType 重建后编码节点应保留"
    );

    // 子类型与实例引用在重建后恢复：ObjectType/VariableType/EventType 继承与实例类型定义保持。
    let tank_type = ua::NodeId::string(ns, "TankType");
    let base_temp_type = ua::NodeId::string(ns, "BaseTemperatureType");
    let temp_type = ua::NodeId::string(ns, "TemperatureType");
    let base_event = ua::NodeId::string(ns, "BaseEvent");
    let high_temp_type = ua::NodeId::string(ns, "Process.HighTemperature");
    assert_eq!(
        type_definition_of(&client, &tank1).await?,
        Some(tank_type.clone()),
        "Tank1 的 TypeDefinition 应保持 TankType"
    );
    assert_eq!(
        subtype_parents(&client, &temp_type).await?,
        vec![base_temp_type.clone()],
        "TemperatureType 应仍继承 BaseTemperatureType"
    );
    assert_eq!(
        type_definition_of(&client, &typed_temp).await?,
        Some(temp_type.clone()),
        "TypedTemp 的 TypeDefinition 应保持 TemperatureType"
    );
    assert_eq!(
        subtype_parents(&client, &high_temp_type).await?,
        vec![base_event.clone()],
        "HighTemperature 应仍继承 BaseEvent"
    );

    let mut tank_children = child_names(&client, &tank1).await?;
    tank_children.sort();
    assert_eq!(
        tank_children,
        vec!["Level".to_owned(), "Mode".to_owned()],
        "Tank1 仍应保留其类型成员"
    );
    let mut typed_temp_children = child_names(&client, &typed_temp).await?;
    typed_temp_children.sort();
    assert_eq!(
        typed_temp_children,
        vec![
            "BaseBias".to_owned(),
            "Description".to_owned(),
            "Offset".to_owned(),
            "PointKind".to_owned(),
        ],
        "TypedTemp 仍应保留继承与自身成员"
    );

    // 枚举/结构点位在当前值不变的前提下保持可读，且订阅继续收到更新。
    let mode_value = client.read_value(&mode).await?;
    assert_eq!(
        mode_value
            .value()
            .and_then(|variant| variant.to_scalar::<ua::Int32>())
            .map(|value| value.value()),
        Some(1),
        "枚举点位当前值应保持不变"
    );
    assert_eq!(
        read_data_type(&client, &pid).await?,
        pid_param,
        "结构点位 DataType 应仍指向 PidParam"
    );
    let metadata = read_point_metadata(&client, &pid).await?;
    let schema = metadata
        .struct_schema
        .as_ref()
        .context("Pid 应带 struct_schema")?;
    let text = read_typed_value_with_schema(&client, &pid, Some(schema)).await?;
    assert!(text.contains("\"Kp\":1.0"), "{text}");
    assert!(text.contains("\"Mode\":1"), "{text}");

    write_typed_value(&client, &temperature, "45").await?;
    let notified = timeout(Duration::from_secs(5), async {
        while let Some(update) = sub_rx.recv().await {
            if update.point_id == "Temperature"
                && update
                    .value
                    .as_deref()
                    .is_some_and(|value| value.starts_with("45"))
            {
                return true;
            }
        }
        false
    })
    .await
    .unwrap_or(false);
    assert!(notified, "类型节点重建后原订阅应继续收到 Temperature 更新");

    // 事件类型重建后原事件监控项仍可产生自定义事件。
    let event = timeout(Duration::from_secs(5), event_rx.recv())
        .await
        .context("等待类型重建后的事件超时")?
        .context("事件通道关闭")?;
    let extras: std::collections::HashMap<_, _> = event.extra_fields.iter().cloned().collect();
    assert!(
        extras
            .get("CurrentValue")
            .is_some_and(|value| value.starts_with("45")),
        "事件字段应由模板生成: {extras:?}"
    );

    drop(subscription);
    let _ = client.disconnect().await;
    let _ = server.kill();
    let _ = server.wait();
    Ok(())
}

/// 点位切换枚举/结构类型引用：原地替换数据源并写 DataType，不重建点位节点，订阅保持。
#[tokio::test]
async fn point_enum_and_struct_type_references_hot_reload_incrementally() -> Result<()> {
    tokio::task::LocalSet::new()
        .run_until(Box::pin(
            point_enum_and_struct_type_references_hot_reload_incrementally_inner(),
        ))
        .await
}

async fn point_enum_and_struct_type_references_hot_reload_incrementally_inner() -> Result<()> {
    let port = free_port()?;
    let endpoint = format!("opc.tcp://127.0.0.1:{port}");
    let initial = r#"[[objects]]
id = "Process"
browse_name = "Process"
display_name = "DTSP Process"

[[enums]]
id = "ModeA"
browse_name = "ModeA"
display_name = "模式 A"
variants = [
  { name = "Idle", value = 0 },
  { name = "Run", value = 1 },
]

[[enums]]
id = "ModeB"
browse_name = "ModeB"
display_name = "模式 B"
variants = [
  { name = "Idle", value = 0 },
  { name = "Run", value = 1 },
  { name = "Hold", value = 2 },
]

[[struct_types]]
id = "PidA"
browse_name = "PidA"
display_name = "PID A"
fields = [
  { name = "Kp", data_type = "double" },
  { name = "Mode", data_type = "enum", enum_type = "ModeA" },
]

[[struct_types]]
id = "PidB"
browse_name = "PidB"
display_name = "PID B"
fields = [
  { name = "Kp", data_type = "double" },
  { name = "Mode", data_type = "enum", enum_type = "ModeB" },
]

[[points]]
id = "Temperature"
parent = "Process"
browse_name = "Temperature"
display_name = "温度"
data_type = "double"
initial_value = 25.0
access = "read_write"

[[points]]
id = "Mode"
parent = "Process"
browse_name = "Mode"
display_name = "模式"
data_type = "enum"
enum_type = "ModeA"
initial_value = "Run"
access = "read_write"

[[points]]
id = "Pid"
parent = "Process"
browse_name = "Pid"
display_name = "PID"
data_type = "structure"
struct_type = "PidA"
initial_value = { Kp = 1.5, Mode = "Run" }
access = "read_only"
"#;
    let switched = initial
        .replace(
            "enum_type = \"ModeA\"\ninitial_value = \"Run\"",
            "enum_type = \"ModeB\"\ninitial_value = \"Run\"",
        )
        .replace("struct_type = \"PidA\"", "struct_type = \"PidB\"");
    assert_ne!(switched, initial);
    let config = TempConfig::write(port, &common::server_toml(port), initial)?;
    let points_file = config.dir().join("config").join("points.toml");
    let (mut server, mut logs) = spawn_server_capture(config.dir())?;

    let client = wait_connectable(&endpoint).await?;
    let ns = resolve_namespace(&client, "urn:dtsp:opcua:lab").await?;
    let temperature = ua::NodeId::string(ns, "Temperature");
    let mode = ua::NodeId::string(ns, "Mode");
    let pid = ua::NodeId::string(ns, "Pid");

    let (sub_tx, mut sub_rx) = mpsc::unbounded_channel();
    let subscription = SubscriptionSession::start(
        &client,
        &[
            ("Mode".to_owned(), mode.clone()),
            ("Temperature".to_owned(), temperature.clone()),
        ],
        sub_tx,
        SubscriptionOptions::default(),
    )
    .await?;

    std::fs::write(&points_file, &switched)?;
    let applied = wait_for_line(&mut logs, "[ConfigReload]", "点位配置已增量应用").await?;
    assert!(applied.contains("~2"), "{applied}");
    assert!(applied.contains("会话与订阅保持"), "{applied}");

    // 点位的 DataType 与数据源编码切换为新自定义类型，当前值按底层标量/字段保留。
    assert_eq!(
        read_data_type(&client, &mode).await?,
        ua::NodeId::string(ns, "ModeB"),
        "Mode 点位应切换到 ModeB"
    );
    assert_eq!(
        read_data_type(&client, &pid).await?,
        ua::NodeId::string(ns, "PidB"),
        "Pid 点位应切换到 PidB"
    );
    let mode_value = client.read_value(&mode).await?;
    assert_eq!(
        mode_value
            .value()
            .and_then(|variant| variant.to_scalar::<ua::Int32>())
            .map(|value| value.value()),
        Some(1),
        "切换枚举类型后当前值应保留为 1"
    );
    let metadata = read_point_metadata(&client, &pid).await?;
    let schema = metadata
        .struct_schema
        .as_ref()
        .context("Pid 应带 PidB 的 struct_schema")?;
    let text = read_typed_value_with_schema(&client, &pid, Some(schema)).await?;
    assert!(text.contains("\"Kp\":1.5"), "{text}");
    assert!(text.contains("\"Mode\":1"), "{text}");

    // 新枚举类型定义生效（ModeB 独有 Hold），原订阅继续收到更新。
    write_typed_value(&client, &mode, "Hold").await?;
    let notified = timeout(Duration::from_secs(5), async {
        while let Some(update) = sub_rx.recv().await {
            if update.point_id == "Mode" && update.value.as_deref() == Some("2") {
                return true;
            }
        }
        false
    })
    .await
    .unwrap_or(false);
    assert!(notified, "切换类型后原订阅应继续收到 Mode 更新");

    drop(subscription);
    let _ = client.disconnect().await;
    let _ = server.kill();
    let _ = server.wait();
    Ok(())
}

/// 自定义 EventType 增量热重载：在线新增/改字段/删除类型，规则与订阅不重建。
#[tokio::test]
async fn custom_event_type_hot_reloads_incrementally() -> Result<()> {
    let port = free_port()?;
    let endpoint = format!("opc.tcp://127.0.0.1:{port}");
    let with_type = |display: &str, field_line: &str, rule_extra: &str, super_line: &str| {
        format!(
            r#"{POINTS_INITIAL}

[[event_types]]
id = "Process.HighTemperature"
{super_line}
display_name = "{display}"
description = "温度越限事件"
fields = [
  {field_line}
]

[[events]]
id = "CustomTemperatureHigh"
display_name = "Custom Temperature High"
source = "Process"
point = "Temperature"
condition = "above"
threshold = 30.0
severity = 700
message = "Custom temperature alarm"
event_type = "Process.HighTemperature"
fields = {{ CurrentValue = "{{value}}"{rule_extra} }}
"#
        )
    };
    let v1 = with_type(
        "High Temperature",
        r#"{ name = "CurrentValue", data_type = "double", description = "当前值" }"#,
        "",
        "",
    );
    let v2 = with_type(
        "High Temperature v2",
        r#"{ name = "CurrentValue", data_type = "double", description = "当前值" },
  { name = "LimitLabel", data_type = "string", description = "标签" }"#,
        r#", LimitLabel = "hot""#,
        "super_type = \"i=2052\"",
    );
    let config = TempConfig::write(port, &common::server_toml(port), POINTS_INITIAL)?;
    let points_file = config.dir().join("config").join("points.toml");
    let (mut server, mut logs) = spawn_server_capture(config.dir())?;

    let client = wait_connectable(&endpoint).await?;
    let ns = resolve_namespace(&client, "urn:dtsp:opcua:lab").await?;
    let process = ua::NodeId::string(ns, "Process");
    let temperature = ua::NodeId::string(ns, "Temperature");
    let event_type_node = ua::NodeId::string(ns, "Process.HighTemperature");

    // 在线新增自定义 EventType 与引用它的规则。
    std::fs::write(&points_file, &v1)?;
    let applied = wait_for_line(&mut logs, "[ConfigReload]", "点位配置已增量应用").await?;
    assert!(applied.contains("会话与订阅保持"), "{applied}");

    let (tx, mut rx) = mpsc::unbounded_channel();
    let options = EventOptions {
        extra_fields: vec!["CurrentValue".into()],
        ..EventOptions::default()
    };
    let events = EventSession::start(&client, &process, tx, options).await?;
    write_typed_value(&client, &temperature, "42").await?;
    let event = timeout(Duration::from_secs(5), rx.recv())
        .await
        .context("等待自定义事件超时")?
        .context("事件通道关闭")?;
    assert!(
        event.event_type.contains("Process.HighTemperature"),
        "事件类型应为在线新增的自定义类型: {:?}",
        event.event_type
    );
    let extras: std::collections::HashMap<_, _> = event.extra_fields.iter().cloned().collect();
    assert!(
        extras
            .get("CurrentValue")
            .is_some_and(|value| value.starts_with("42")),
        "CurrentValue 应由模板生成: {extras:?}"
    );

    // 在线修改显示名并新增字段：数据类型节点与规则同步更新，无需重建。
    std::fs::write(&points_file, &v2)?;
    let applied = wait_for_line(&mut logs, "[ConfigReload]", "点位配置已增量应用").await?;
    assert!(applied.contains("会话与订阅保持"), "{applied}");
    let attr = client
        .read_attribute(&event_type_node, ua::AttributeId::DISPLAYNAME_T)
        .await?;
    assert_eq!(
        attr.value()
            .and_then(|variant| variant.to_scalar::<ua::LocalizedText>())
            .and_then(|value| value.text().as_str().map(str::to_owned)),
        Some("High Temperature v2".to_owned()),
        "EventType DisplayName 应在线更新"
    );
    let (parents, _) = client
        .browse(
            &ua::BrowseDescription::default()
                .with_node_id(&event_type_node)
                .with_reference_type_id(&ua::NodeId::ns0(UA_NS0ID_HASSUBTYPE))
                .with_browse_direction(&ua::BrowseDirection::INVERSE)
                .with_include_subtypes(true),
        )
        .await?;
    let parent_ids = parents
        .iter()
        .map(|reference| reference.node_id().node_id().clone())
        .collect::<Vec<_>>();
    assert_eq!(
        parent_ids,
        vec![ua::NodeId::ns0(UA_NS0ID_AUDITEVENTTYPE)],
        "EventType 父类型引用应在线切换到 AuditEventType"
    );
    drop(events);
    let (tx, mut rx) = mpsc::unbounded_channel();
    let options = EventOptions {
        extra_fields: vec!["CurrentValue".into(), "LimitLabel".into()],
        ..EventOptions::default()
    };
    let _events = EventSession::start(&client, &process, tx, options).await?;
    write_typed_value(&client, &temperature, "45").await?;
    let event = timeout(Duration::from_secs(5), rx.recv())
        .await
        .context("等待更新后自定义事件超时")?
        .context("事件通道关闭")?;
    let extras: std::collections::HashMap<_, _> = event.extra_fields.iter().cloned().collect();
    assert_eq!(extras.get("LimitLabel").map(String::as_str), Some("hot"));
    assert!(
        extras
            .get("CurrentValue")
            .is_some_and(|value| value.starts_with("45")),
        "更新后事件字段应携带新值: {extras:?}"
    );

    // 同时删除规则与自定义 EventType：节点删除后 X 浏览读应失败。
    std::fs::write(&points_file, POINTS_INITIAL)?;
    let applied = wait_for_line(&mut logs, "[ConfigReload]", "点位配置已增量应用").await?;
    assert!(applied.contains("会话与订阅保持"), "{applied}");
    let deleted = client
        .read_attribute(&event_type_node, ua::AttributeId::DISPLAYNAME_T)
        .await?;
    assert!(
        deleted.status().is_some_and(|status| !status.is_good()),
        "删除自定义 EventType 后节点应不存在，实际状态: {:?}",
        deleted.status()
    );

    let _ = client.disconnect().await;
    let _ = server.kill();
    let _ = server.wait();
    Ok(())
}

/// 自定义 EventType 继承配置内父类型：子类型先于父类型新增、在线切换父类型均增量应用。
#[tokio::test]
async fn inherited_event_type_hot_reloads_incrementally() -> Result<()> {
    let port = free_port()?;
    let endpoint = format!("opc.tcp://127.0.0.1:{port}");
    let parent_config = |id: &str, tag_field: &str| {
        format!(
            r#"[[event_types]]
id = "{id}"
display_name = "{id}"
fields = [
  {{ name = "CurrentValue", data_type = "double" }},
  {{ name = "{tag_field}", data_type = "string" }},
]
"#
        )
    };
    let with_inheritance = |secondary: bool, tag_field: &str, tag_value: &str| {
        let secondary_block = if secondary {
            parent_config("Process.SecondaryAlarm", "Region")
        } else {
            String::new()
        };
        let parent = if secondary {
            "Process.SecondaryAlarm"
        } else {
            "Process.BaseAlarm"
        };
        format!(
            r#"{POINTS_INITIAL}

[[event_types]]
id = "Process.Derived"
super_type = "{parent}"
display_name = "Derived"
fields = []

{base}
{secondary_block}
[[events]]
id = "DerivedTemperatureHigh"
display_name = "Derived Temperature High"
source = "Process"
point = "Temperature"
condition = "above"
threshold = 30.0
severity = 700
message = "Derived temperature alarm"
event_type = "Process.Derived"
fields = {{ CurrentValue = "{{value}}", {tag_field} = "{tag_value}" }}
"#,
            base = parent_config("Process.BaseAlarm", "BaseTag"),
        )
    };
    let v1 = with_inheritance(false, "BaseTag", "base");
    let v2 = with_inheritance(true, "Region", "secondary");
    let config = TempConfig::write(port, &common::server_toml(port), POINTS_INITIAL)?;
    let points_file = config.dir().join("config").join("points.toml");
    let (mut server, mut logs) = spawn_server_capture(config.dir())?;

    let client = wait_connectable(&endpoint).await?;
    let ns = resolve_namespace(&client, "urn:dtsp:opcua:lab").await?;
    let process = ua::NodeId::string(ns, "Process");
    let temperature = ua::NodeId::string(ns, "Temperature");
    let child_node = ua::NodeId::string(ns, "Process.Derived");
    let base_node = ua::NodeId::string(ns, "Process.BaseAlarm");
    let secondary_node = ua::NodeId::string(ns, "Process.SecondaryAlarm");

    // 子类型配置排在父类型之前，在线新增时仍应按依赖先注册父类型。
    std::fs::write(&points_file, &v1)?;
    let applied = wait_for_line(&mut logs, "[ConfigReload]", "点位配置已增量应用").await?;
    assert!(applied.contains("会话与订阅保持"), "{applied}");

    let (parents, _) = client
        .browse(
            &ua::BrowseDescription::default()
                .with_node_id(&child_node)
                .with_reference_type_id(&ua::NodeId::ns0(UA_NS0ID_HASSUBTYPE))
                .with_browse_direction(&ua::BrowseDirection::INVERSE)
                .with_include_subtypes(true),
        )
        .await?;
    assert_eq!(
        parents
            .iter()
            .map(|reference| reference.node_id().node_id().clone())
            .collect::<Vec<_>>(),
        vec![base_node.clone()]
    );

    let (tx, mut rx) = mpsc::unbounded_channel();
    let options = EventOptions {
        extra_fields: vec!["CurrentValue".into(), "BaseTag".into()],
        ..EventOptions::default()
    };
    let events = EventSession::start(&client, &process, tx, options).await?;
    write_typed_value(&client, &temperature, "42").await?;
    let event = timeout(Duration::from_secs(5), rx.recv())
        .await
        .context("等待继承事件超时")?
        .context("事件通道关闭")?;
    let extras: std::collections::HashMap<_, _> = event.extra_fields.iter().cloned().collect();
    assert_eq!(extras.get("BaseTag").map(String::as_str), Some("base"));
    assert!(
        extras
            .get("CurrentValue")
            .is_some_and(|value| value.starts_with("42")),
        "继承字段 CurrentValue 应携带模板值: {extras:?}"
    );

    // 在线新增另一个父类型并把子类型切换过去，父引用与继承字段同步更新。
    std::fs::write(&points_file, &v2)?;
    let applied = wait_for_line(&mut logs, "[ConfigReload]", "点位配置已增量应用").await?;
    assert!(applied.contains("会话与订阅保持"), "{applied}");
    let (parents, _) = client
        .browse(
            &ua::BrowseDescription::default()
                .with_node_id(&child_node)
                .with_reference_type_id(&ua::NodeId::ns0(UA_NS0ID_HASSUBTYPE))
                .with_browse_direction(&ua::BrowseDirection::INVERSE)
                .with_include_subtypes(true),
        )
        .await?;
    assert_eq!(
        parents
            .iter()
            .map(|reference| reference.node_id().node_id().clone())
            .collect::<Vec<_>>(),
        vec![secondary_node]
    );

    drop(events);
    let (tx, mut rx) = mpsc::unbounded_channel();
    let options = EventOptions {
        extra_fields: vec!["CurrentValue".into(), "Region".into()],
        ..EventOptions::default()
    };
    let _events = EventSession::start(&client, &process, tx, options).await?;
    write_typed_value(&client, &temperature, "25").await?;
    tokio::time::sleep(Duration::from_millis(200)).await;
    write_typed_value(&client, &temperature, "45").await?;
    let event = timeout(Duration::from_secs(5), rx.recv())
        .await
        .context("等待切换父类型后事件超时")?
        .context("事件通道关闭")?;
    let extras: std::collections::HashMap<_, _> = event.extra_fields.iter().cloned().collect();
    assert_eq!(extras.get("Region").map(String::as_str), Some("secondary"));
    assert!(
        extras
            .get("CurrentValue")
            .is_some_and(|value| value.starts_with("45")),
        "切换父类型后继承字段应生效: {extras:?}"
    );

    let _ = client.disconnect().await;
    let _ = server.kill();
    let _ = server.wait();
    Ok(())
}

/// `[history].enabled` 开关增量热重载：在线开启/关闭历史并刷新点位 Historizing，不重建。
#[tokio::test]
async fn history_enabled_toggle_hot_reloads_incrementally() -> Result<()> {
    let port = free_port()?;
    let endpoint = format!("opc.tcp://127.0.0.1:{port}");
    let disabled = r#"[[objects]]
id = "Process"
browse_name = "Process"
display_name = "DTSP Process"

[[points]]
id = "Temperature"
parent = "Process"
browse_name = "Temperature"
display_name = "Temperature"
data_type = "double"
initial_value = 25.0
access = "read_write"
history = true

[history]
enabled = false
capacity = 8
"#;
    let enabled = disabled.replace("enabled = false", "enabled = true");
    let config = TempConfig::write(port, &common::server_toml(port), disabled)?;
    let points_file = config.dir().join("config").join("points.toml");
    let (mut server, mut logs) = spawn_server_capture(config.dir())?;

    let client = wait_connectable(&endpoint).await?;
    let ns = resolve_namespace(&client, "urn:dtsp:opcua:lab").await?;
    let temperature = ua::NodeId::string(ns, "Temperature");
    assert!(
        !read_historizing(&client, &temperature).await?,
        "初始 [history].enabled = false 时不应标记 Historizing"
    );
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .context("系统时间早于 epoch")?
        .as_nanos() as i128;
    let start = ua::DateTime::try_from_unix_timestamp_nanos(now - 60_000_000_000)
        .context("构造 HistoryRead 起始时间失败")?;
    let end = ua::DateTime::try_from_unix_timestamp_nanos(now + 60_000_000_000)
        .context("构造 HistoryRead 结束时间失败")?;
    {
        let mut history_client = open62541::Client::new(&endpoint)?;
        assert!(
            read_raw_history(&mut history_client, &temperature, &start, &end, 0).is_err(),
            "关闭历史时 HistoryRead 应返回错误"
        );
        history_client.disconnect();
    }

    // 关闭 → 开启：不重建 Server，Historizing 在线变为 true，后续写入可读回。
    std::fs::write(&points_file, &enabled)?;
    let applied = wait_for_line(
        &mut logs,
        "[ConfigReload]",
        "点位配置已增量应用（+0 -0 ~0）",
    )
    .await?;
    assert!(applied.contains("会话与订阅保持"), "{applied}");
    assert!(
        read_historizing(&client, &temperature).await?,
        "开启历史后 Historizing 应在线变为 true"
    );
    write_typed_value(&client, &temperature, "31").await?;
    write_typed_value(&client, &temperature, "32").await?;
    {
        let mut history_client = open62541::Client::new(&endpoint)?;
        let values = read_raw_history(&mut history_client, &temperature, &start, &end, 0)?;
        let doubles: Vec<f64> = values
            .iter()
            .filter_map(|value| value.value())
            .filter_map(|variant| variant.to_scalar::<ua::Double>())
            .map(|value| value.value())
            .collect();
        assert!(
            doubles.ends_with(&[31.0, 32.0]),
            "在线开启历史后的写入应可读回: {doubles:?}"
        );
        history_client.disconnect();
    }

    // 开启 → 关闭：在线关闭后 Historizing 变为 false，HistoryRead 恢复不支持。
    std::fs::write(&points_file, disabled)?;
    let applied = wait_for_line(
        &mut logs,
        "[ConfigReload]",
        "点位配置已增量应用（+0 -0 ~0）",
    )
    .await?;
    assert!(applied.contains("会话与订阅保持"), "{applied}");
    assert!(
        !read_historizing(&client, &temperature).await?,
        "关闭历史后 Historizing 应在线变为 false"
    );
    {
        let mut history_client = open62541::Client::new(&endpoint)?;
        assert!(
            read_raw_history(&mut history_client, &temperature, &start, &end, 0).is_err(),
            "在线关闭历史后 HistoryRead 应返回错误"
        );
        history_client.disconnect();
    }

    let _ = client.disconnect().await;
    let _ = server.kill();
    let _ = server.wait();
    Ok(())
}

/// 点位增量热重载：父对象引用与类型定义引用在线更新，节点与订阅保持。
#[tokio::test]
async fn point_parent_and_type_hot_reloads_incrementally() -> Result<()> {
    let port = free_port()?;
    let endpoint = format!("opc.tcp://127.0.0.1:{port}");
    let initial = r#"[[objects]]
id = "Process"
browse_name = "Process"
display_name = "DTSP Process"

[[objects]]
id = "Other"
browse_name = "Other"
display_name = "Other"

[[variable_types]]
id = "TemperatureType"
display_name = "TemperatureType"
data_type = "double"

[[points]]
id = "Temperature"
parent = "Process"
browse_name = "Temperature"
display_name = "Temperature"
data_type = "double"
initial_value = 25.0
access = "read_write"
"#;
    let updated = r#"[[objects]]
id = "Process"
browse_name = "Process"
display_name = "DTSP Process"

[[objects]]
id = "Other"
browse_name = "Other"
display_name = "Other"

[[variable_types]]
id = "TemperatureType"
display_name = "TemperatureType"
data_type = "double"

[[points]]
id = "Temperature"
parent = "Other"
type_definition = "TemperatureType"
browse_name = "Temperature"
display_name = "Temperature"
data_type = "double"
initial_value = 25.0
access = "read_write"
"#;
    let config = TempConfig::write(port, &common::server_toml(port), initial)?;
    let points_file = config.dir().join("config").join("points.toml");
    let (mut server, mut logs) = spawn_server_capture(config.dir())?;

    let client = wait_connectable(&endpoint).await?;
    let ns = resolve_namespace(&client, "urn:dtsp:opcua:lab").await?;
    let temperature = ua::NodeId::string(ns, "Temperature");

    std::fs::write(&points_file, updated)?;
    let applied = wait_for_line(
        &mut logs,
        "[ConfigReload]",
        "点位配置已增量应用（+0 -0 ~1）",
    )
    .await?;
    assert!(applied.contains("会话与订阅保持"), "{applied}");

    let tree = browse_tree(&client, ua::NodeId::ns0(85), ns, MAX_BROWSE_DEPTH).await?;
    let process = tree
        .iter()
        .find(|node| node.browse_name.ends_with("Process"))
        .context("Process 对象应存在")?;
    assert!(
        !process
            .children
            .iter()
            .any(|node| node.browse_name.ends_with("Temperature")),
        "Temperature 应已移出 Process"
    );
    let other = tree
        .iter()
        .find(|node| node.browse_name.ends_with("Other"))
        .context("Other 对象应存在")?;
    assert!(
        other
            .children
            .iter()
            .any(|node| node.browse_name.ends_with("Temperature")),
        "Temperature 应已移到 Other 下"
    );
    assert_eq!(read_typed_value(&client, &temperature).await?, "25.000");

    let (references, _) = client
        .browse(
            &ua::BrowseDescription::default()
                .with_node_id(&temperature)
                .with_reference_type_id(&ua::NodeId::ns0(UA_NS0ID_HASTYPEDEFINITION)),
        )
        .await?;
    assert_eq!(references.len(), 1, "点位应只有一条 TypeDefinition 引用");
    assert_eq!(
        references[0].node_id().node_id().clone(),
        ua::NodeId::string(ns, "TemperatureType"),
        "TypeDefinition 应已更新为 TemperatureType"
    );

    let _ = server.kill();
    let _ = server.wait();
    Ok(())
}

/// 历史配置增量热重载：点位历史开关、全局容量/保留参数在线生效且历史数据保留。
#[tokio::test]
async fn history_config_hot_reloads_incrementally() -> Result<()> {
    let port = free_port()?;
    let endpoint = format!("opc.tcp://127.0.0.1:{port}");
    let initial = r#"[[objects]]
id = "Process"
browse_name = "Process"
display_name = "DTSP Process"

[[points]]
id = "Temperature"
parent = "Process"
browse_name = "Temperature"
display_name = "Temperature"
data_type = "double"
initial_value = 25.0
access = "read_write"
history = false

[history]
capacity = 8
"#;
    let updated = r#"[[objects]]
id = "Process"
browse_name = "Process"
display_name = "DTSP Process"

[[points]]
id = "Temperature"
parent = "Process"
browse_name = "Temperature"
display_name = "Temperature"
data_type = "double"
initial_value = 25.0
access = "read_write"
history = true

[history]
capacity = 16
retention_secs = 3600
"#;
    let config = TempConfig::write(port, &common::server_toml(port), initial)?;
    let points_file = config.dir().join("config").join("points.toml");
    let (mut server, mut logs) = spawn_server_capture(config.dir())?;

    let client = wait_connectable(&endpoint).await?;
    let ns = resolve_namespace(&client, "urn:dtsp:opcua:lab").await?;
    let temperature = ua::NodeId::string(ns, "Temperature");
    let initial_attr = client
        .read_attribute(&temperature, ua::AttributeId::HISTORIZING_T)
        .await?;
    assert_eq!(
        initial_attr
            .value()
            .and_then(|variant| variant.to_scalar::<ua::Boolean>())
            .map(|value| value.value()),
        Some(false),
        "初始不记录历史"
    );

    std::fs::write(&points_file, updated)?;
    let applied = wait_for_line(
        &mut logs,
        "[ConfigReload]",
        "点位配置已增量应用（+0 -0 ~1）",
    )
    .await?;
    assert!(applied.contains("会话与订阅保持"), "{applied}");

    let attr = client
        .read_attribute(&temperature, ua::AttributeId::HISTORIZING_T)
        .await?;
    assert_eq!(
        attr.value()
            .and_then(|variant| variant.to_scalar::<ua::Boolean>())
            .map(|value| value.value()),
        Some(true),
        "开启历史后 Historizing 应在线变为 true"
    );

    write_typed_value(&client, &temperature, "31").await?;
    write_typed_value(&client, &temperature, "32").await?;
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .context("系统时间早于 epoch")?
        .as_nanos() as i128;
    let start = ua::DateTime::try_from_unix_timestamp_nanos(now - 60_000_000_000)
        .context("构造 HistoryRead 起始时间失败")?;
    let end = ua::DateTime::try_from_unix_timestamp_nanos(now + 60_000_000_000)
        .context("构造 HistoryRead 结束时间失败")?;
    let mut history_client = open62541::Client::new(&endpoint)?;
    let values = read_raw_history(&mut history_client, &temperature, &start, &end, 0)?;
    history_client.disconnect();
    let doubles: Vec<f64> = values
        .iter()
        .filter_map(|value| value.value())
        .filter_map(|variant| variant.to_scalar::<ua::Double>())
        .map(|value| value.value())
        .collect();
    assert!(
        doubles.ends_with(&[31.0, 32.0]),
        "开启历史后的写入应可读回: {doubles:?}"
    );

    // 仅调整全局历史参数：增量应用不重建，已有历史窗口保留。
    let adjusted = updated.replace("capacity = 16", "capacity = 24");
    std::fs::write(&points_file, &adjusted)?;
    let applied = wait_for_line(
        &mut logs,
        "[ConfigReload]",
        "点位配置已增量应用（+0 -0 ~0）",
    )
    .await?;
    assert!(applied.contains("对象 +0 -0 ~0"), "{applied}");
    assert!(applied.contains("会话与订阅保持"), "{applied}");
    assert_eq!(read_typed_value(&client, &temperature).await?, "32.000");

    // 历史 SQLite 路径不可打开：在线拒绝本次变更，旧配置、历史窗口与会话订阅保持，不重建 Server。
    let blocked_path = config.dir().join("config").join("blocked-history.sqlite3");
    std::fs::create_dir_all(&blocked_path)?;
    let blocked = adjusted.replace(
        "retention_secs = 3600",
        "retention_secs = 3600\nsqlite_path = \"blocked-history.sqlite3\"",
    );
    assert!(
        blocked.contains("blocked-history.sqlite3"),
        "测试配置替换失败"
    );
    std::fs::write(&points_file, &blocked)?;
    let rejected = wait_for_line(&mut logs, "[ConfigReload]", "拒绝 points.toml 变更").await?;
    assert!(
        rejected.contains("初始化历史存储失败"),
        "历史存储不可用应作为配置拒绝: {rejected}"
    );
    assert!(server.try_wait()?.is_none(), "配置被拒绝后进程不应退出");
    assert_eq!(
        read_typed_value(&client, &temperature).await?,
        "32.000",
        "被拒绝的历史配置不应影响既有点位"
    );
    let attr = client
        .read_attribute(&temperature, ua::AttributeId::HISTORIZING_T)
        .await?;
    assert_eq!(
        attr.value()
            .and_then(|variant| variant.to_scalar::<ua::Boolean>())
            .map(|value| value.value()),
        Some(true),
        "被拒绝的历史配置不应回滚旧历史开关"
    );
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .context("系统时间早于 epoch")?
        .as_nanos() as i128;
    let start = ua::DateTime::try_from_unix_timestamp_nanos(now - 60_000_000_000)
        .context("构造 HistoryRead 起始时间失败")?;
    let end = ua::DateTime::try_from_unix_timestamp_nanos(now + 60_000_000_000)
        .context("构造 HistoryRead 结束时间失败")?;
    let mut history_client = open62541::Client::new(&endpoint)?;
    let values = read_raw_history(&mut history_client, &temperature, &start, &end, 0)?;
    history_client.disconnect();
    let doubles: Vec<f64> = values
        .iter()
        .filter_map(|value| value.value())
        .filter_map(|variant| variant.to_scalar::<ua::Double>())
        .map(|value| value.value())
        .collect();
    assert!(
        doubles.ends_with(&[31.0, 32.0]),
        "被拒绝的历史配置不应丢失已记录的历史样本: {doubles:?}"
    );

    let _ = server.kill();
    let _ = server.wait();
    Ok(())
}

/// 已有对象增量热重载：DisplayName/Description、父对象引用与类型定义引用在线更新。
#[tokio::test]
async fn object_metadata_and_parent_update_hot_reloads_incrementally() -> Result<()> {
    let port = free_port()?;
    let endpoint = format!("opc.tcp://127.0.0.1:{port}");
    let initial = format!(
        r#"{POINTS_INITIAL}

[[objects]]
id = "Other"
browse_name = "Other"
display_name = "Other"
"#
    );
    let updated = format!(
        r#"{POINTS_INITIAL}

[[objects]]
id = "Other"
browse_name = "Other"
display_name = "Other"

[[objects]]
id = "Process"
parent = "Other"
type_definition = "i=61"
browse_name = "Process"
display_name = "主流程"
description = "更新后的描述"
"#
    );
    // POINTS_INITIAL 自带同 ID 的 Process 定义，先构造不含旧定义的新配置。
    let updated = updated.replace(
        r#"[[objects]]
id = "Process"
browse_name = "Process"
display_name = "DTSP Process"
"#,
        "",
    );
    let config = TempConfig::write(port, &common::server_toml(port), &initial)?;
    let points_file = config.dir().join("config").join("points.toml");
    let (mut server, mut logs) = spawn_server_capture(config.dir())?;

    let client = wait_connectable(&endpoint).await?;
    let ns = resolve_namespace(&client, "urn:dtsp:opcua:lab").await?;
    let process = ua::NodeId::string(ns, "Process");
    let temperature = ua::NodeId::string(ns, "Temperature");

    std::fs::write(&points_file, &updated)?;
    let applied = wait_for_line(&mut logs, "[ConfigReload]", "对象 +0 -0 ~1").await?;
    assert!(applied.contains("（+0 -0 ~0）"), "{applied}");
    assert!(applied.contains("会话与订阅保持"), "{applied}");

    let display_name = client
        .read_attribute(&process, ua::AttributeId::DISPLAYNAME_T)
        .await?
        .value()
        .and_then(|variant| variant.to_scalar::<ua::LocalizedText>())
        .context("DisplayName 应为 LocalizedText")?
        .text()
        .as_str()
        .context("DisplayName 文本非法")?
        .to_owned();
    assert_eq!(display_name, "主流程");
    let description_node = ua::NodeId::string(ns, "Process.__meta.Description");
    assert_eq!(
        read_typed_value(&client, &description_node).await?,
        "更新后的描述"
    );

    let tree = browse_tree(&client, ua::NodeId::ns0(85), ns, MAX_BROWSE_DEPTH).await?;
    assert!(
        !tree
            .iter()
            .any(|node| node.browse_name.ends_with("Process")),
        "Process 应已移到 Other 下"
    );
    let other = tree
        .iter()
        .find(|node| node.browse_name.ends_with("Other"))
        .context("Other 对象应存在")?;
    let moved = other
        .children
        .iter()
        .find(|node| node.browse_name.ends_with("Process"))
        .context("Other 下应挂载 Process")?;
    assert!(
        moved
            .children
            .iter()
            .any(|c| c.browse_name.ends_with("Temperature")),
        "移动父对象后子点位关系应保留"
    );
    assert_eq!(read_typed_value(&client, &temperature).await?, "25.000");

    let (references, _) = client
        .browse(
            &ua::BrowseDescription::default()
                .with_node_id(&process)
                .with_reference_type_id(&ua::NodeId::ns0(UA_NS0ID_HASTYPEDEFINITION)),
        )
        .await?;
    assert_eq!(references.len(), 1, "对象应只有一条 TypeDefinition 引用");
    assert_eq!(
        references[0].node_id().node_id().clone(),
        ua::NodeId::ns0(UA_NS0ID_FOLDERTYPE),
        "TypeDefinition 应已更新为 FolderType"
    );

    let _ = server.kill();
    let _ = server.wait();
    Ok(())
}

/// 非事件源对象 BrowseName 变更：同 NodeId 重建节点，子对象/点位、View 引用与原订阅保持。
#[tokio::test]
async fn object_browse_name_change_hot_reloads_incrementally() -> Result<()> {
    tokio::task::LocalSet::new()
        .run_until(Box::pin(
            object_browse_name_change_hot_reloads_incrementally_inner(),
        ))
        .await
}

async fn object_browse_name_change_hot_reloads_incrementally_inner() -> Result<()> {
    let port = free_port()?;
    let endpoint = format!("opc.tcp://127.0.0.1:{port}");
    let base = format!(
        r#"{POINTS_INITIAL}

[[object_types]]
id = "ProcessType"
display_name = "Process Type"
members = [
  {{ browse_name = "Setpoint", display_name = "Setpoint", data_type = "double" }},
]

[[objects]]
id = "Stage"
parent = "Process"
browse_name = "Stage"
display_name = "Stage"
description = "阶段描述"

[[views]]
id = "ProcessView"
display_name = "Process View"
nodes = ["Process"]
"#
    );
    let initial = base
        .replace(
            "id = \"Process\"\nbrowse_name = \"Process\"\n",
            "id = \"Process\"\nbrowse_name = \"Process\"\ntype_definition = \"ProcessType\"\n",
        )
        .replace(
            "display_name = \"DTSP Process\"\n",
            "display_name = \"DTSP Process\"\ndescription = \"旧对象描述\"\n",
        );
    let updated = initial
        .replace(
            "browse_name = \"Process\"",
            "browse_name = \"ProcessRenamed\"",
        )
        .replace(
            "display_name = \"DTSP Process\"",
            "display_name = \"主流程重命名\"",
        )
        .replace(
            "description = \"旧对象描述\"",
            "description = \"新对象描述\"",
        );
    assert!(initial.contains("description = \"旧对象描述\""));
    assert!(updated.contains("browse_name = \"ProcessRenamed\""));

    let config = TempConfig::write(port, &common::server_toml(port), &initial)?;
    let points_file = config.dir().join("config").join("points.toml");
    let (mut server, mut logs) = spawn_server_capture(config.dir())?;

    let client = wait_connectable(&endpoint).await?;
    let ns = resolve_namespace(&client, "urn:dtsp:opcua:lab").await?;
    let process = ua::NodeId::string(ns, "Process");
    let temperature = ua::NodeId::string(ns, "Temperature");
    let stage = ua::NodeId::string(ns, "Stage");
    let view = ua::NodeId::string(ns, "ProcessView");
    assert_eq!(
        read_browse_name_text(&client, &process).await?.as_deref(),
        Some("Process")
    );

    let (tx, mut rx) = mpsc::unbounded_channel();
    let _subscription = SubscriptionSession::start(
        &client,
        &[("Temperature".to_owned(), temperature.clone())],
        tx,
        SubscriptionOptions::default(),
    )
    .await?;

    std::fs::write(&points_file, &updated)?;
    let applied = wait_for_line(&mut logs, "[ConfigReload]", "对象 +0 -0 ~1").await?;
    assert!(applied.contains("（+0 -0 ~0）"), "{applied}");
    assert!(applied.contains("会话与订阅保持"), "{applied}");

    assert_eq!(
        read_browse_name_text(&client, &process).await?.as_deref(),
        Some("ProcessRenamed"),
        "对象 BrowseName 应在线更新"
    );
    let display_name = client
        .read_attribute(&process, ua::AttributeId::DISPLAYNAME_T)
        .await?
        .value()
        .and_then(|variant| variant.to_scalar::<ua::LocalizedText>())
        .context("DisplayName 应为 LocalizedText")?
        .text()
        .as_str()
        .context("DisplayName 文本非法")?
        .to_owned();
    assert_eq!(display_name, "主流程重命名");
    let description_node = ua::NodeId::string(ns, "Process.__meta.Description");
    assert_eq!(
        read_typed_value(&client, &description_node).await?,
        "新对象描述"
    );

    let tree = browse_tree(&client, ua::NodeId::ns0(85), ns, MAX_BROWSE_DEPTH).await?;
    assert!(
        !tree
            .iter()
            .any(|node| node.browse_name.ends_with("Process")),
        "旧 BrowseName 不应仍在对象树中"
    );
    let renamed = tree
        .iter()
        .find(|node| node.browse_name.ends_with("ProcessRenamed"))
        .context("重命名后的 Process 对象应存在")?;
    assert!(
        renamed
            .children
            .iter()
            .any(|child| child.browse_name.ends_with("Stage")),
        "重建后子对象关系应保留"
    );
    assert!(
        renamed
            .children
            .iter()
            .any(|child| child.browse_name.ends_with("Temperature")),
        "重建后子点位关系应保留"
    );
    assert!(
        renamed
            .children
            .iter()
            .any(|child| child.browse_name.ends_with("Setpoint")),
        "重建后对象类型成员子节点应保留"
    );
    assert_eq!(
        read_typed_value(&client, &ua::NodeId::string(ns, "Stage.__meta.Description"),).await?,
        "阶段描述",
        "子对象及其属性不应随父对象重建丢失"
    );
    assert_eq!(read_typed_value(&client, &temperature).await?, "25.000");

    let (view_refs, _) = client
        .browse(
            &ua::BrowseDescription::default()
                .with_node_id(&view)
                .with_reference_type_id(&ua::NodeId::ns0(open62541_sys::UA_NS0ID_ORGANIZES))
                .with_browse_direction(&ua::BrowseDirection::FORWARD)
                .with_include_subtypes(false),
        )
        .await?;
    assert!(
        view_refs
            .iter()
            .any(|reference| reference.node_id().node_id() == &process),
        "View 对对象的 Organizes 引用应恢复"
    );
    let (type_refs, _) = client
        .browse(
            &ua::BrowseDescription::default()
                .with_node_id(&process)
                .with_reference_type_id(&ua::NodeId::ns0(UA_NS0ID_HASTYPEDEFINITION))
                .with_browse_direction(&ua::BrowseDirection::FORWARD)
                .with_include_subtypes(false),
        )
        .await?;
    assert_eq!(type_refs.len(), 1, "对象应只有一条 TypeDefinition 引用");
    assert_eq!(
        type_refs[0].node_id().node_id().clone(),
        ua::NodeId::string(ns, "ProcessType")
    );
    let (stage_parent_refs, _) = client
        .browse(
            &ua::BrowseDescription::default()
                .with_node_id(&process)
                .with_reference_type_id(&ua::NodeId::ns0(open62541_sys::UA_NS0ID_ORGANIZES))
                .with_browse_direction(&ua::BrowseDirection::FORWARD)
                .with_include_subtypes(false),
        )
        .await?;
    assert!(
        stage_parent_refs
            .iter()
            .any(|reference| reference.node_id().node_id() == &stage),
        "子对象父引用应恢复"
    );

    write_typed_value(&client, &temperature, "33.0").await?;
    let received = timeout(Duration::from_secs(5), async {
        while let Some(update) = rx.recv().await {
            if let Some(value) = update.value
                && value.starts_with("33")
            {
                return true;
            }
        }
        false
    })
    .await
    .context("等待订阅通知超时")?;
    assert!(received, "对象重建后子点位原订阅应继续收到更新");

    let _ = server.kill();
    let _ = server.wait();
    Ok(())
}

/// 事件源对象与点位 BrowseName 变更：原位替换节点，不重建节点/订阅，事件与数据监控项保持。
#[tokio::test]
async fn event_source_and_point_browse_name_changes_hot_reload_incrementally() -> Result<()> {
    tokio::task::LocalSet::new()
        .run_until(Box::pin(
            event_source_and_point_browse_name_changes_hot_reload_incrementally_inner(),
        ))
        .await
}

async fn event_source_and_point_browse_name_changes_hot_reload_incrementally_inner() -> Result<()> {
    let port = free_port()?;
    let endpoint = format!("opc.tcp://127.0.0.1:{port}");
    let with_event = format!(
        r#"{POINTS_INITIAL}

[[events]]
id = "High"
display_name = "High"
source = "Process"
point = "Temperature"
condition = "above"
threshold = 30.0
severity = 600
message = "High temperature"
"#
    );
    let renamed = with_event
        .replace(
            "id = \"Process\"\nbrowse_name = \"Process\"",
            "id = \"Process\"\nbrowse_name = \"ProcessRenamed\"",
        )
        .replace(
            "id = \"Temperature\"\nparent = \"Process\"\nbrowse_name = \"Temperature\"",
            "id = \"Temperature\"\nparent = \"Process\"\nbrowse_name = \"TemperatureRenamed\"",
        );
    let event_removed = POINTS_INITIAL
        .replace(
            "id = \"Process\"\nbrowse_name = \"Process\"",
            "id = \"Process\"\nbrowse_name = \"ProcessRenamed\"",
        )
        .replace(
            "id = \"Temperature\"\nparent = \"Process\"\nbrowse_name = \"Temperature\"",
            "id = \"Temperature\"\nparent = \"Process\"\nbrowse_name = \"TemperatureRenamed\"",
        );
    let renamed_again = event_removed
        .replace(
            "id = \"Process\"\nbrowse_name = \"ProcessRenamed\"",
            "id = \"Process\"\nbrowse_name = \"ProcessFinal\"",
        )
        .replace(
            "browse_name = \"TemperatureRenamed\"",
            "browse_name = \"TemperatureFinal\"",
        );
    assert!(renamed.contains("browse_name = \"ProcessRenamed\""));
    assert!(renamed.contains("browse_name = \"TemperatureRenamed\""));
    assert!(renamed_again.contains("browse_name = \"ProcessFinal\""));

    let config = TempConfig::write(port, &common::server_toml(port), &with_event)?;
    let points_file = config.dir().join("config").join("points.toml");
    let (mut server, mut logs) = spawn_server_capture(config.dir())?;

    let client = wait_connectable(&endpoint).await?;
    let ns = resolve_namespace(&client, "urn:dtsp:opcua:lab").await?;
    let process = ua::NodeId::string(ns, "Process");
    let temperature = ua::NodeId::string(ns, "Temperature");

    let (sub_tx, mut sub_rx) = mpsc::unbounded_channel();
    let _subscription = SubscriptionSession::start(
        &client,
        &[("Temperature".to_owned(), temperature.clone())],
        sub_tx,
        SubscriptionOptions::default(),
    )
    .await?;
    let (event_tx, mut event_rx) = mpsc::unbounded_channel();
    let _events = EventSession::start(&client, &process, event_tx, EventOptions::default()).await?;

    // 初始事件监控项正常产生事件，作为重命名后的对照。
    write_typed_value(&client, &temperature, "42").await?;
    let event = timeout(Duration::from_secs(5), event_rx.recv())
        .await
        .context("等待重命名前的事件超时")?
        .context("事件通道关闭")?;
    assert!(
        event.message.contains("High temperature"),
        "重命名前事件消息异常: {:?}",
        event.message
    );

    // 同时修改事件源对象与点位 BrowseName：会话、数据订阅与事件监控项均不重建。
    std::fs::write(&points_file, &renamed)?;
    let applied = wait_for_line(&mut logs, "[ConfigReload]", "点位配置已增量应用").await?;
    assert!(applied.contains("会话与订阅保持"), "{applied}");

    assert_eq!(
        read_browse_name_text(&client, &process).await?.as_deref(),
        Some("ProcessRenamed"),
        "事件源对象 BrowseName 应在线更新"
    );
    assert_eq!(
        read_browse_name_text(&client, &temperature)
            .await?
            .as_deref(),
        Some("TemperatureRenamed"),
        "点位 BrowseName 应在线更新"
    );
    let (children, _) = client
        .browse(
            &ua::BrowseDescription::default()
                .with_node_id(&process)
                .with_reference_type_id(&ua::NodeId::ns0(open62541_sys::UA_NS0ID_HASCOMPONENT))
                .with_browse_direction(&ua::BrowseDirection::FORWARD)
                .with_include_subtypes(false),
        )
        .await?;
    assert!(
        children.iter().any(|reference| {
            reference.node_id().node_id() == &temperature
                && reference.browse_name().name().as_str() == Some("TemperatureRenamed")
        }),
        "对象到点位的 HasComponent 引用应按新 BrowseName 恢复"
    );
    let (parents, _) = client
        .browse(
            &ua::BrowseDescription::default()
                .with_node_id(&temperature)
                .with_reference_type_id(&ua::NodeId::ns0(open62541_sys::UA_NS0ID_HASCOMPONENT))
                .with_browse_direction(&ua::BrowseDirection::INVERSE)
                .with_include_subtypes(false),
        )
        .await?;
    assert!(
        parents
            .iter()
            .any(|reference| reference.node_id().node_id() == &process),
        "点位到对象的反向父引用应保留"
    );
    assert_eq!(read_typed_value(&client, &temperature).await?, "42.000");

    // 先降到阈值下等待事件轮询复位上升沿，再升到 45 触发重命名后的第一个事件。
    write_typed_value(&client, &temperature, "20").await?;
    tokio::time::sleep(Duration::from_millis(400)).await;
    write_typed_value(&client, &temperature, "45").await?;
    let notified = timeout(Duration::from_secs(5), async {
        while let Some(update) = sub_rx.recv().await {
            if update.point_id == "Temperature"
                && update
                    .value
                    .as_deref()
                    .is_some_and(|value| value.starts_with("45"))
            {
                return true;
            }
        }
        false
    })
    .await
    .unwrap_or(false);
    assert!(notified, "点原位改名后原数据订阅应继续收到更新");

    let event = timeout(Duration::from_secs(5), event_rx.recv())
        .await
        .context("等待重命名后的事件超时")?
        .context("事件通道关闭")?;
    assert!(
        event.message.contains("High temperature"),
        "重命名后事件消息异常: {:?}",
        event.message
    );

    // 先移除事件规则（EventNotifier 仍保持为真），再次原位改名事件源对象与点位。
    std::fs::write(&points_file, &event_removed)?;
    let applied = wait_for_line(&mut logs, "[ConfigReload]", "点位配置已增量应用").await?;
    assert!(applied.contains("会话与订阅保持"), "{applied}");

    std::fs::write(&points_file, &renamed_again)?;
    let applied = wait_for_line(&mut logs, "[ConfigReload]", "点位配置已增量应用").await?;
    assert!(applied.contains("会话与订阅保持"), "{applied}");
    assert_eq!(
        read_browse_name_text(&client, &process).await?.as_deref(),
        Some("ProcessFinal"),
        "移除事件规则后对象仍应保留原节点并完成改名"
    );
    assert_eq!(
        read_browse_name_text(&client, &temperature)
            .await?
            .as_deref(),
        Some("TemperatureFinal"),
        "第二次点位改名应在线生效"
    );
    assert_eq!(read_typed_value(&client, &temperature).await?, "45.000");

    write_typed_value(&client, &temperature, "48").await?;
    let notified = timeout(Duration::from_secs(5), async {
        while let Some(update) = sub_rx.recv().await {
            if update.point_id == "Temperature"
                && update
                    .value
                    .as_deref()
                    .is_some_and(|value| value.starts_with("48"))
            {
                return true;
            }
        }
        false
    })
    .await
    .unwrap_or(false);
    assert!(notified, "再次存活改名后原数据订阅应继续收到更新");

    let _ = client.disconnect().await;
    let _ = server.kill();
    let _ = server.wait();
    Ok(())
}

/// 对象树增量热重载：新增父子对象及其点位、删除对象时同步移除子节点，会话保持。
#[tokio::test]
async fn objects_change_hot_reloads_incrementally() -> Result<()> {
    let port = free_port()?;
    let endpoint = format!("opc.tcp://127.0.0.1:{port}");
    let added = format!(
        r#"{POINTS_INITIAL}

[[objects]]
id = "Line"
browse_name = "Line"
display_name = "Line 1"
description = "生产线"

[[objects]]
id = "Stage"
parent = "Line"
browse_name = "Stage"
display_name = "Stage 1"

[[points]]
id = "Feed"
parent = "Stage"
browse_name = "Feed"
display_name = "Feed"
data_type = "double"
initial_value = 12.5
access = "read_write"
"#
    );
    let config = TempConfig::write(port, &common::server_toml(port), POINTS_INITIAL)?;
    let points_file = config.dir().join("config").join("points.toml");
    let (mut server, mut logs) = spawn_server_capture(config.dir())?;

    let client = wait_connectable(&endpoint).await?;
    let ns = resolve_namespace(&client, "urn:dtsp:opcua:lab").await?;
    let temperature = ua::NodeId::string(ns, "Temperature");
    let line = ua::NodeId::string(ns, "Line");
    let stage = ua::NodeId::string(ns, "Stage");
    let feed = ua::NodeId::string(ns, "Feed");

    // 新增父子对象 + 点位：同一会话直接可见。
    std::fs::write(&points_file, &added)?;
    let applied = wait_for_line(&mut logs, "[ConfigReload]", "对象 +2 -0").await?;
    assert!(applied.contains("（+1 -0 ~0）"), "{applied}");
    assert!(applied.contains("会话与订阅保持"), "{applied}");

    let tree = browse_tree(&client, ua::NodeId::ns0(85), ns, MAX_BROWSE_DEPTH).await?;
    let line_node = tree
        .iter()
        .find(|node| node.browse_name.ends_with("Line"))
        .context("新增 Line 对象应存在")?;
    assert!(
        line_node
            .children
            .iter()
            .any(|c| c.browse_name.ends_with("Stage")),
        "Line 下应挂载 Stage 子对象"
    );
    assert_eq!(read_typed_value(&client, &feed).await?, "12.500");
    assert_eq!(read_typed_value(&client, &temperature).await?, "25.000");

    // 删除新增对象及点位：对象节点与子点位消失，原有 Process 不受影响。
    std::fs::write(&points_file, POINTS_INITIAL)?;
    let applied = wait_for_line(&mut logs, "[ConfigReload]", "对象 +0 -2").await?;
    assert!(applied.contains("（+0 -1 ~0）"), "{applied}");
    let tree = browse_tree(&client, ua::NodeId::ns0(85), ns, MAX_BROWSE_DEPTH).await?;
    assert!(
        !tree.iter().any(|node| node.browse_name.ends_with("Line")),
        "删除后的 Line 不应还在"
    );
    assert!(
        read_typed_value(&client, &line).await.is_err(),
        "删除后的 Line 节点应不可读"
    );
    assert!(
        read_typed_value(&client, &stage).await.is_err(),
        "删除后的 Stage 节点应不可读"
    );
    assert!(
        read_typed_value(&client, &feed).await.is_err(),
        "删除后的 Feed 点位应不可读"
    );
    assert_eq!(read_typed_value(&client, &temperature).await?, "25.000");

    let _ = server.kill();
    let _ = server.wait();
    Ok(())
}

#[tokio::test]
async fn incremental_reload_keeps_subscription_and_applies_add_remove_metadata() -> Result<()> {
    // SubscriptionSession 用 spawn_local，需要 LocalSet。
    tokio::task::LocalSet::new()
        .run_until(Box::pin(
            incremental_reload_keeps_subscription_and_applies_add_remove_metadata_inner(),
        ))
        .await
}

async fn incremental_reload_keeps_subscription_and_applies_add_remove_metadata_inner() -> Result<()>
{
    let port = free_port()?;
    let endpoint = format!("opc.tcp://127.0.0.1:{port}");
    let config = TempConfig::write(port, &common::server_toml(port), POINTS_INITIAL)?;
    let points_file = config.dir().join("config").join("points.toml");
    let (mut server, mut logs) = spawn_server_capture(config.dir())?;

    let client = wait_connectable(&endpoint).await?;
    let ns = resolve_namespace(&client, "urn:dtsp:opcua:lab").await?;
    let temperature = ua::NodeId::string(ns, "Temperature");
    let valve = ua::NodeId::string(ns, "Valve");
    let pressure = ua::NodeId::string(ns, "Pressure");
    assert_eq!(read_typed_value(&client, &temperature).await?, "25.000");
    assert_eq!(read_typed_value(&client, &valve).await?, "50.000");

    // 原会话上先建立对 Temperature 的订阅：增量重载后必须继续收到通知。
    let (tx, mut rx) = mpsc::unbounded_channel();
    let subscription = SubscriptionSession::start(
        &client,
        &[("Temperature".to_owned(), temperature.clone())],
        tx,
        SubscriptionOptions::default(),
    )
    .await?;

    std::fs::write(&points_file, POINTS_UPDATED)?;

    let applied = wait_for_line(
        &mut logs,
        "[ConfigReload]",
        "点位配置已增量应用（+1 -1 ~1）",
    )
    .await?;
    assert!(applied.contains("会话与订阅保持"), "{applied}");

    // 新点位可读、只读权限生效。
    assert_eq!(
        read_typed_value(&client, &pressure).await?,
        "30.500",
        "新增 Pressure 应可读"
    );
    assert!(
        write_typed_value(&client, &pressure, "1.0").await.is_err(),
        "Pressure 是 read_only，写入应被拒绝"
    );

    // 已删除点位不可读。
    assert!(
        read_typed_value(&client, &valve).await.is_err(),
        "删除后的 Valve 节点应不可读"
    );

    // 元数据更新：DisplayName、Description、EngineeringUnits、EURange。
    let display_name = client
        .read_attribute(&temperature, ua::AttributeId::DISPLAYNAME_T)
        .await?;
    let display_name = display_name
        .value()
        .and_then(|variant| variant.to_scalar::<ua::LocalizedText>())
        .context("DisplayName 应为 LocalizedText")?;
    assert_eq!(
        display_name
            .text()
            .as_str()
            .context("DisplayName 文本非法")?,
        "温度",
        "DisplayName 应已在线更新"
    );
    let description_node = ua::NodeId::string(ns, "Temperature.__meta.Description");
    assert_eq!(
        read_typed_value(&client, &description_node).await?,
        "new description"
    );
    let unit_node = ua::NodeId::string(ns, "Temperature.__meta.EngineeringUnits");
    assert!(
        read_typed_value(&client, &unit_node).await.is_ok(),
        "新增的 EngineeringUnits 属性应可读"
    );
    let range_node = ua::NodeId::string(ns, "Temperature.__meta.EURange");
    assert!(
        read_typed_value(&client, &range_node).await.is_ok(),
        "更新后的 EURange 属性应可读"
    );
    let io_type_node = ua::NodeId::string(ns, "Temperature.__meta.IoType");
    assert_eq!(
        read_typed_value(&client, &io_type_node).await?,
        "AI",
        "新增的 IoType 属性应可读"
    );

    // 诊断点位数随增量更新（Temperature + Pressure = 2）。
    let point_count = ua::NodeId::string(ns, comm_opcua::POINT_COUNT_NODE_ID);
    assert_eq!(read_typed_value(&client, &point_count).await?, "2");

    // 原会话与订阅保持：写一次 Temperature，订阅应继续收到更新（没有断线重连）。
    write_typed_value(&client, &temperature, "42.0").await?;
    let received = timeout(Duration::from_secs(5), async {
        while let Some(update) = rx.recv().await {
            if let Some(value) = update.value
                && value.starts_with("42")
            {
                return true;
            }
        }
        false
    })
    .await
    .context("等待订阅通知超时")?;
    assert!(received, "增量重载后原订阅应继续收到 Temperature 更新");

    // 去掉 Temperature 的 limits 与 io_type：IoType/EURange 属性移除、默认类型切回 BaseDataVariableType，订阅保持。
    let without_limits = POINTS_UPDATED
        .replace("limits = { min = -10.0, max = 120.0 }\n", "")
        .replace("io_type = \"ai\"\n", "");
    assert!(!without_limits.contains("limits ="), "测试配置替换失败");
    assert!(!without_limits.contains("io_type"), "测试配置替换失败");
    std::fs::write(&points_file, &without_limits)?;
    let applied = wait_for_line(
        &mut logs,
        "[ConfigReload]",
        "点位配置已增量应用（+0 -0 ~1）",
    )
    .await?;
    assert!(applied.contains("会话与订阅保持"), "{applied}");
    assert!(
        read_typed_value(&client, &range_node).await.is_err(),
        "去掉 limits 后 EURange 属性不应还可读"
    );
    assert!(
        read_typed_value(&client, &io_type_node).await.is_err(),
        "去掉 io_type 后 IoType 属性不应还可读"
    );
    let (references, _) = client
        .browse(
            &ua::BrowseDescription::default()
                .with_node_id(&temperature)
                .with_reference_type_id(&ua::NodeId::ns0(UA_NS0ID_HASTYPEDEFINITION)),
        )
        .await?;
    assert_eq!(
        references[0].node_id().node_id().clone(),
        ua::NodeId::ns0(open62541_sys::UA_NS0ID_BASEDATAVARIABLETYPE),
        "去掉 limits 后默认类型应回到 BaseDataVariableType"
    );
    write_typed_value(&client, &temperature, "43.0").await?;
    let received = timeout(Duration::from_secs(5), async {
        while let Some(update) = rx.recv().await {
            if let Some(value) = update.value
                && value.starts_with("43")
            {
                return true;
            }
        }
        false
    })
    .await
    .context("等待订阅通知超时")?;
    assert!(received, "limits 变更后原订阅应继续收到 Temperature 更新");

    // 再改 Pressure 的 access：read_only → read_write，在线生效且无重建。
    let writable_pressure = without_limits.replace(
        r#"id = "Pressure"
parent = "Process"
browse_name = "Pressure"
display_name = "Pressure"
data_type = "double"
initial_value = 30.5
access = "read_only""#,
        r#"id = "Pressure"
parent = "Process"
browse_name = "Pressure"
display_name = "Pressure"
data_type = "double"
initial_value = 30.5
access = "read_write""#,
    );
    assert!(
        writable_pressure.contains("access = \"read_write\""),
        "测试配置替换失败"
    );
    std::fs::write(&points_file, writable_pressure)?;
    let applied = wait_for_line(
        &mut logs,
        "[ConfigReload]",
        "点位配置已增量应用（+0 -0 ~1）",
    )
    .await?;
    assert!(applied.contains("会话与订阅保持"), "{applied}");
    assert!(
        write_typed_value(&client, &pressure, "31.5").await.is_ok(),
        "access 在线改为 read_write 后应可写"
    );
    assert_eq!(read_typed_value(&client, &pressure).await?, "31.500");
    let access_level = client
        .read_attribute(&pressure, ua::AttributeId::ACCESSLEVEL_T)
        .await?;
    assert_eq!(
        access_level
            .value()
            .and_then(|variant| variant.to_scalar::<ua::Byte>())
            .map(|value| value.value()),
        Some(3),
        "AccessLevel 属性应在线更新为读+写"
    );
    let user_access_level = client
        .read_attribute(&pressure, ua::AttributeId::USERACCESSLEVEL_T)
        .await?;
    assert_eq!(
        user_access_level
            .value()
            .and_then(|variant| variant.to_scalar::<ua::Byte>())
            .map(|value| value.value()),
        Some(3),
        "UserAccessLevel 属性应同步更新为读+写"
    );

    drop(subscription);
    let _ = client.disconnect().await;
    let _ = server.kill();
    let _ = server.wait();
    Ok(())
}

/// Events 规则增量热重载：在线新增规则、修改阈值，事件源与监控线程不重建。
#[tokio::test]
async fn events_change_hot_reloads_incrementally() -> Result<()> {
    let port = free_port()?;
    let endpoint = format!("opc.tcp://127.0.0.1:{port}");
    let event_v1 = format!(
        r#"{POINTS_INITIAL}

[[events]]
id = "TemperatureHigh"
display_name = "Temperature High"
source = "Process"
point = "Temperature"
condition = "above"
threshold = 30.0
severity = 600
message = "Temperature over limit"
"#
    );
    let event_v2 = event_v1.replace("threshold = 30.0", "threshold = 60.0");
    assert!(event_v2.contains("threshold = 60.0"), "测试配置替换失败");
    let config = TempConfig::write(port, &common::server_toml(port), POINTS_INITIAL)?;
    let points_file = config.dir().join("config").join("points.toml");
    let (mut server, mut logs) = spawn_server_capture(config.dir())?;

    let client = wait_connectable(&endpoint).await?;
    let ns = resolve_namespace(&client, "urn:dtsp:opcua:lab").await?;
    let temperature = ua::NodeId::string(ns, "Temperature");

    // 初始无事件；在线新增规则后，原事件源对象 Process 的 EventNotifier 自动打开。
    std::fs::write(&points_file, &event_v1)?;
    let applied = wait_for_line(&mut logs, "[ConfigReload]", "点位配置已增量应用").await?;
    assert!(applied.contains("会话与订阅保持"), "{applied}");
    write_typed_value(&client, &temperature, "42.0").await?;
    wait_for_line(&mut logs, "[Event:TemperatureHigh]", "value=42.000").await?;

    // 修改阈值 30 → 60：新规则立即生效，42 不触发，70 触发。
    std::fs::write(&points_file, &event_v2)?;
    let applied = wait_for_line(&mut logs, "[ConfigReload]", "点位配置已增量应用").await?;
    assert!(applied.contains("会话与订阅保持"), "{applied}");
    write_typed_value(&client, &temperature, "42.0").await?;
    let unexpected = timeout(Duration::from_millis(800), async {
        while let Some(line) = logs.recv().await {
            if line.contains("[Event:TemperatureHigh]") {
                return Some(line);
            }
        }
        None
    })
    .await
    .unwrap_or(None);
    assert!(
        unexpected.is_none(),
        "阈值改为 60 后 42 不应触发事件: {unexpected:?}"
    );
    write_typed_value(&client, &temperature, "70.0").await?;
    wait_for_line(&mut logs, "[Event:TemperatureHigh]", "value=70.000").await?;

    let _ = client.disconnect().await;
    let _ = server.kill();
    let _ = server.wait();
    Ok(())
}

/// 已有点位在标量数值/枚举族之间切换数据类型：迁移当前值、更新 DataType 与类型定义，订阅保持。
#[tokio::test]
async fn point_scalar_data_type_changes_hot_reload_incrementally() -> Result<()> {
    tokio::task::LocalSet::new()
        .run_until(Box::pin(
            point_scalar_data_type_changes_hot_reload_incrementally_inner(),
        ))
        .await
}

async fn point_scalar_data_type_changes_hot_reload_incrementally_inner() -> Result<()> {
    let port = free_port()?;
    let endpoint = format!("opc.tcp://127.0.0.1:{port}");
    let initial = r#"[[objects]]
id = "Process"
browse_name = "Process"
display_name = "DTSP Process"

[[enums]]
id = "Mode"
browse_name = "Mode"
display_name = "模式"
variants = [
  { name = "Idle", value = 0 },
  { name = "Run", value = 1 },
]

[[points]]
id = "Temperature"
parent = "Process"
browse_name = "Temperature"
display_name = "温度"
data_type = "double"
initial_value = 25.0
access = "read_write"
limits = { min = 0.0, max = 100.0 }

[[points]]
id = "Counter"
parent = "Process"
browse_name = "Counter"
display_name = "计数"
data_type = "int64"
initial_value = 42
access = "read_write"

[[points]]
id = "Ratio"
parent = "Process"
browse_name = "Ratio"
display_name = "比率"
data_type = "double"
initial_value = 7.0
access = "read_write"

[[points]]
id = "Gain"
parent = "Process"
browse_name = "Gain"
display_name = "增益"
data_type = "int32"
initial_value = 5
access = "read_write"

[[points]]
id = "Level"
parent = "Process"
browse_name = "Level"
display_name = "档位"
data_type = "int32"
initial_value = 1
access = "read_write"
"#;
    let updated = r#"[[objects]]
id = "Process"
browse_name = "Process"
display_name = "DTSP Process"

[[enums]]
id = "Mode"
browse_name = "Mode"
display_name = "模式"
variants = [
  { name = "Idle", value = 0 },
  { name = "Run", value = 1 },
]

[[points]]
id = "Temperature"
parent = "Process"
browse_name = "Temperature"
display_name = "温度"
data_type = "int32"
initial_value = 25
access = "read_write"
limits = { min = 0.0, max = 100.0 }

[[points]]
id = "Counter"
parent = "Process"
browse_name = "Counter"
display_name = "计数"
data_type = "int32"
initial_value = 0
access = "read_write"

[[points]]
id = "Ratio"
parent = "Process"
browse_name = "Ratio"
display_name = "比率"
data_type = "int64"
initial_value = 7
access = "read_write"

[[points]]
id = "Gain"
parent = "Process"
browse_name = "Gain"
display_name = "增益"
data_type = "double"
initial_value = 6.0
access = "read_write"
limits = { min = 0.0, max = 10.0 }

[[points]]
id = "Level"
parent = "Process"
browse_name = "Level"
display_name = "档位"
data_type = "enum"
enum_type = "Mode"
initial_value = "Run"
access = "read_write"
"#;
    let config = TempConfig::write(port, &common::server_toml(port), initial)?;
    let points_file = config.dir().join("config").join("points.toml");
    let (mut server, mut logs) = spawn_server_capture(config.dir())?;

    let client = wait_connectable(&endpoint).await?;
    let ns = resolve_namespace(&client, "urn:dtsp:opcua:lab").await?;
    let temperature = ua::NodeId::string(ns, "Temperature");
    let counter = ua::NodeId::string(ns, "Counter");
    let ratio = ua::NodeId::string(ns, "Ratio");
    let gain = ua::NodeId::string(ns, "Gain");
    let level = ua::NodeId::string(ns, "Level");

    assert_eq!(
        read_data_type(&client, &temperature).await?,
        ua::NodeId::ns0(open62541_sys::UA_NS0ID_DOUBLE)
    );
    assert_eq!(
        read_data_type(&client, &counter).await?,
        ua::NodeId::ns0(UA_NS0ID_INT64)
    );
    assert_eq!(read_typed_value(&client, &temperature).await?, "25.000");
    assert_eq!(read_typed_value(&client, &counter).await?, "42");
    assert_eq!(read_typed_value(&client, &ratio).await?, "7.000");
    assert_eq!(read_typed_value(&client, &gain).await?, "5");
    assert_eq!(read_typed_value(&client, &level).await?, "1");

    let (sub_tx, mut sub_rx) = mpsc::unbounded_channel();
    let subscription = SubscriptionSession::start(
        &client,
        &[("Temperature".to_owned(), temperature.clone())],
        sub_tx,
        SubscriptionOptions::default(),
    )
    .await?;

    std::fs::write(&points_file, updated)?;
    let applied = wait_for_line(
        &mut logs,
        "[ConfigReload]",
        "点位配置已增量应用（+0 -0 ~5）",
    )
    .await?;
    assert!(applied.contains("会话与订阅保持"), "{applied}");

    // 数据类型与当前值按无损规则迁移，默认类型定义随 limits 从 Base 切到 Analog。
    assert_eq!(
        read_data_type(&client, &temperature).await?,
        ua::NodeId::ns0(UA_NS0ID_INT32)
    );
    assert_eq!(
        read_data_type(&client, &counter).await?,
        ua::NodeId::ns0(UA_NS0ID_INT32)
    );
    assert_eq!(
        read_data_type(&client, &ratio).await?,
        ua::NodeId::ns0(UA_NS0ID_INT64)
    );
    assert_eq!(
        read_data_type(&client, &gain).await?,
        ua::NodeId::ns0(open62541_sys::UA_NS0ID_DOUBLE)
    );
    assert_eq!(
        read_data_type(&client, &level).await?,
        ua::NodeId::string(ns, "Mode")
    );
    assert_eq!(read_typed_value(&client, &temperature).await?, "25");
    assert_eq!(read_typed_value(&client, &counter).await?, "42");
    assert_eq!(read_typed_value(&client, &ratio).await?, "7");
    assert_eq!(read_typed_value(&client, &gain).await?, "5.000");
    assert_eq!(read_typed_value(&client, &level).await?, "1");
    assert_eq!(
        type_definition_of(&client, &gain).await?,
        Some(ua::NodeId::ns0(UA_NS0ID_ANALOGITEMTYPE)),
        "新增 limits 后 Gain 默认类型定义应切到 AnalogItemType"
    );
    assert!(
        read_typed_value(&client, &ua::NodeId::string(ns, "Gain.__meta.EURange"))
            .await
            .is_ok(),
        "Gain 新增的 EURange 属性应可读"
    );

    // 原订阅保持；写入新类型值后仍收到通知。
    write_typed_value(&client, &temperature, "30").await?;
    let notified = timeout(Duration::from_secs(5), async {
        while let Some(update) = sub_rx.recv().await {
            if update.point_id == "Temperature"
                && update
                    .value
                    .as_deref()
                    .is_some_and(|value| value.starts_with("30"))
            {
                return true;
            }
        }
        false
    })
    .await
    .unwrap_or(false);
    assert!(
        notified,
        "标量数据类型切换后原订阅应继续收到 Temperature 更新"
    );

    // 切到枚举后按新枚举类型写入。
    write_typed_value(&client, &level, "Run").await?;
    assert_eq!(read_typed_value(&client, &level).await?, "1");

    drop(subscription);
    let _ = client.disconnect().await;
    let _ = server.kill();
    let _ = server.wait();
    Ok(())
}

/// 一维数值数组点位在 DoubleArray 与 Int32Array 之间逐元素无损切换：迁移当前值、在线更新
/// DataType 与数据源，数组长度与内容保持，原会话与点位节点不重建。
#[tokio::test]
async fn array_point_data_type_changes_hot_reload_incrementally() -> Result<()> {
    let port = free_port()?;
    let endpoint = format!("opc.tcp://127.0.0.1:{port}");
    let initial = r#"[[objects]]
id = "Process"
browse_name = "Process"
display_name = "DTSP Process"

[[points]]
id = "Samples"
parent = "Process"
browse_name = "Samples"
display_name = "采样"
data_type = "double_array"
initial_value = [1.0, 2.0, -3.0]
access = "read_write"

[[points]]
id = "Counts"
parent = "Process"
browse_name = "Counts"
display_name = "计数"
data_type = "int32_array"
initial_value = [5, -6]
access = "read_write"
"#;
    let updated = r#"[[objects]]
id = "Process"
browse_name = "Process"
display_name = "DTSP Process"

[[points]]
id = "Samples"
parent = "Process"
browse_name = "Samples"
display_name = "采样"
data_type = "int32_array"
initial_value = [0]
access = "read_write"

[[points]]
id = "Counts"
parent = "Process"
browse_name = "Counts"
display_name = "计数"
data_type = "double_array"
initial_value = [0.0]
access = "read_write"
"#;
    let config = TempConfig::write(port, &common::server_toml(port), initial)?;
    let points_file = config.dir().join("config").join("points.toml");
    let (mut server, mut logs) = spawn_server_capture(config.dir())?;
    let client = wait_connectable(&endpoint).await?;
    let ns = resolve_namespace(&client, "urn:dtsp:opcua:lab").await?;
    let samples = ua::NodeId::string(ns, "Samples");
    let counts = ua::NodeId::string(ns, "Counts");

    let read_i32_array = |value: &open62541::DataValue<ua::Variant>| -> Result<Vec<i32>> {
        Ok(value
            .value()
            .and_then(|variant| variant.to_array::<ua::Int32>())
            .context("点位值不是 Int32[]")?
            .iter()
            .map(|value| value.value())
            .collect())
    };
    let read_f64_array = |value: &open62541::DataValue<ua::Variant>| -> Result<Vec<f64>> {
        Ok(value
            .value()
            .and_then(|variant| variant.to_array::<ua::Double>())
            .context("点位值不是 Double[]")?
            .iter()
            .map(|value| value.value())
            .collect())
    };

    let initial_samples = client.read_value(&samples).await?;
    assert_eq!(read_f64_array(&initial_samples)?, vec![1.0, 2.0, -3.0]);
    let initial_counts = client.read_value(&counts).await?;
    assert_eq!(read_i32_array(&initial_counts)?, vec![5, -6]);

    std::fs::write(&points_file, updated)?;
    let applied = wait_for_line(
        &mut logs,
        "[ConfigReload]",
        "点位配置已增量应用（+0 -0 ~2）",
    )
    .await?;
    assert!(applied.contains("会话与订阅保持"), "{applied}");

    assert_eq!(
        read_data_type(&client, &samples).await?,
        ua::NodeId::ns0(open62541_sys::UA_NS0ID_INT32)
    );
    assert_eq!(
        read_data_type(&client, &counts).await?,
        ua::NodeId::ns0(open62541_sys::UA_NS0ID_DOUBLE)
    );
    let migrated_samples = client.read_value(&samples).await?;
    assert_eq!(read_i32_array(&migrated_samples)?, vec![1, 2, -3]);
    let migrated_counts = client.read_value(&counts).await?;
    assert_eq!(read_f64_array(&migrated_counts)?, vec![5.0, -6.0]);

    write_typed_value(&client, &samples, "[4, 5]").await?;
    let written_samples = client.read_value(&samples).await?;
    assert_eq!(read_i32_array(&written_samples)?, vec![4, 5]);
    write_typed_value(&client, &counts, "[1.5, 2.5]").await?;
    let written_counts = client.read_value(&counts).await?;
    assert_eq!(read_f64_array(&written_counts)?, vec![1.5, 2.5]);

    let _ = client.disconnect().await;
    let _ = server.kill();
    let _ = server.wait();
    Ok(())
}

/// 无法无损转换的当前值（含小数、非规范文本、非 0/1 布尔、多元素数组）不再拒绝整个
/// 重载，而是重置为新配置初始值并继续增量更新；可无损转换的点位仍保留迁移值。
#[tokio::test]
async fn unconvertible_point_values_reset_to_initial_hot_reload_incrementally() -> Result<()> {
    let port = free_port()?;
    let endpoint = format!("opc.tcp://127.0.0.1:{port}");
    let initial = r#"[[objects]]
id = "Process"
browse_name = "Process"
display_name = "DTSP Process"

[[points]]
id = "Fraction"
parent = "Process"
browse_name = "Fraction"
display_name = "Fraction"
data_type = "double"
initial_value = 12.5
access = "read_write"

[[points]]
id = "Text"
parent = "Process"
browse_name = "Text"
display_name = "Text"
data_type = "string"
initial_value = "01"
access = "read_write"

[[points]]
id = "Flag"
parent = "Process"
browse_name = "Flag"
display_name = "Flag"
data_type = "int32"
initial_value = 2
access = "read_write"

[[points]]
id = "Packed"
parent = "Process"
browse_name = "Packed"
display_name = "Packed"
data_type = "int32_array"
initial_value = [1, 2]
access = "read_write"

[[points]]
id = "Exact"
parent = "Process"
browse_name = "Exact"
display_name = "Exact"
data_type = "double"
initial_value = 12.0
access = "read_write"
"#;
    let updated = r#"[[objects]]
id = "Process"
browse_name = "Process"
display_name = "DTSP Process"

[[points]]
id = "Fraction"
parent = "Process"
browse_name = "Fraction"
display_name = "Fraction"
data_type = "int32"
initial_value = 3
access = "read_write"

[[points]]
id = "Text"
parent = "Process"
browse_name = "Text"
display_name = "Text"
data_type = "int32"
initial_value = 5
access = "read_write"

[[points]]
id = "Flag"
parent = "Process"
browse_name = "Flag"
display_name = "Flag"
data_type = "boolean"
initial_value = true
access = "read_write"

[[points]]
id = "Packed"
parent = "Process"
browse_name = "Packed"
display_name = "Packed"
data_type = "int32"
initial_value = 9
access = "read_write"

[[points]]
id = "Exact"
parent = "Process"
browse_name = "Exact"
display_name = "Exact"
data_type = "int32"
initial_value = 99
access = "read_write"
"#;
    let config = TempConfig::write(port, &common::server_toml(port), initial)?;
    let points_file = config.dir().join("config").join("points.toml");
    let (mut server, mut logs) = spawn_server_capture(config.dir())?;
    let client = wait_connectable(&endpoint).await?;
    let ns = resolve_namespace(&client, "urn:dtsp:opcua:lab").await?;
    let fraction = ua::NodeId::string(ns, "Fraction");
    let text = ua::NodeId::string(ns, "Text");
    let flag = ua::NodeId::string(ns, "Flag");
    let packed = ua::NodeId::string(ns, "Packed");
    let exact = ua::NodeId::string(ns, "Exact");

    assert_eq!(read_typed_value(&client, &fraction).await?, "12.500");
    assert_eq!(read_typed_value(&client, &text).await?, "01");
    assert_eq!(read_typed_value(&client, &flag).await?, "2");
    let packed_value = client.read_value(&packed).await?;
    assert_eq!(
        packed_value
            .value()
            .and_then(|variant| variant.to_array::<ua::Int32>())
            .context("Packed 不是 Int32[]")?
            .iter()
            .map(|value| value.value())
            .collect::<Vec<_>>(),
        vec![1, 2]
    );
    assert_eq!(read_typed_value(&client, &exact).await?, "12.000");

    std::fs::write(&points_file, updated)?;
    let applied = wait_for_line(
        &mut logs,
        "[ConfigReload]",
        "点位配置已增量应用（+0 -0 ~5）",
    )
    .await?;
    assert!(applied.contains("会话与订阅保持"), "{applied}");

    assert_eq!(
        read_data_type(&client, &fraction).await?,
        ua::NodeId::ns0(UA_NS0ID_INT32)
    );
    assert_eq!(
        read_data_type(&client, &text).await?,
        ua::NodeId::ns0(UA_NS0ID_INT32)
    );
    assert_eq!(
        read_data_type(&client, &flag).await?,
        ua::NodeId::ns0(UA_NS0ID_BOOLEAN)
    );
    assert_eq!(
        read_data_type(&client, &packed).await?,
        ua::NodeId::ns0(UA_NS0ID_INT32)
    );
    assert_eq!(
        read_data_type(&client, &exact).await?,
        ua::NodeId::ns0(UA_NS0ID_INT32)
    );
    assert_eq!(read_typed_value(&client, &fraction).await?, "3");
    assert_eq!(read_typed_value(&client, &text).await?, "5");
    assert_eq!(read_typed_value(&client, &flag).await?, "true");
    assert_eq!(read_typed_value(&client, &packed).await?, "9");
    assert_eq!(
        read_typed_value(&client, &exact).await?,
        "12",
        "可无损转换的当前值应继续迁移而不是重置"
    );

    write_typed_value(&client, &fraction, "7").await?;
    assert_eq!(read_typed_value(&client, &fraction).await?, "7");
    write_typed_value(&client, &flag, "false").await?;
    assert_eq!(read_typed_value(&client, &flag).await?, "false");
    write_typed_value(&client, &text, "8").await?;
    assert_eq!(read_typed_value(&client, &text).await?, "8");

    let _ = client.disconnect().await;
    let _ = server.kill();
    let _ = server.wait();
    Ok(())
}

async fn read_array_dimensions(
    client: &open62541::AsyncClient,
    node_id: &ua::NodeId,
) -> Result<Vec<u32>> {
    let result = client
        .read_attribute(node_id, &ua::AttributeId::ARRAYDIMENSIONS)
        .await?;
    let variant = result.value().context("ArrayDimensions 属性没有返回值")?;
    Ok(variant
        .to_array::<ua::UInt32>()
        .map(|values| values.iter().map(|value| value.value()).collect())
        .unwrap_or_default())
}

/// 结构点位与标量点位双向切换：结构值被重置为新配置初始值、标量展开为结构初始值，
/// 在线更新 DataType、数据源与结构 schema，原会话保持且可按新类型继续读写。
#[tokio::test]
async fn structure_and_scalar_point_data_types_hot_reload_incrementally() -> Result<()> {
    tokio::task::LocalSet::new()
        .run_until(Box::pin(
            structure_and_scalar_point_data_types_hot_reload_incrementally_inner(),
        ))
        .await
}

async fn structure_and_scalar_point_data_types_hot_reload_incrementally_inner() -> Result<()> {
    let port = free_port()?;
    let endpoint = format!("opc.tcp://127.0.0.1:{port}");
    let initial = r#"[[objects]]
id = "Process"
browse_name = "Process"
display_name = "Process"

[[struct_types]]
id = "RunInfo"
display_name = "运行信息"
fields = [
  { name = "Label", data_type = "string" },
]

[[points]]
id = "RunInfoPoint"
parent = "Process"
browse_name = "RunInfoPoint"
display_name = "运行信息点"
data_type = "structure"
struct_type = "RunInfo"
initial_value = { Label = "init" }
access = "read_write"

[[points]]
id = "ScalarPoint"
parent = "Process"
browse_name = "ScalarPoint"
display_name = "数值点"
data_type = "double"
initial_value = 2.5
access = "read_write"

[[points]]
id = "ArrayPoint"
parent = "Process"
browse_name = "ArrayPoint"
display_name = "数组点"
data_type = "int32_array"
initial_value = [9]
access = "read_write"
"#;
    let updated = r#"[[objects]]
id = "Process"
browse_name = "Process"
display_name = "Process"

[[struct_types]]
id = "RunInfo"
display_name = "运行信息"
fields = [
  { name = "Label", data_type = "string" },
]

[[points]]
id = "RunInfoPoint"
parent = "Process"
browse_name = "RunInfoPoint"
display_name = "运行信息点"
data_type = "double"
initial_value = 7.5
access = "read_write"

[[points]]
id = "ScalarPoint"
parent = "Process"
browse_name = "ScalarPoint"
display_name = "数值点"
data_type = "structure"
struct_type = "RunInfo"
initial_value = { Label = "seed" }
access = "read_write"

[[points]]
id = "ArrayPoint"
parent = "Process"
browse_name = "ArrayPoint"
display_name = "数组点"
data_type = "structure"
struct_type = "RunInfo"
initial_value = { Label = "from_array" }
access = "read_write"
"#;
    let config = TempConfig::write(port, &common::server_toml(port), initial)?;
    let points_file = config.dir().join("config").join("points.toml");
    let (mut server, mut logs) = spawn_server_capture(config.dir())?;
    let client = wait_connectable(&endpoint).await?;
    let ns = resolve_namespace(&client, "urn:dtsp:opcua:lab").await?;
    let structure_node = ua::NodeId::string(ns, "RunInfo");
    let run_info_point = ua::NodeId::string(ns, "RunInfoPoint");
    let scalar_point = ua::NodeId::string(ns, "ScalarPoint");
    let array_point = ua::NodeId::string(ns, "ArrayPoint");

    write_typed_value(&client, &run_info_point, r#"{"Label":"live"}"#).await?;
    let (_, text) = read_struct_schema_value(&client, &run_info_point).await?;
    assert!(text.contains(r#""Label":"live""#), "{text}");
    assert_eq!(read_typed_value(&client, &scalar_point).await?, "2.500");
    assert_eq!(read_typed_value(&client, &array_point).await?, "[9]");
    assert_eq!(
        read_data_type(&client, &run_info_point).await?,
        structure_node
    );

    std::fs::write(&points_file, updated)?;
    let applied = wait_for_line(
        &mut logs,
        "[ConfigReload]",
        "点位配置已增量应用（+0 -0 ~3）",
    )
    .await?;
    assert!(applied.contains("会话与订阅保持"), "{applied}");

    assert_eq!(
        read_data_type(&client, &run_info_point).await?,
        ua::NodeId::ns0(UA_NS0ID_DOUBLE)
    );
    assert_eq!(read_value_rank(&client, &run_info_point).await?, -1);
    assert_eq!(read_typed_value(&client, &run_info_point).await?, "7.500");
    assert_eq!(
        read_data_type(&client, &scalar_point).await?,
        structure_node
    );
    assert_eq!(read_value_rank(&client, &scalar_point).await?, -1);
    let (schema, text) = read_struct_schema_value(&client, &scalar_point).await?;
    assert_eq!(schema.fields.len(), 1);
    assert_eq!(schema.fields[0].name, "Label");
    assert!(text.contains(r#""Label":"seed""#), "{text}");
    assert_eq!(read_data_type(&client, &array_point).await?, structure_node);
    assert_eq!(read_value_rank(&client, &array_point).await?, -1);
    let (_, text) = read_struct_schema_value(&client, &array_point).await?;
    assert!(text.contains(r#""Label":"from_array""#), "{text}");

    write_typed_value(&client, &run_info_point, "9.5").await?;
    assert_eq!(read_typed_value(&client, &run_info_point).await?, "9.500");
    write_typed_value(&client, &scalar_point, r#"{"Label":"written"}"#).await?;
    let (_, text) = read_struct_schema_value(&client, &scalar_point).await?;
    assert!(text.contains(r#""Label":"written""#), "{text}");

    let _ = client.disconnect().await;
    let _ = server.kill();
    let _ = server.wait();
    Ok(())
}

/// 标量与单元素数组点位跨 ValueRank 双向切换：展开/解包当前值、原位更新
/// ValueRank/ArrayDimensions 与 DataType，原有会话与点位节点不重建，并按新形状读写。
#[tokio::test]
async fn cross_value_rank_point_data_type_changes_hot_reload_incrementally() -> Result<()> {
    let port = free_port()?;
    let endpoint = format!("opc.tcp://127.0.0.1:{port}");
    let initial = r#"[[objects]]
id = "Process"
browse_name = "Process"
display_name = "DTSP Process"

[[points]]
id = "Temperature"
parent = "Process"
browse_name = "Temperature"
display_name = "温度"
data_type = "double"
initial_value = 25.0
access = "read_write"
limits = { min = 0.0, max = 100.0 }

[[points]]
id = "Counts"
parent = "Process"
browse_name = "Counts"
display_name = "计数"
data_type = "int32_array"
initial_value = [7]
access = "read_write"

[[points]]
id = "Flag"
parent = "Process"
browse_name = "Flag"
display_name = "开关"
data_type = "boolean"
initial_value = true
access = "read_write"

[[points]]
id = "Code"
parent = "Process"
browse_name = "Code"
display_name = "编码"
data_type = "int32_array"
initial_value = [42]
access = "read_write"

[[points]]
id = "Label"
parent = "Process"
browse_name = "Label"
display_name = "标签"
data_type = "string"
initial_value = "1.5"
access = "read_write"
"#;
    let updated = r#"[[objects]]
id = "Process"
browse_name = "Process"
display_name = "DTSP Process"

[[points]]
id = "Temperature"
parent = "Process"
browse_name = "Temperature"
display_name = "温度"
data_type = "double_array"
initial_value = [0.0]
access = "read_write"

[[points]]
id = "Counts"
parent = "Process"
browse_name = "Counts"
display_name = "计数"
data_type = "int32"
initial_value = 0
access = "read_write"

[[points]]
id = "Flag"
parent = "Process"
browse_name = "Flag"
display_name = "开关"
data_type = "int32_array"
initial_value = [0]
access = "read_write"

[[points]]
id = "Code"
parent = "Process"
browse_name = "Code"
display_name = "编码"
data_type = "string"
initial_value = "0"
access = "read_write"

[[points]]
id = "Label"
parent = "Process"
browse_name = "Label"
display_name = "标签"
data_type = "double_array"
initial_value = [0.0]
access = "read_write"
"#;
    let config = TempConfig::write(port, &common::server_toml(port), initial)?;
    let points_file = config.dir().join("config").join("points.toml");
    let (mut server, mut logs) = spawn_server_capture(config.dir())?;
    let client = wait_connectable(&endpoint).await?;
    let ns = resolve_namespace(&client, "urn:dtsp:opcua:lab").await?;
    let temperature = ua::NodeId::string(ns, "Temperature");
    let counts = ua::NodeId::string(ns, "Counts");
    let flag = ua::NodeId::string(ns, "Flag");
    let code = ua::NodeId::string(ns, "Code");
    let label = ua::NodeId::string(ns, "Label");

    assert_eq!(read_value_rank(&client, &temperature).await?, -1);
    assert_eq!(read_typed_value(&client, &temperature).await?, "25.000");
    assert_eq!(read_typed_value(&client, &counts).await?, "[7]");
    assert_eq!(read_typed_value(&client, &flag).await?, "true");
    assert_eq!(read_typed_value(&client, &code).await?, "[42]");
    assert_eq!(read_typed_value(&client, &label).await?, "1.5");

    std::fs::write(&points_file, updated)?;
    let applied = wait_for_line(
        &mut logs,
        "[ConfigReload]",
        "点位配置已增量应用（+0 -0 ~5）",
    )
    .await?;
    assert!(applied.contains("会话与订阅保持"), "{applied}");

    for (node_id, rank, dimensions) in [
        (temperature.clone(), 1, vec![0]),
        (counts.clone(), -1, Vec::new()),
        (flag.clone(), 1, vec![0]),
        (code.clone(), -1, Vec::new()),
        (label.clone(), 1, vec![0]),
    ] {
        assert_eq!(read_value_rank(&client, &node_id).await?, rank);
        assert_eq!(
            read_array_dimensions(&client, &node_id).await?,
            dimensions,
            "{} 的 ArrayDimensions 不正确",
            node_id
        );
    }

    assert_eq!(
        read_data_type(&client, &temperature).await?,
        ua::NodeId::ns0(UA_NS0ID_DOUBLE)
    );
    assert_eq!(
        read_data_type(&client, &counts).await?,
        ua::NodeId::ns0(UA_NS0ID_INT32)
    );
    assert_eq!(
        read_data_type(&client, &flag).await?,
        ua::NodeId::ns0(UA_NS0ID_INT32)
    );
    assert_eq!(
        read_data_type(&client, &code).await?,
        ua::NodeId::ns0(UA_NS0ID_STRING)
    );
    assert_eq!(
        read_data_type(&client, &label).await?,
        ua::NodeId::ns0(UA_NS0ID_DOUBLE)
    );
    assert_eq!(read_typed_value(&client, &temperature).await?, "[25.000]");
    assert_eq!(read_typed_value(&client, &counts).await?, "7");
    assert_eq!(read_typed_value(&client, &flag).await?, "[1]");
    assert_eq!(read_typed_value(&client, &code).await?, "42");
    assert_eq!(read_typed_value(&client, &label).await?, "[1.500]");

    write_typed_value(&client, &temperature, "[30.5]").await?;
    assert_eq!(read_typed_value(&client, &temperature).await?, "[30.500]");
    write_typed_value(&client, &counts, "8").await?;
    assert_eq!(read_typed_value(&client, &counts).await?, "8");
    write_typed_value(&client, &flag, "[0]").await?;
    assert_eq!(read_typed_value(&client, &flag).await?, "[0]");
    write_typed_value(&client, &code, "99").await?;
    assert_eq!(read_typed_value(&client, &code).await?, "99");
    write_typed_value(&client, &label, "[2.5]").await?;
    assert_eq!(read_typed_value(&client, &label).await?, "[2.500]");

    let _ = client.disconnect().await;
    let _ = server.kill();
    let _ = server.wait();
    Ok(())
}

/// 标量 Boolean/String 点位与其他标量之间按规范文本无损切换：迁移当前值、在线更新
/// DataType 与数据源，保持原会话与点位节点不重建。
#[tokio::test]
async fn bool_and_string_point_data_type_changes_hot_reload_incrementally() -> Result<()> {
    let port = free_port()?;
    let endpoint = format!("opc.tcp://127.0.0.1:{port}");
    let initial = r#"[[objects]]
id = "Process"
browse_name = "Process"
display_name = "DTSP Process"

[[points]]
id = "Flag"
parent = "Process"
browse_name = "Flag"
display_name = "开关"
data_type = "boolean"
initial_value = true
access = "read_write"

[[points]]
id = "Label"
parent = "Process"
browse_name = "Label"
display_name = "标签"
data_type = "string"
initial_value = "42"
access = "read_write"

[[points]]
id = "Ratio"
parent = "Process"
browse_name = "Ratio"
display_name = "比例"
data_type = "double"
initial_value = 1.5
access = "read_write"

[[points]]
id = "TextNumber"
parent = "Process"
browse_name = "TextNumber"
display_name = "文本数值"
data_type = "string"
initial_value = "1.5"
access = "read_write"
"#;
    let updated = r#"[[objects]]
id = "Process"
browse_name = "Process"
display_name = "DTSP Process"

[[points]]
id = "Flag"
parent = "Process"
browse_name = "Flag"
display_name = "开关"
data_type = "int32"
initial_value = 0
access = "read_write"

[[points]]
id = "Label"
parent = "Process"
browse_name = "Label"
display_name = "标签"
data_type = "int64"
initial_value = 0
access = "read_write"

[[points]]
id = "Ratio"
parent = "Process"
browse_name = "Ratio"
display_name = "比例"
data_type = "string"
initial_value = "0"
access = "read_write"

[[points]]
id = "TextNumber"
parent = "Process"
browse_name = "TextNumber"
display_name = "文本数值"
data_type = "double"
initial_value = 0.0
access = "read_write"
"#;
    let config = TempConfig::write(port, &common::server_toml(port), initial)?;
    let points_file = config.dir().join("config").join("points.toml");
    let (mut server, mut logs) = spawn_server_capture(config.dir())?;
    let client = wait_connectable(&endpoint).await?;
    let ns = resolve_namespace(&client, "urn:dtsp:opcua:lab").await?;
    let flag = ua::NodeId::string(ns, "Flag");
    let label = ua::NodeId::string(ns, "Label");
    let ratio = ua::NodeId::string(ns, "Ratio");
    let text_number = ua::NodeId::string(ns, "TextNumber");

    assert_eq!(read_typed_value(&client, &flag).await?, "true");
    assert_eq!(read_typed_value(&client, &label).await?, "42");
    assert_eq!(read_typed_value(&client, &ratio).await?, "1.500");
    assert_eq!(read_typed_value(&client, &text_number).await?, "1.5");

    std::fs::write(&points_file, updated)?;
    let applied = wait_for_line(
        &mut logs,
        "[ConfigReload]",
        "点位配置已增量应用（+0 -0 ~4）",
    )
    .await?;
    assert!(applied.contains("会话与订阅保持"), "{applied}");

    assert_eq!(
        read_data_type(&client, &flag).await?,
        ua::NodeId::ns0(open62541_sys::UA_NS0ID_INT32)
    );
    assert_eq!(
        read_data_type(&client, &label).await?,
        ua::NodeId::ns0(open62541_sys::UA_NS0ID_INT64)
    );
    assert_eq!(
        read_data_type(&client, &ratio).await?,
        ua::NodeId::ns0(open62541_sys::UA_NS0ID_STRING)
    );
    assert_eq!(
        read_data_type(&client, &text_number).await?,
        ua::NodeId::ns0(open62541_sys::UA_NS0ID_DOUBLE)
    );
    assert_eq!(read_typed_value(&client, &flag).await?, "1");
    assert_eq!(read_typed_value(&client, &label).await?, "42");
    assert_eq!(read_typed_value(&client, &ratio).await?, "1.5");
    assert_eq!(read_typed_value(&client, &text_number).await?, "1.500");

    write_typed_value(&client, &flag, "0").await?;
    assert_eq!(read_typed_value(&client, &flag).await?, "0");
    write_typed_value(&client, &label, "7").await?;
    assert_eq!(read_typed_value(&client, &label).await?, "7");
    write_typed_value(&client, &ratio, "2.5").await?;
    assert_eq!(read_typed_value(&client, &ratio).await?, "2.5");
    write_typed_value(&client, &text_number, "2.5").await?;
    assert_eq!(read_typed_value(&client, &text_number).await?, "2.500");

    let _ = client.disconnect().await;
    let _ = server.kill();
    let _ = server.wait();
    Ok(())
}

/// 结构类型字段重排与增删：增量前置新版自定义 UA_DataType，迁移结构点位当前值、数据源与
/// 类型成员声明/实例成员值，已有订阅继续收到更新。
#[tokio::test]
async fn struct_field_changes_hot_reload_incrementally() -> Result<()> {
    tokio::task::LocalSet::new()
        .run_until(Box::pin(
            struct_field_changes_hot_reload_incrementally_inner(),
        ))
        .await
}

async fn struct_field_changes_hot_reload_incrementally_inner() -> Result<()> {
    let port = free_port()?;
    let endpoint = format!("opc.tcp://127.0.0.1:{port}");
    let initial = r#"[[objects]]
id = "Process"
browse_name = "Process"
display_name = "Process"

[[enums]]
id = "RunMode"
display_name = "运行模式"
variants = [ { name = "Idle", value = 0 }, { name = "Run", value = 1 } ]

[[struct_types]]
id = "RunInfo"
display_name = "运行信息"
fields = [
  { name = "Kp", data_type = "double" },
  { name = "Mode", data_type = "enum", enum_type = "RunMode" },
  { name = "Label", data_type = "string" },
]

[[object_types]]
id = "DeviceType"
display_name = "设备类型"
members = [
  { browse_name = "Info", display_name = "信息", data_type = "structure", struct_type = "RunInfo", initial_value = { Kp = 1.0, Mode = "Run", Label = "init" }, access = "read_write" },
]

[[variable_types]]
id = "MonitorType"
display_name = "监视类型"
members = [
  { browse_name = "Sample", display_name = "样本", data_type = "structure", struct_type = "RunInfo", initial_value = { Kp = 1.0, Mode = "Run", Label = "init" }, access = "read_write" },
]

[[objects]]
id = "Device"
parent = "Process"
browse_name = "Device"
display_name = "设备"
type_definition = "DeviceType"

[[points]]
id = "RunInfoPoint"
parent = "Process"
browse_name = "RunInfoPoint"
display_name = "运行信息点"
data_type = "structure"
struct_type = "RunInfo"
initial_value = { Kp = 1.0, Mode = "Run", Label = "init" }
access = "read_write"

[[points]]
id = "Monitored"
parent = "Process"
browse_name = "Monitored"
display_name = "监视点位"
data_type = "double"
initial_value = 0.0
type_definition = "MonitorType"
access = "read_write"
"#;
    // 第一阶段：只重排字段，点位与成员配置保持不变，现有成员节点原位刷新。
    let reordered = initial.replace(
        r#"fields = [
  { name = "Kp", data_type = "double" },
  { name = "Mode", data_type = "enum", enum_type = "RunMode" },
  { name = "Label", data_type = "string" },
]"#,
        r#"fields = [
  { name = "Label", data_type = "string" },
  { name = "Mode", data_type = "enum", enum_type = "RunMode" },
  { name = "Kp", data_type = "double" },
]"#,
    );
    // 第二阶段：删除 Label、新增 Count 并调整字段顺序，初始值随新定义更新（成员节点重建）。
    let expanded = initial
        .replace(
            r#"fields = [
  { name = "Kp", data_type = "double" },
  { name = "Mode", data_type = "enum", enum_type = "RunMode" },
  { name = "Label", data_type = "string" },
]"#,
            r#"fields = [
  { name = "Mode", data_type = "enum", enum_type = "RunMode" },
  { name = "Kp", data_type = "double" },
  { name = "Count", data_type = "int32" },
]"#,
        )
        .replace(
            r#"initial_value = { Kp = 1.0, Mode = "Run", Label = "init" }"#,
            r#"initial_value = { Mode = "Idle", Kp = 2.0, Count = 3 }"#,
        );
    // 第三阶段：仅把 Count 从 int32 改为 int64，点位与成员配置保持不变，现有节点原位迁移。
    let typed_changed = expanded.replace(
        r#"{ name = "Count", data_type = "int32" }"#,
        r#"{ name = "Count", data_type = "int64" }"#,
    );
    assert!(reordered.contains(r#"name = "Label""#), "测试配置替换失败");
    assert!(expanded.contains(r#"name = "Count""#), "测试配置替换失败");
    assert!(!expanded.contains("Label"), "测试配置替换失败");
    assert!(
        typed_changed.contains(r#"data_type = "int64""#),
        "测试配置替换失败"
    );

    let config = TempConfig::write(port, &common::server_toml(port), initial)?;
    let points_file = config.dir().join("config").join("points.toml");
    let (mut server, mut logs) = spawn_server_capture(config.dir())?;

    let client = wait_connectable(&endpoint).await?;
    let ns = resolve_namespace(&client, "urn:dtsp:opcua:lab").await?;
    let run_info_point = ua::NodeId::string(ns, "RunInfoPoint");
    let device = ua::NodeId::string(ns, "Device");
    let device_type = ua::NodeId::string(ns, "DeviceType");
    let monitor_type = ua::NodeId::string(ns, "MonitorType");
    let monitored = ua::NodeId::string(ns, "Monitored");
    let device_info = aggregate_child(&client, &device, "Info").await?;
    let device_type_info = aggregate_child(&client, &device_type, "Info").await?;
    let monitor_type_sample = aggregate_child(&client, &monitor_type, "Sample").await?;
    let monitored_sample = aggregate_child(&client, &monitored, "Sample").await?;

    write_typed_value(
        &client,
        &run_info_point,
        r#"{"Kp":5.5,"Mode":"Run","Label":"live"}"#,
    )
    .await
    .with_context(|| "写 RunInfoPoint 失败")?;
    write_typed_value(
        &client,
        &device_info,
        r#"{"Kp":7.25,"Mode":"Run","Label":"member"}"#,
    )
    .await
    .with_context(|| "写 Device.Info 失败")?;
    write_typed_value(
        &client,
        &device_type_info,
        r#"{"Kp":3.0,"Mode":"Run","Label":"decl"}"#,
    )
    .await
    .with_context(|| "写 DeviceType.Info 失败")?;
    write_typed_value(
        &client,
        &monitor_type_sample,
        r#"{"Kp":4.0,"Mode":"Run","Label":"vtype"}"#,
    )
    .await
    .with_context(|| "写 MonitorType.Sample 失败")?;
    write_typed_value(
        &client,
        &monitored_sample,
        r#"{"Kp":6.0,"Mode":"Run","Label":"memberpoint"}"#,
    )
    .await
    .with_context(|| "写 Monitored.Sample 失败")?;

    let (sub_tx, mut sub_rx) = mpsc::unbounded_channel();
    let subscription = SubscriptionSession::start(
        &client,
        &[("RunInfoPoint".to_owned(), run_info_point.clone())],
        sub_tx,
        SubscriptionOptions::default(),
    )
    .await?;

    std::fs::write(&points_file, &reordered)?;
    let applied = wait_for_line(&mut logs, "[ConfigReload]", "点位配置已增量应用").await?;
    assert!(applied.contains("会话与订阅保持"), "{applied}");

    let assert_reordered =
        |schema: &StructSchema, text: &str, kp: &str, label: &str, owner: &str| {
            assert_eq!(
                schema
                    .fields
                    .iter()
                    .map(|field| field.name.as_str())
                    .collect::<Vec<_>>(),
                vec!["Label", "Mode", "Kp"],
                "{owner} schema 应反映新字段顺序"
            );
            assert_eq!(schema.fields[0].kind, StructFieldKind::String, "{owner}");
            assert_eq!(schema.fields[1].kind, StructFieldKind::Enum, "{owner}");
            assert_eq!(schema.fields[2].kind, StructFieldKind::Double, "{owner}");
            assert!(text.contains(&format!("\"Kp\":{kp}")), "{owner}: {text}");
            assert!(text.contains("\"Mode\":1"), "{owner}: {text}");
            assert!(
                text.contains(&format!("\"Label\":\"{label}\"")),
                "{owner}: {text}"
            );
        };
    let (schema, text) = read_struct_schema_value(&client, &run_info_point).await?;
    assert_reordered(&schema, &text, "5.5", "live", "RunInfoPoint");
    let (schema, text) = read_struct_schema_value(&client, &device_info).await?;
    assert_reordered(&schema, &text, "7.25", "member", "Device.Info");
    let (schema, text) = read_struct_schema_value(&client, &device_type_info).await?;
    assert_reordered(&schema, &text, "3.0", "decl", "DeviceType.Info");
    let (schema, text) = read_struct_schema_value(&client, &monitor_type_sample).await?;
    assert_reordered(&schema, &text, "4.0", "vtype", "MonitorType.Sample");
    let (schema, text) = read_struct_schema_value(&client, &monitored_sample).await?;
    assert_reordered(&schema, &text, "6.0", "memberpoint", "Monitored.Sample");

    // 第二阶段：结构点位当前值继续迁移；成员节点因配置初始值变化重建为新定义值。
    std::fs::write(&points_file, &expanded)?;
    let applied = wait_for_line(&mut logs, "[ConfigReload]", "点位配置已增量应用").await?;
    assert!(applied.contains("会话与订阅保持"), "{applied}");

    let (schema, text) = read_struct_schema_value(&client, &run_info_point).await?;
    assert_eq!(
        schema
            .fields
            .iter()
            .map(|field| field.name.as_str())
            .collect::<Vec<_>>(),
        vec!["Mode", "Kp", "Count"]
    );
    assert_eq!(schema.fields[0].kind, StructFieldKind::Enum);
    assert_eq!(schema.fields[1].kind, StructFieldKind::Double);
    assert_eq!(schema.fields[2].kind, StructFieldKind::Int32);
    assert!(text.contains("\"Kp\":5.5"), "{text}");
    assert!(text.contains("\"Mode\":1"), "{text}");
    assert!(text.contains("\"Count\":3"), "{text}");
    assert!(!text.contains("Label"), "{text}");

    let current_device_info = aggregate_child(&client, &device, "Info").await?;
    for (node, owner) in [
        (&current_device_info, "Device.Info"),
        (
            &aggregate_child(&client, &device_type, "Info").await?,
            "DeviceType.Info",
        ),
        (
            &aggregate_child(&client, &monitor_type, "Sample").await?,
            "MonitorType.Sample",
        ),
        (
            &aggregate_child(&client, &monitored, "Sample").await?,
            "Monitored.Sample",
        ),
    ] {
        let (schema, text) = read_struct_schema_value(&client, node).await?;
        assert_eq!(
            schema
                .fields
                .iter()
                .map(|field| field.name.as_str())
                .collect::<Vec<_>>(),
            vec!["Mode", "Kp", "Count"],
            "{owner}"
        );
        assert!(text.contains("\"Kp\":2.0"), "{owner}: {text}");
        assert!(text.contains("\"Mode\":0"), "{owner}: {text}");
        assert!(text.contains("\"Count\":3"), "{owner}: {text}");
        assert!(!text.contains("Label"), "{owner}: {text}");
    }

    while sub_rx.try_recv().is_ok() {}
    write_typed_value(
        &client,
        &run_info_point,
        r#"{"Mode":"Idle","Kp":9.0,"Count":7}"#,
    )
    .await?;
    let (_, text) = read_struct_schema_value(&client, &run_info_point).await?;
    assert!(text.contains("\"Kp\":9.0"), "{text}");
    assert!(text.contains("\"Mode\":0"), "{text}");
    assert!(text.contains("\"Count\":7"), "{text}");
    let notified = timeout(Duration::from_secs(5), async {
        while let Some(update) = sub_rx.recv().await {
            if update.point_id == "RunInfoPoint" && update.value.is_some() {
                return true;
            }
        }
        false
    })
    .await
    .unwrap_or(false);
    assert!(notified, "结构字段更新后原订阅应继续收到 RunInfoPoint 更新");

    // 第三阶段：字段类型变化按字段名匹配时类型不一致回退新初始值，配置未变则节点原位刷新。
    std::fs::write(&points_file, &typed_changed)?;
    let applied = wait_for_line(&mut logs, "[ConfigReload]", "点位配置已增量应用").await?;
    assert!(applied.contains("会话与订阅保持"), "{applied}");
    let (schema, text) = read_struct_schema_value(&client, &run_info_point).await?;
    assert_eq!(
        schema
            .fields
            .iter()
            .map(|field| field.kind)
            .collect::<Vec<_>>(),
        vec![
            StructFieldKind::Enum,
            StructFieldKind::Double,
            StructFieldKind::Int64
        ]
    );
    assert!(text.contains(r#""Kp":9.0"#), "{text}");
    assert!(text.contains(r#""Mode":0"#), "{text}");
    assert!(
        text.contains(r#""Count":3"#),
        "Count 类型变化应回退新初始值: {text}"
    );
    let (schema, text) = read_struct_schema_value(&client, &current_device_info).await?;
    assert_eq!(schema.fields[2].kind, StructFieldKind::Int64);
    assert!(text.contains(r#""Kp":2.0"#), "{text}");
    assert!(text.contains(r#""Count":3"#), "{text}");

    while sub_rx.try_recv().is_ok() {}
    write_typed_value(
        &client,
        &run_info_point,
        r#"{"Mode":"Run","Kp":1.5,"Count":11}"#,
    )
    .await?;
    let (_, text) = read_struct_schema_value(&client, &run_info_point).await?;
    assert!(text.contains(r#""Kp":1.5"#), "{text}");
    assert!(text.contains(r#""Mode":1"#), "{text}");
    assert!(text.contains(r#""Count":11"#), "{text}");
    let notified = timeout(Duration::from_secs(5), async {
        while let Some(update) = sub_rx.recv().await {
            if update.point_id == "RunInfoPoint" && update.value.is_some() {
                return true;
            }
        }
        false
    })
    .await
    .unwrap_or(false);
    assert!(notified, "字段类型变化后原订阅应继续收到 RunInfoPoint 更新");

    drop(subscription);
    let _ = client.disconnect().await;
    let _ = server.kill();
    let _ = server.wait();
    Ok(())
}

/// 对象/自定义类型/类型定义/点位整体迁移 namespace：同一会话内增量迁移 NodeId、引用、
/// 自定义 UA_DataType 与成员值，无关节点的订阅保持，被迁移节点旧 NodeId 失效。
#[tokio::test]
async fn namespace_change_migrates_custom_types_and_members_incrementally() -> Result<()> {
    tokio::task::LocalSet::new()
        .run_until(Box::pin(
            namespace_change_migrates_custom_types_and_members_incrementally_inner(),
        ))
        .await
}

async fn namespace_change_migrates_custom_types_and_members_incrementally_inner() -> Result<()> {
    let port = free_port()?;
    let endpoint = format!("opc.tcp://127.0.0.1:{port}");
    let initial = r#"[[objects]]
id = "Anchor"
browse_name = "Anchor"
display_name = "Anchor"

[[objects]]
id = "Process"
browse_name = "Process"
display_name = "Process"

[[enums]]
id = "RunMode"
display_name = "运行模式"
variants = [ { name = "Idle", value = 0 }, { name = "Run", value = 1 } ]

[[struct_types]]
id = "RunInfo"
display_name = "运行信息"
fields = [
  { name = "Kp", data_type = "double" },
  { name = "Mode", data_type = "enum", enum_type = "RunMode" },
]

[[object_types]]
id = "DeviceType"
display_name = "设备类型"
members = [
  { browse_name = "Info", display_name = "信息", data_type = "structure", struct_type = "RunInfo", initial_value = { Kp = 1.0, Mode = "Run" }, access = "read_write" },
  { browse_name = "Mode", display_name = "模式", data_type = "enum", enum_type = "RunMode", initial_value = "Run", access = "read_write" },
]

[[variable_types]]
id = "MonitorType"
display_name = "监视类型"
data_type = "double"
members = [
  { browse_name = "Sample", display_name = "样本", data_type = "structure", struct_type = "RunInfo", initial_value = { Kp = 1.0, Mode = "Run" }, access = "read_write" },
]

[[variable_types]]
id = "ModeValueType"
display_name = "模式值类型"
data_type = "enum"
enum_type = "RunMode"

[[event_types]]
id = "AlarmType"
display_name = "报警类型"
fields = [
  { name = "Message", data_type = "string" },
]

[[objects]]
id = "Device"
parent = "Process"
browse_name = "Device"
display_name = "设备"
type_definition = "DeviceType"

[[points]]
id = "StablePoint"
parent = "Anchor"
browse_name = "StablePoint"
display_name = "稳定点位"
data_type = "double"
initial_value = 1.0
access = "read_write"

[[points]]
id = "Counter"
parent = "Process"
browse_name = "Counter"
display_name = "计数"
data_type = "int64"
initial_value = 5
access = "read_write"

[[points]]
id = "RunInfoPoint"
parent = "Process"
browse_name = "RunInfoPoint"
display_name = "运行信息点"
data_type = "structure"
struct_type = "RunInfo"
initial_value = { Kp = 2.0, Mode = "Run" }
access = "read_write"

[[points]]
id = "ModePoint"
parent = "Process"
browse_name = "ModePoint"
display_name = "模式点位"
data_type = "enum"
enum_type = "RunMode"
initial_value = "Run"
access = "read_write"

[[points]]
id = "ModeValue"
parent = "Process"
browse_name = "ModeValue"
display_name = "模式值"
data_type = "enum"
enum_type = "RunMode"
type_definition = "ModeValueType"
initial_value = "Run"
access = "read_write"

[[points]]
id = "Monitored"
parent = "Process"
browse_name = "Monitored"
display_name = "监视点位"
data_type = "double"
initial_value = 0.0
type_definition = "MonitorType"
access = "read_write"
"#;
    let moved_ids = [
        "Process",
        "Device",
        "RunMode",
        "RunInfo",
        "DeviceType",
        "MonitorType",
        "ModeValueType",
        "AlarmType",
        "Counter",
        "RunInfoPoint",
        "ModePoint",
        "ModeValue",
        "Monitored",
    ];
    let mut updated = initial.to_owned();
    for id in moved_ids {
        let needle = format!("id = \"{id}\"\n");
        let replacement = format!("id = \"{id}\"\nnamespace = \"urn:dtsp:opcua:aux\"\n");
        assert!(updated.contains(&needle), "测试配置缺少 {id}");
        updated = updated.replacen(&needle, &replacement, 1);
    }
    let config = TempConfig::write(
        port,
        &common::server_toml_with_namespaces(port, &["urn:dtsp:opcua:lab", "urn:dtsp:opcua:aux"]),
        initial,
    )?;
    let points_file = config.dir().join("config").join("points.toml");
    let (mut server, mut logs) = spawn_server_capture(config.dir())?;

    let client = wait_connectable(&endpoint).await?;
    let lab_ns = resolve_namespace(&client, "urn:dtsp:opcua:lab").await?;
    let aux_ns = resolve_namespace(&client, "urn:dtsp:opcua:aux").await?;
    let old_process = ua::NodeId::string(lab_ns, "Process");
    let old_device = ua::NodeId::string(lab_ns, "Device");
    let old_run_mode = ua::NodeId::string(lab_ns, "RunMode");
    let old_run_info = ua::NodeId::string(lab_ns, "RunInfo");
    let old_device_type = ua::NodeId::string(lab_ns, "DeviceType");
    let old_monitor_type = ua::NodeId::string(lab_ns, "MonitorType");
    let old_alarm_type = ua::NodeId::string(lab_ns, "AlarmType");
    let old_run_info_point = ua::NodeId::string(lab_ns, "RunInfoPoint");
    let old_mode_point = ua::NodeId::string(lab_ns, "ModePoint");
    let stable_point = ua::NodeId::string(lab_ns, "StablePoint");

    let device_info = aggregate_child(&client, &old_device, "Info").await?;
    let device_mode = aggregate_child(&client, &old_device, "Mode").await?;
    let device_type_info = aggregate_child(&client, &old_device_type, "Info").await?;
    let monitor_type_sample = aggregate_child(&client, &old_monitor_type, "Sample").await?;
    let monitored_sample =
        aggregate_child(&client, &ua::NodeId::string(lab_ns, "Monitored"), "Sample").await?;

    write_typed_value(&client, &old_run_info_point, r#"{"Kp":5.5,"Mode":"Run"}"#).await?;
    write_typed_value(&client, &device_info, r#"{"Kp":7.25,"Mode":"Run"}"#).await?;
    write_typed_value(&client, &device_type_info, r#"{"Kp":3.0,"Mode":"Run"}"#).await?;
    write_typed_value(&client, &monitor_type_sample, r#"{"Kp":4.0,"Mode":"Run"}"#).await?;
    write_typed_value(&client, &monitored_sample, r#"{"Kp":6.0,"Mode":"Run"}"#).await?;
    write_typed_value(&client, &old_mode_point, "Idle").await?;
    write_typed_value(&client, &device_mode, "Idle").await?;

    let (sub_tx, mut sub_rx) = mpsc::unbounded_channel();
    let subscription = SubscriptionSession::start(
        &client,
        &[("StablePoint".to_owned(), stable_point.clone())],
        sub_tx,
        SubscriptionOptions::default(),
    )
    .await?;

    std::fs::write(&points_file, &updated)?;
    let applied = wait_for_line(&mut logs, "[ConfigReload]", "点位配置已增量应用").await?;
    assert!(applied.contains("会话与订阅保持"), "{applied}");

    let process = ua::NodeId::string(aux_ns, "Process");
    let device = ua::NodeId::string(aux_ns, "Device");
    let run_mode = ua::NodeId::string(aux_ns, "RunMode");
    let run_info = ua::NodeId::string(aux_ns, "RunInfo");
    let device_type = ua::NodeId::string(aux_ns, "DeviceType");
    let monitor_type = ua::NodeId::string(aux_ns, "MonitorType");
    let mode_value_type = ua::NodeId::string(aux_ns, "ModeValueType");
    let alarm_type = ua::NodeId::string(aux_ns, "AlarmType");
    let run_info_point = ua::NodeId::string(aux_ns, "RunInfoPoint");
    let mode_point = ua::NodeId::string(aux_ns, "ModePoint");
    let mode_value = ua::NodeId::string(aux_ns, "ModeValue");
    let monitored = ua::NodeId::string(aux_ns, "Monitored");

    // 旧命名空间节点全部失效，新命名空间节点与类型定义可浏览/读取。
    for old in [
        &old_process,
        &old_device,
        &old_run_mode,
        &old_run_info,
        &old_device_type,
        &old_monitor_type,
        &old_alarm_type,
        &old_run_info_point,
        &old_mode_point,
    ] {
        assert_eq!(
            read_browse_name_text(&client, old).await?,
            None,
            "旧节点 {old:?} 应已迁移"
        );
    }
    for moved in [
        &run_mode,
        &run_info,
        &device_type,
        &monitor_type,
        &mode_value_type,
        &alarm_type,
        &process,
    ] {
        assert!(read_browse_name_text(&client, moved).await?.is_some());
    }
    let alarm_message = aggregate_child(&client, &alarm_type, "Message").await?;
    assert_eq!(
        read_browse_name_text(&client, &alarm_message)
            .await?
            .as_deref(),
        Some("Message"),
        "事件类型字段节点应随类型迁移"
    );
    let enum_values = read_enum_values(&client, &run_mode)
        .await?
        .context("迁移后的枚举类型应仍带 EnumValues")?;
    assert_eq!(
        enum_values
            .iter()
            .map(|entry| (entry.value, entry.label.as_str()))
            .collect::<Vec<_>>(),
        vec![(0, "Idle"), (1, "Run")]
    );
    assert_eq!(
        read_data_type(&client, &mode_point).await?,
        run_mode,
        "枚举点位 DataType 应指向迁移后的枚举节点"
    );
    assert_eq!(read_typed_value(&client, &mode_point).await?, "0");
    write_typed_value(&client, &mode_point, "Run").await?;
    assert_eq!(read_typed_value(&client, &mode_point).await?, "1");
    assert_eq!(
        read_data_type(&client, &mode_value).await?,
        run_mode,
        "根类型引用枚举的 VariableType 重建后 DataType 应保持"
    );
    assert_eq!(
        read_data_type(&client, &run_info_point).await?,
        run_info,
        "结构点位 DataType 应指向迁移后的结构节点"
    );
    let (schema, text) = read_struct_schema_value(&client, &run_info_point).await?;
    assert_eq!(schema.fields.len(), 2);
    assert!(text.contains("\"Kp\":5.5"), "{text}");
    assert!(text.contains("\"Mode\":1"), "{text}");

    let current_device_info = aggregate_child(&client, &device, "Info").await?;
    let current_device_mode = aggregate_child(&client, &device, "Mode").await?;
    let current_device_type_info = aggregate_child(&client, &device_type, "Info").await?;
    let current_monitor_type_sample = aggregate_child(&client, &monitor_type, "Sample").await?;
    let current_monitored_sample = aggregate_child(&client, &monitored, "Sample").await?;
    assert_eq!(
        read_data_type(&client, &current_device_mode).await?,
        run_mode
    );
    assert_eq!(read_typed_value(&client, &current_device_mode).await?, "0");
    for (node, owner, kp) in [
        (&current_device_info, "Device.Info", "7.25"),
        (&current_device_type_info, "DeviceType.Info", "3.0"),
        (&current_monitor_type_sample, "MonitorType.Sample", "4.0"),
        (&current_monitored_sample, "Monitored.Sample", "6.0"),
    ] {
        assert_eq!(read_data_type(&client, node).await?, run_info, "{owner}");
        let (_, text) = read_struct_schema_value(&client, node).await?;
        assert!(text.contains(&format!("\"Kp\":{kp}")), "{owner}: {text}");
        assert!(text.contains("\"Mode\":1"), "{owner}: {text}");
    }

    // 无关点位订阅保持，会话仍可正常写入并接收通知。
    while sub_rx.try_recv().is_ok() {}
    write_typed_value(&client, &stable_point, "2.0").await?;
    assert_eq!(read_typed_value(&client, &stable_point).await?, "2.000");
    let notified = timeout(Duration::from_secs(5), async {
        while let Some(update) = sub_rx.recv().await {
            if update.point_id == "StablePoint"
                && update
                    .value
                    .as_deref()
                    .is_some_and(|value| value.starts_with('2'))
            {
                return true;
            }
        }
        false
    })
    .await
    .unwrap_or(false);
    assert!(notified, "无关点位订阅应在命名空间迁移后保持生效");

    drop(subscription);
    let _ = client.disconnect().await;
    let _ = server.kill();
    let _ = server.wait();
    Ok(())
}

async fn aggregate_child(
    client: &open62541::AsyncClient,
    parent_node_id: &ua::NodeId,
    name: &str,
) -> Result<ua::NodeId> {
    let browse = ua::BrowseDescription::default()
        .with_node_id(parent_node_id)
        .with_reference_type_id(&ua::NodeId::ns0(UA_NS0ID_AGGREGATES))
        .with_include_subtypes(true);
    let (references, _) = client
        .browse(&browse)
        .await
        .with_context(|| format!("浏览父节点 {parent_node_id:?} 查找 {name} 失败"))?;
    references
        .iter()
        .find(|reference| reference.browse_name().name().as_str() == Some(name))
        .map(|reference| reference.node_id().node_id().clone())
        .with_context(|| format!("找不到聚合子节点 {name}"))
}

async fn read_struct_schema_value(
    client: &open62541::AsyncClient,
    node_id: &ua::NodeId,
) -> Result<(StructSchema, String)> {
    let metadata = read_point_metadata(client, node_id).await?;
    let schema = metadata.struct_schema.context("节点应带 struct_schema")?;
    let text = read_typed_value_with_schema(client, node_id, Some(&schema))
        .await
        .with_context(|| format!("读取结构节点 {node_id:?} 的值失败"))?;
    Ok((schema, text))
}

/// 触发整代重建的变更同时包含标量数据类型切换：回退路径也必须完成当前值迁移。
/// 命名空间暴露状态在已暴露与未暴露 URI 之间切换：增量隐藏旧节点并在重新暴露时按新配置
/// 重建类型/对象/点位/View，会话与无关点位订阅保持，PointStore 中的点位当前值跨隐藏保持。
#[tokio::test]
async fn namespace_exposure_change_hides_and_restores_nodes_incrementally() -> Result<()> {
    tokio::task::LocalSet::new()
        .run_until(Box::pin(
            namespace_exposure_change_hides_and_restores_nodes_incrementally_inner(),
        ))
        .await
}

async fn namespace_exposure_change_hides_and_restores_nodes_incrementally_inner() -> Result<()> {
    let port = free_port()?;
    let endpoint = format!("opc.tcp://127.0.0.1:{port}");
    let initial = r#"[[objects]]
id = "Anchor"
browse_name = "Anchor"
display_name = "Anchor"

[[objects]]
id = "Process"
browse_name = "Process"
display_name = "Process"

[[enums]]
id = "RunMode"
display_name = "运行模式"
variants = [ { name = "Idle", value = 0 }, { name = "Run", value = 1 } ]

[[struct_types]]
id = "RunInfo"
display_name = "运行信息"
fields = [
  { name = "Kp", data_type = "double" },
  { name = "Mode", data_type = "enum", enum_type = "RunMode" },
]

[[object_types]]
id = "DeviceType"
display_name = "设备类型"
members = [
  { browse_name = "Info", display_name = "信息", data_type = "structure", struct_type = "RunInfo", initial_value = { Kp = 1.0, Mode = "Run" }, access = "read_write" },
  { browse_name = "Mode", display_name = "模式", data_type = "enum", enum_type = "RunMode", initial_value = "Run", access = "read_write" },
]

[[variable_types]]
id = "ModeValueType"
display_name = "模式值类型"
data_type = "enum"
enum_type = "RunMode"

[[event_types]]
id = "AlarmType"
display_name = "报警类型"
fields = [
  { name = "Message", data_type = "string" },
]

[[objects]]
id = "Device"
parent = "Process"
browse_name = "Device"
display_name = "设备"
type_definition = "DeviceType"

[[points]]
id = "StablePoint"
parent = "Anchor"
browse_name = "StablePoint"
display_name = "稳定点位"
data_type = "double"
initial_value = 1.0
access = "read_write"

[[points]]
id = "Valve"
parent = "Process"
browse_name = "Valve"
display_name = "阀门"
data_type = "double"
initial_value = 50.0
access = "read_write"

[[points]]
id = "ModePoint"
parent = "Process"
browse_name = "ModePoint"
display_name = "模式点位"
data_type = "enum"
enum_type = "RunMode"
initial_value = "Run"
access = "read_write"

[[points]]
id = "RunInfoPoint"
parent = "Process"
browse_name = "RunInfoPoint"
display_name = "运行信息点"
data_type = "structure"
struct_type = "RunInfo"
initial_value = { Kp = 2.0, Mode = "Run" }
access = "read_write"

[[points]]
id = "ModeValue"
parent = "Process"
browse_name = "ModeValue"
display_name = "模式值"
data_type = "enum"
enum_type = "RunMode"
type_definition = "ModeValueType"
initial_value = "Run"
access = "read_write"

[[views]]
id = "ProcessView"
display_name = "Process View"
nodes = ["Process"]
"#;
    let moved_ids = [
        "Process",
        "Device",
        "RunMode",
        "RunInfo",
        "DeviceType",
        "ModeValueType",
        "AlarmType",
        "Valve",
        "ModePoint",
        "RunInfoPoint",
        "ModeValue",
    ];
    let mut hidden = initial.to_owned();
    for id in moved_ids {
        let needle = format!("id = \"{id}\"\n");
        let replacement = format!("id = \"{id}\"\nnamespace = \"urn:dtsp:opcua:unexposed\"\n");
        assert!(hidden.contains(&needle), "测试配置缺少 {id}");
        hidden = hidden.replacen(&needle, &replacement, 1);
    }
    let config = TempConfig::write(
        port,
        &common::server_toml_with_namespaces(port, &["urn:dtsp:opcua:lab", "urn:dtsp:opcua:aux"]),
        initial,
    )?;
    let points_file = config.dir().join("config").join("points.toml");
    let (mut server, mut logs) = spawn_server_capture(config.dir())?;

    let client = wait_connectable(&endpoint).await?;
    let lab_ns = resolve_namespace(&client, "urn:dtsp:opcua:lab").await?;
    let stable_point = ua::NodeId::string(lab_ns, "StablePoint");
    let valve = ua::NodeId::string(lab_ns, "Valve");
    let run_info_point = ua::NodeId::string(lab_ns, "RunInfoPoint");
    let mode_point = ua::NodeId::string(lab_ns, "ModePoint");
    let mode_value = ua::NodeId::string(lab_ns, "ModeValue");
    let device = ua::NodeId::string(lab_ns, "Device");
    let run_mode = ua::NodeId::string(lab_ns, "RunMode");
    write_typed_value(&client, &valve, "60.0").await?;
    write_typed_value(&client, &run_info_point, r#"{"Kp":5.5,"Mode":"Run"}"#).await?;
    write_typed_value(&client, &mode_point, "Idle").await?;

    let (sub_tx, mut sub_rx) = mpsc::unbounded_channel();
    let subscription = SubscriptionSession::start(
        &client,
        &[("StablePoint".to_owned(), stable_point.clone())],
        sub_tx,
        SubscriptionOptions::default(),
    )
    .await?;

    // 第一阶段：移动到端点未暴露的 URI，旧节点从地址空间增量移除。
    std::fs::write(&points_file, &hidden)?;
    let applied = wait_for_line(&mut logs, "[ConfigReload]", "点位配置已增量应用").await?;
    assert!(applied.contains("会话与订阅保持"), "{applied}");

    for id in moved_ids {
        let node = ua::NodeId::string(lab_ns, id);
        assert_eq!(
            read_browse_name_text(&client, &node).await?,
            None,
            "{id} 在未暴露命名空间下应不可见"
        );
    }
    assert_eq!(
        read_browse_name_text(&client, &ua::NodeId::string(lab_ns, "ProcessView")).await?,
        None,
        "目标对象隐藏后 View 应一并增量移除"
    );
    assert_eq!(read_typed_value(&client, &stable_point).await?, "1.000");
    while sub_rx.try_recv().is_ok() {}
    write_typed_value(&client, &stable_point, "2.0").await?;
    let notified = timeout(Duration::from_secs(5), async {
        while let Some(update) = sub_rx.recv().await {
            if update.point_id == "StablePoint"
                && update
                    .value
                    .as_deref()
                    .is_some_and(|value| value.starts_with('2'))
            {
                return true;
            }
        }
        false
    })
    .await
    .unwrap_or(false);
    assert!(notified, "隐藏无关命名空间时订阅应保持生效");

    // 已因目标隐藏而未注册的 View，从配置中删除时应幂等跳过节点删除，不能触发回退重建。
    let hidden_without_view = hidden
        .split("\n[[views]]")
        .next()
        .context("隐藏配置缺少 View 段")?
        .to_owned();
    assert!(
        !hidden_without_view.contains("ProcessView"),
        "测试配置未移除 View"
    );
    std::fs::write(&points_file, &hidden_without_view)?;
    let applied = wait_for_line(&mut logs, "[ConfigReload]", "点位配置已增量应用").await?;
    assert!(applied.contains("会话与订阅保持"), "{applied}");
    assert_eq!(read_typed_value(&client, &stable_point).await?, "2.000");
    while sub_rx.try_recv().is_ok() {}
    write_typed_value(&client, &stable_point, "2.5").await?;
    let notified = timeout(Duration::from_secs(5), async {
        while let Some(update) = sub_rx.recv().await {
            if update.point_id == "StablePoint"
                && update
                    .value
                    .as_deref()
                    .is_some_and(|value| value.starts_with("2.5"))
            {
                return true;
            }
        }
        false
    })
    .await
    .unwrap_or(false);
    assert!(
        notified,
        "删除未注册的 View 不应重建 Server，原订阅应继续生效"
    );

    // 第二阶段：重新暴露同一 URI，类型/对象/点位/View 按新配置增量恢复，当前值保留。
    std::fs::write(&points_file, initial)?;
    let applied = wait_for_line(&mut logs, "[ConfigReload]", "点位配置已增量应用").await?;
    assert!(applied.contains("会话与订阅保持"), "{applied}");

    for id in moved_ids {
        let node = ua::NodeId::string(lab_ns, id);
        assert!(
            read_browse_name_text(&client, &node).await?.is_some(),
            "{id} 重新暴露后应恢复注册"
        );
    }
    assert!(
        read_browse_name_text(&client, &ua::NodeId::string(lab_ns, "ProcessView"))
            .await?
            .is_some(),
        "目标对象恢复后 View 应重新注册"
    );
    let enum_values = read_enum_values(&client, &run_mode)
        .await?
        .context("重新暴露的枚举应带 EnumValues")?;
    assert_eq!(
        enum_values
            .iter()
            .map(|entry| (entry.value, entry.label.as_str()))
            .collect::<Vec<_>>(),
        vec![(0, "Idle"), (1, "Run")]
    );
    assert_eq!(read_data_type(&client, &mode_point).await?, run_mode);
    assert_eq!(read_data_type(&client, &mode_value).await?, run_mode);
    let device_info = aggregate_child(&client, &device, "Info").await?;
    let device_mode = aggregate_child(&client, &device, "Mode").await?;
    assert_eq!(
        read_data_type(&client, &device_info).await?,
        ua::NodeId::string(lab_ns, "RunInfo")
    );
    assert_eq!(read_data_type(&client, &device_mode).await?, run_mode);
    let alarm_message =
        aggregate_child(&client, &ua::NodeId::string(lab_ns, "AlarmType"), "Message").await?;
    assert!(
        read_browse_name_text(&client, &alarm_message)
            .await?
            .is_some()
    );

    assert_eq!(read_typed_value(&client, &valve).await?, "60.000");
    assert_eq!(read_typed_value(&client, &mode_point).await?, "0");
    assert_eq!(read_typed_value(&client, &mode_value).await?, "1");
    let (_, text) = read_struct_schema_value(&client, &run_info_point).await?;
    assert!(text.contains("\"Kp\":5.5"), "{text}");
    assert!(text.contains("\"Mode\":1"), "{text}");

    while sub_rx.try_recv().is_ok() {}
    write_typed_value(&client, &stable_point, "3.0").await?;
    let notified = timeout(Duration::from_secs(5), async {
        while let Some(update) = sub_rx.recv().await {
            if update.point_id == "StablePoint"
                && update
                    .value
                    .as_deref()
                    .is_some_and(|value| value.starts_with('3'))
            {
                return true;
            }
        }
        false
    })
    .await
    .unwrap_or(false);
    assert!(notified, "重新暴露命名空间后订阅应继续生效");

    drop(subscription);
    let _ = client.disconnect().await;
    let _ = server.kill();
    let _ = server.wait();
    Ok(())
}

#[tokio::test]
async fn object_namespace_change_hot_reloads_incrementally() -> Result<()> {
    let port = free_port()?;
    let endpoint = format!("opc.tcp://127.0.0.1:{port}");
    let initial = r#"[[objects]]
id = "Process"
browse_name = "Process"
display_name = "Process"

[[points]]
id = "Valve"
parent = "Process"
browse_name = "Valve"
display_name = "Valve"
data_type = "double"
initial_value = 50.0
access = "read_write"
"#;
    let updated = initial
        .replace(
            "id = \"Process\"",
            "id = \"Process\"\nnamespace = \"urn:dtsp:opcua:aux\"",
        )
        .replace(
            "id = \"Valve\"",
            "id = \"Valve\"\nnamespace = \"urn:dtsp:opcua:aux\"",
        );
    assert!(
        updated.contains(r#"namespace = "urn:dtsp:opcua:aux""#),
        "测试配置替换失败"
    );
    let config = TempConfig::write(
        port,
        &common::server_toml_with_namespaces(port, &["urn:dtsp:opcua:lab", "urn:dtsp:opcua:aux"]),
        initial,
    )?;
    let points_file = config.dir().join("config").join("points.toml");
    let (mut server, mut logs) = spawn_server_capture(config.dir())?;

    let client = wait_connectable(&endpoint).await?;
    let ns = resolve_namespace(&client, "urn:dtsp:opcua:lab").await?;
    let aux_ns = resolve_namespace(&client, "urn:dtsp:opcua:aux").await?;
    let valve = ua::NodeId::string(ns, "Valve");
    let object_id = ua::NodeId::string(ns, "Process");
    assert_eq!(read_typed_value(&client, &valve).await?, "50.000");
    write_typed_value(&client, &valve, "51.0").await?;

    // 对象与点位一起迁移 namespace：保持会话增量应用，旧节点失效，新节点可读写并保留当前值。
    std::fs::write(&points_file, &updated)?;

    let applied = wait_for_line(&mut logs, "[ConfigReload]", "点位配置已增量应用").await?;
    assert!(applied.contains("对象 +0 -0 ~1"), "{applied}");
    assert!(applied.contains("会话与订阅保持"), "{applied}");
    let moved_valve = ua::NodeId::string(aux_ns, "Valve");
    let moved_object = ua::NodeId::string(aux_ns, "Process");
    assert_eq!(read_typed_value(&client, &moved_valve).await?, "51.000");
    write_typed_value(&client, &moved_valve, "1.0").await?;
    assert_eq!(read_typed_value(&client, &moved_valve).await?, "1.000");
    assert!(
        read_typed_value(&client, &valve).await.is_err(),
        "旧 namespace 下点位节点应不可读"
    );
    assert_eq!(
        read_browse_name_text(&client, &moved_object)
            .await?
            .as_deref(),
        Some("Process"),
        "迁移后对象节点应存在于新 namespace"
    );
    assert_eq!(
        read_browse_name_text(&client, &object_id).await?,
        None,
        "旧 namespace 下对象节点应不可读"
    );
    let _ = client.disconnect().await;
    let _ = server.kill();
    let _ = server.wait();
    Ok(())
}

/// 同一次重载删除父子类型链：按子类型先于父类型删除，避免 open62541 因仍存在子类型拒绝删除，
/// 保持会话增量应用。
#[tokio::test]
async fn deleting_type_hierarchy_hot_reloads_incrementally() -> Result<()> {
    let port = free_port()?;
    let endpoint = format!("opc.tcp://127.0.0.1:{port}");
    let initial = r#"[[objects]]
id = "Process"
browse_name = "Process"
display_name = "Process"

[[points]]
id = "Keep"
parent = "Process"
browse_name = "Keep"
display_name = "Keep"
data_type = "double"
initial_value = 1.5
access = "read_write"

[[struct_types]]
id = "ParentStruct"
display_name = "父结构"
fields = [
  { name = "ParentField", data_type = "double" },
]

[[struct_types]]
id = "ChildStruct"
display_name = "子结构"
super_type = "ns=2;s=ParentStruct"
fields = [
  { name = "ChildField", data_type = "double" },
]

[[object_types]]
id = "ParentObjType"
display_name = "父对象类型"
members = [
  { browse_name = "ParentMember", display_name = "父成员", data_type = "double" },
]

[[object_types]]
id = "ChildObjType"
display_name = "子对象类型"
super_type = "ParentObjType"
members = [
  { browse_name = "ChildMember", display_name = "子成员", data_type = "double" },
]

[[variable_types]]
id = "ParentVarType"
display_name = "父变量类型"
data_type = "double"
members = [
  { browse_name = "ParentValue", display_name = "父值", data_type = "double" },
]

[[variable_types]]
id = "ChildVarType"
display_name = "子变量类型"
super_type = "ParentVarType"
data_type = "double"
members = [
  { browse_name = "ChildValue", display_name = "子值", data_type = "double" },
]

[[event_types]]
id = "ParentEvent"
display_name = "父事件"
fields = [
  { name = "ParentField", data_type = "double" },
]

[[event_types]]
id = "ChildEvent"
display_name = "子事件"
super_type = "ParentEvent"
fields = [
  { name = "ChildField", data_type = "double" },
]
"#;
    let without_types = r#"[[objects]]
id = "Process"
browse_name = "Process"
display_name = "Process"

[[points]]
id = "Keep"
parent = "Process"
browse_name = "Keep"
display_name = "Keep"
data_type = "double"
initial_value = 1.5
access = "read_write"
"#;
    let config = TempConfig::write(port, &common::server_toml(port), initial)?;
    let points_file = config.dir().join("config").join("points.toml");
    let (mut server, mut logs) = spawn_server_capture(config.dir())?;

    let client = wait_connectable(&endpoint).await?;
    let ns = resolve_namespace(&client, "urn:dtsp:opcua:lab").await?;
    let type_ids = [
        "ParentStruct",
        "ChildStruct",
        "ParentObjType",
        "ChildObjType",
        "ParentVarType",
        "ChildVarType",
        "ParentEvent",
        "ChildEvent",
    ];
    for id in type_ids {
        assert!(
            read_browse_name_text(&client, &ua::NodeId::string(ns, id))
                .await?
                .is_some(),
            "初始配置应注册类型 {id}"
        );
    }

    std::fs::write(&points_file, without_types)?;
    let applied = wait_for_line(&mut logs, "[ConfigReload]", "点位配置已增量应用").await?;
    assert!(applied.contains("会话与订阅保持"), "{applied}");

    for id in type_ids {
        assert_eq!(
            read_browse_name_text(&client, &ua::NodeId::string(ns, id)).await?,
            None,
            "删除父子类型链后 {id} 应已移除"
        );
    }
    let keep = ua::NodeId::string(ns, "Keep");
    assert_eq!(read_typed_value(&client, &keep).await?, "1.500");
    write_typed_value(&client, &keep, "2.5").await?;
    assert_eq!(read_typed_value(&client, &keep).await?, "2.500");

    let _ = client.disconnect().await;
    let _ = server.kill();
    let _ = server.wait();
    Ok(())
}

/// 同一配置 ID 跨节点类别切换：旧类型节点先摘除子类型/实例引用并删除，再注册新类别节点；
/// 枚举→结构、VariableType→点位、ObjectType→对象、ObjectType→VariableType、EventType→枚举
/// 均增量完成，关联点位/对象同步更新类型定义与成员。
#[tokio::test]
async fn same_id_node_kind_transitions_hot_reload_incrementally() -> Result<()> {
    let port = free_port()?;
    let endpoint = format!("opc.tcp://127.0.0.1:{port}");
    let initial = r#"[[objects]]
id = "Process"
browse_name = "Process"
display_name = "Process"

[[points]]
id = "Keep"
parent = "Process"
browse_name = "Keep"
display_name = "Keep"
data_type = "double"
initial_value = 1.5
access = "read_write"

[[enums]]
id = "Mode"
display_name = "模式"
variants = [
  { name = "Idle", value = 0 },
  { name = "Run", value = 1 },
]

[[points]]
id = "ModePoint"
parent = "Process"
browse_name = "ModePoint"
display_name = "模式点位"
data_type = "enum"
enum_type = "Mode"
initial_value = "Run"
access = "read_write"

[[variable_types]]
id = "SignalType"
display_name = "信号类型"
data_type = "double"
members = [
  { browse_name = "Offset", display_name = "偏移", data_type = "double" },
]

[[points]]
id = "Bound"
parent = "Process"
browse_name = "Bound"
display_name = "绑定点位"
data_type = "double"
initial_value = 2.0
type_definition = "SignalType"
access = "read_write"

[[object_types]]
id = "DeviceType"
display_name = "设备类型"
members = [
  { browse_name = "Setpoint", display_name = "设定值", data_type = "double" },
]

[[objects]]
id = "Device"
parent = "Process"
browse_name = "Device"
display_name = "设备"
type_definition = "DeviceType"

[[object_types]]
id = "SwapType"
display_name = "切换类型"

[[object_types]]
id = "LegacyBaseType"
display_name = "旧父类型"

[[object_types]]
id = "LegacyDerivedType"
display_name = "旧子类型"
super_type = "LegacyBaseType"

[[event_types]]
id = "LegacyEvent"
display_name = "旧事件"
fields = [
  { name = "LegacyField", data_type = "double" },
]
"#;
    let updated = r#"[[objects]]
id = "Process"
browse_name = "Process"
display_name = "Process"

[[points]]
id = "Keep"
parent = "Process"
browse_name = "Keep"
display_name = "Keep"
data_type = "double"
initial_value = 1.5
access = "read_write"

[[struct_types]]
id = "Mode"
display_name = "模式结构"
fields = [
  { name = "value", data_type = "int32" },
]

[[points]]
id = "ModePoint"
parent = "Process"
browse_name = "ModePoint"
display_name = "模式点位"
data_type = "structure"
struct_type = "Mode"
initial_value = { value = 7 }
access = "read_write"

[[points]]
id = "SignalType"
parent = "Process"
browse_name = "SignalType"
display_name = "信号点位"
data_type = "double"
initial_value = 3.5
access = "read_write"

[[points]]
id = "Bound"
parent = "Process"
browse_name = "Bound"
display_name = "绑定点位"
data_type = "double"
initial_value = 2.0
access = "read_write"

[[objects]]
id = "DeviceType"
parent = "Process"
browse_name = "DeviceType"
display_name = "设备对象"

[[objects]]
id = "Device"
parent = "Process"
browse_name = "Device"
display_name = "设备"

[[variable_types]]
id = "SwapType"
display_name = "切换类型"
data_type = "double"

[[points]]
id = "SwapBound"
parent = "Process"
browse_name = "SwapBound"
display_name = "切换绑定点位"
data_type = "double"
initial_value = 4.0
type_definition = "SwapType"
access = "read_write"

[[points]]
id = "LegacyBaseType"
parent = "Process"
browse_name = "LegacyBaseType"
display_name = "旧父类型点位"
data_type = "double"
initial_value = 5.0
access = "read_write"

[[object_types]]
id = "LegacyDerivedType"
display_name = "旧子类型"

[[enums]]
id = "LegacyEvent"
display_name = "旧事件枚举"
variants = [
  { name = "Off", value = 0 },
  { name = "On", value = 1 },
]

[[points]]
id = "LegacyEventPoint"
parent = "Process"
browse_name = "LegacyEventPoint"
display_name = "旧事件枚举点位"
data_type = "enum"
enum_type = "LegacyEvent"
initial_value = "On"
access = "read_write"
"#;
    let config = TempConfig::write(port, &common::server_toml(port), initial)?;
    let points_file = config.dir().join("config").join("points.toml");
    let (mut server, mut logs) = spawn_server_capture(config.dir())?;

    let client = wait_connectable(&endpoint).await?;
    let ns = resolve_namespace(&client, "urn:dtsp:opcua:lab").await?;
    let mode_point = ua::NodeId::string(ns, "ModePoint");
    assert_eq!(read_typed_value(&client, &mode_point).await?, "1");

    std::fs::write(&points_file, updated)?;
    let applied = wait_for_line(&mut logs, "[ConfigReload]", "点位配置已增量应用").await?;
    assert!(applied.contains("会话与订阅保持"), "{applied}");

    // 枚举 Mode → 结构 Mode：引用它的 ModePoint 当前值重置为新结构初始值并可读写。
    let (schema, text) = read_struct_schema_value(&client, &mode_point).await?;
    assert_eq!(schema.fields.len(), 1);
    assert_eq!(schema.fields[0].name, "value");
    assert_eq!(schema.fields[0].kind, StructFieldKind::Int32);
    assert!(text.contains("\"value\":7"), "{text}");
    write_typed_value(&client, &mode_point, r#"{"value":9}"#).await?;
    let (_, text) = read_struct_schema_value(&client, &mode_point).await?;
    assert!(text.contains("\"value\":9"), "{text}");

    // VariableType SignalType → 点位 SignalType：原绑定点位改回默认类型定义并移除旧成员。
    let signal_type = ua::NodeId::string(ns, "SignalType");
    assert_eq!(read_typed_value(&client, &signal_type).await?, "3.500");
    let bound = ua::NodeId::string(ns, "Bound");
    assert_eq!(read_typed_value(&client, &bound).await?, "2.000");
    assert_eq!(
        type_definition_of(&client, &bound).await?,
        Some(ua::NodeId::ns0(
            open62541_sys::UA_NS0ID_BASEDATAVARIABLETYPE
        ))
    );
    assert!(
        !child_names(&client, &bound)
            .await?
            .iter()
            .any(|name| name == "Offset")
    );

    // ObjectType DeviceType → 对象 DeviceType：原对象改回默认类型定义并移除旧成员。
    let device_type = ua::NodeId::string(ns, "DeviceType");
    assert_eq!(
        read_browse_name_text(&client, &device_type)
            .await?
            .as_deref(),
        Some("DeviceType")
    );
    let device = ua::NodeId::string(ns, "Device");
    assert_eq!(
        type_definition_of(&client, &device).await?,
        Some(ua::NodeId::ns0(open62541_sys::UA_NS0ID_BASEOBJECTTYPE))
    );
    assert!(
        child_names(&client, &device)
            .await?
            .iter()
            .all(|name| name != "Setpoint")
    );

    // ObjectType SwapType → VariableType SwapType，并可直接被同批新增点位引用。
    let swap_type = ua::NodeId::string(ns, "SwapType");
    assert_eq!(
        read_browse_name_text(&client, &swap_type).await?.as_deref(),
        Some("SwapType")
    );
    let swap_bound = ua::NodeId::string(ns, "SwapBound");
    assert_eq!(read_typed_value(&client, &swap_bound).await?, "4.000");
    assert_eq!(
        type_definition_of(&client, &swap_bound).await?,
        Some(swap_type)
    );

    // ObjectType LegacyBaseType → 点位 LegacyBaseType：原派生子类型改挂默认父类型继续保留。
    let legacy_base = ua::NodeId::string(ns, "LegacyBaseType");
    assert_eq!(read_typed_value(&client, &legacy_base).await?, "5.000");
    let legacy_derived = ua::NodeId::string(ns, "LegacyDerivedType");
    assert_eq!(
        read_browse_name_text(&client, &legacy_derived)
            .await?
            .as_deref(),
        Some("LegacyDerivedType")
    );

    // EventType LegacyEvent → 枚举 LegacyEvent，新枚举点位可直接引用。
    let legacy_event = ua::NodeId::string(ns, "LegacyEvent");
    let legacy_point = ua::NodeId::string(ns, "LegacyEventPoint");
    assert_eq!(
        read_data_type(&client, &legacy_point).await?,
        legacy_event,
        "LegacyEventPoint 的 DataType 应指向同 ID 新枚举节点"
    );
    assert_eq!(read_typed_value(&client, &legacy_point).await?, "1");

    let keep = ua::NodeId::string(ns, "Keep");
    assert_eq!(read_typed_value(&client, &keep).await?, "1.500");

    let _ = client.disconnect().await;
    let _ = server.kill();
    let _ = server.wait();
    Ok(())
}

/// 同一次重载删除旧父对象，并将存活子对象与点位改挂到新父对象：
/// 旧父引用已随父对象删除而消失，更新父引用时应容错跳过并建立新父引用。
#[tokio::test]
async fn parent_removal_with_child_reparenting_hot_reloads_incrementally() -> Result<()> {
    let port = free_port()?;
    let endpoint = format!("opc.tcp://127.0.0.1:{port}");
    let initial = r#"[[objects]]
id = "Process"
browse_name = "Process"
display_name = "Process"

[[objects]]
id = "OldParent"
parent = "Process"
browse_name = "OldParent"
display_name = "旧父对象"

[[objects]]
id = "ChildObject"
parent = "OldParent"
browse_name = "ChildObject"
display_name = "子对象"

[[points]]
id = "ChildPoint"
parent = "OldParent"
browse_name = "ChildPoint"
display_name = "子点位"
data_type = "double"
initial_value = 6.5
access = "read_write"
"#;
    let updated = r#"[[objects]]
id = "Process"
browse_name = "Process"
display_name = "Process"

[[objects]]
id = "NewParent"
parent = "Process"
browse_name = "NewParent"
display_name = "新父对象"

[[objects]]
id = "ChildObject"
parent = "NewParent"
browse_name = "ChildObject"
display_name = "子对象"

[[points]]
id = "ChildPoint"
parent = "NewParent"
browse_name = "ChildPoint"
display_name = "子点位"
data_type = "double"
initial_value = 6.5
access = "read_write"
"#;
    let config = TempConfig::write(port, &common::server_toml(port), initial)?;
    let points_file = config.dir().join("config").join("points.toml");
    let (mut server, mut logs) = spawn_server_capture(config.dir())?;

    let client = wait_connectable(&endpoint).await?;
    let ns = resolve_namespace(&client, "urn:dtsp:opcua:lab").await?;
    let old_parent = ua::NodeId::string(ns, "OldParent");
    let new_parent = ua::NodeId::string(ns, "NewParent");
    assert_eq!(
        child_names(&client, &old_parent).await?,
        vec!["ChildPoint".to_owned()]
    );
    assert_eq!(
        read_browse_name_text(&client, &new_parent).await?,
        None,
        "新父对象初始不应存在"
    );
    assert_eq!(
        read_browse_name_text(&client, &ua::NodeId::string(ns, "ChildObject")).await?,
        Some("ChildObject".to_owned())
    );

    std::fs::write(&points_file, updated)?;
    let applied = wait_for_line(&mut logs, "[ConfigReload]", "点位配置已增量应用").await?;
    assert!(applied.contains("会话与订阅保持"), "{applied}");

    assert_eq!(
        read_browse_name_text(&client, &old_parent).await?,
        None,
        "旧父对象应已删除"
    );
    assert_eq!(
        child_names(&client, &new_parent).await?,
        vec!["ChildPoint".to_owned()]
    );
    let (organized, _) = client
        .browse(
            &ua::BrowseDescription::default()
                .with_node_id(&new_parent)
                .with_reference_type_id(&ua::NodeId::ns0(open62541_sys::UA_NS0ID_ORGANIZES))
                .with_include_subtypes(true),
        )
        .await?;
    assert!(
        organized
            .iter()
            .any(|reference| { reference.browse_name().name().as_str() == Some("ChildObject") }),
        "ChildObject 应已改挂到 NewParent 下"
    );
    let child_point = ua::NodeId::string(ns, "ChildPoint");
    assert_eq!(read_typed_value(&client, &child_point).await?, "6.500");
    write_typed_value(&client, &child_point, "7.5").await?;
    assert_eq!(read_typed_value(&client, &child_point).await?, "7.500");

    let _ = client.disconnect().await;
    let _ = server.kill();
    let _ = server.wait();
    Ok(())
}

/// 旧父对象迁移命名空间时，本次改挂到其他父对象（留在原命名空间或改到新命名空间）的子对象与点位
/// 不应被聚合子树迁移误带走；旧父引用摘除与新父引用建立后保持增量应用。
#[tokio::test]
async fn relocated_parent_with_reparented_children_hot_reloads_incrementally() -> Result<()> {
    let port = free_port()?;
    let endpoint = format!("opc.tcp://127.0.0.1:{port}");
    let initial = r#"[[objects]]
id = "Process"
browse_name = "Process"
display_name = "Process"

[[objects]]
id = "OldParent"
parent = "Process"
browse_name = "OldParent"
display_name = "旧父对象"

[[objects]]
id = "NewParent"
parent = "Process"
browse_name = "NewParent"
display_name = "新父对象"

[[objects]]
id = "ChildObject"
parent = "OldParent"
browse_name = "ChildObject"
display_name = "子对象"

[[points]]
id = "ChildPoint"
parent = "OldParent"
browse_name = "ChildPoint"
display_name = "子点位"
data_type = "double"
initial_value = 6.5
access = "read_write"

[[points]]
id = "MovingPoint"
parent = "OldParent"
browse_name = "MovingPoint"
display_name = "随迁改挂点位"
data_type = "double"
initial_value = 3.5
access = "read_write"
"#;
    let updated = r#"[[objects]]
id = "Process"
browse_name = "Process"
display_name = "Process"

[[objects]]
id = "OldParent"
namespace = "urn:dtsp:opcua:aux"
browse_name = "OldParent"
display_name = "旧父对象"

[[objects]]
id = "NewParentAux"
namespace = "urn:dtsp:opcua:aux"
browse_name = "NewParentAux"
display_name = "新父对象（辅助命名空间）"

[[objects]]
id = "NewParent"
parent = "Process"
browse_name = "NewParent"
display_name = "新父对象"

[[objects]]
id = "ChildObject"
parent = "NewParent"
browse_name = "ChildObject"
display_name = "子对象"

[[points]]
id = "ChildPoint"
parent = "NewParent"
browse_name = "ChildPoint"
display_name = "子点位"
data_type = "double"
initial_value = 6.5
access = "read_write"

[[points]]
id = "MovingPoint"
namespace = "urn:dtsp:opcua:aux"
parent = "NewParentAux"
browse_name = "MovingPoint"
display_name = "随迁改挂点位"
data_type = "double"
initial_value = 3.5
access = "read_write"
"#;
    let config = TempConfig::write(
        port,
        &common::server_toml_with_namespaces(port, &["urn:dtsp:opcua:lab", "urn:dtsp:opcua:aux"]),
        initial,
    )?;
    let points_file = config.dir().join("config").join("points.toml");
    let (mut server, mut logs) = spawn_server_capture(config.dir())?;

    let client = wait_connectable(&endpoint).await?;
    let ns = resolve_namespace(&client, "urn:dtsp:opcua:lab").await?;
    let aux_ns = resolve_namespace(&client, "urn:dtsp:opcua:aux").await?;
    let old_parent_lab = ua::NodeId::string(ns, "OldParent");
    let child_point_lab = ua::NodeId::string(ns, "ChildPoint");
    let moving_point_lab = ua::NodeId::string(ns, "MovingPoint");
    assert_eq!(read_typed_value(&client, &child_point_lab).await?, "6.500");
    assert_eq!(read_typed_value(&client, &moving_point_lab).await?, "3.500");

    std::fs::write(&points_file, updated)?;
    let applied = wait_for_line(&mut logs, "[ConfigReload]", "点位配置已增量应用").await?;
    assert!(applied.contains("会话与订阅保持"), "{applied}");

    // 旧父对象已迁到 aux 且不再携带改挂出去的子节点。
    assert_eq!(
        read_browse_name_text(&client, &old_parent_lab).await?,
        None,
        "旧命名空间下 OldParent 应已失效"
    );
    let old_parent_aux = ua::NodeId::string(aux_ns, "OldParent");
    assert_eq!(
        read_browse_name_text(&client, &old_parent_aux).await?,
        Some("OldParent".to_owned())
    );
    assert!(
        child_names(&client, &old_parent_aux).await?.is_empty(),
        "迁移后的旧父对象不应残留改挂子节点"
    );

    // 留在原命名空间的子对象与点位归属 NewParent。
    let new_parent = ua::NodeId::string(ns, "NewParent");
    let (organized, _) = client
        .browse(
            &ua::BrowseDescription::default()
                .with_node_id(&new_parent)
                .with_reference_type_id(&ua::NodeId::ns0(open62541_sys::UA_NS0ID_ORGANIZES))
                .with_include_subtypes(true),
        )
        .await?;
    assert!(
        organized
            .iter()
            .any(|reference| reference.browse_name().name().as_str() == Some("ChildObject")),
        "ChildObject 应改挂到 NewParent"
    );
    assert!(
        child_names(&client, &new_parent)
            .await?
            .contains(&"ChildPoint".to_owned()),
        "ChildPoint 应改挂到 NewParent"
    );
    assert_eq!(read_typed_value(&client, &child_point_lab).await?, "6.500");

    // 同时迁移命名空间并改挂的点位保留当前值，归属于 aux 下的新父对象。
    let new_parent_aux = ua::NodeId::string(aux_ns, "NewParentAux");
    assert!(
        child_names(&client, &new_parent_aux)
            .await?
            .contains(&"MovingPoint".to_owned()),
        "MovingPoint 应改挂到 NewParentAux"
    );
    let moving_point_aux = ua::NodeId::string(aux_ns, "MovingPoint");
    assert!(
        read_browse_name_text(&client, &moving_point_lab)
            .await?
            .is_none()
    );
    assert_eq!(read_typed_value(&client, &moving_point_aux).await?, "3.500");
    write_typed_value(&client, &moving_point_aux, "4.5").await?;
    assert_eq!(read_typed_value(&client, &moving_point_aux).await?, "4.500");

    let _ = client.disconnect().await;
    let _ = server.kill();
    let _ = server.wait();
    Ok(())
}

/// 旧父类型或旧类型定义迁移命名空间时，同一次重载把子类型父引用、对象/点位类型定义切换到
/// 新类型：应摘除已随迁移更新的旧引用并只保留新引用，会话保持增量应用。
#[tokio::test]
async fn relocated_type_references_switch_hot_reloads_incrementally() -> Result<()> {
    let port = free_port()?;
    let endpoint = format!("opc.tcp://127.0.0.1:{port}");
    let initial = r#"[[objects]]
id = "Process"
browse_name = "Process"
display_name = "Process"

[[object_types]]
id = "OldObjType"
display_name = "旧对象类型"
members = [
  { browse_name = "OldMember", display_name = "旧成员", data_type = "double" },
]

[[object_types]]
id = "NewObjType"
display_name = "新对象类型"
members = [
  { browse_name = "NewMember", display_name = "新成员", data_type = "double" },
]

[[object_types]]
id = "ChildObjType"
display_name = "子对象类型"
super_type = "OldObjType"

[[variable_types]]
id = "OldVarType"
display_name = "旧变量类型"
data_type = "double"

[[variable_types]]
id = "NewVarType"
display_name = "新变量类型"
data_type = "double"

[[variable_types]]
id = "ChildVarType"
display_name = "子变量类型"
super_type = "OldVarType"
data_type = "double"

[[event_types]]
id = "OldEvent"
display_name = "旧事件类型"
fields = [
  { name = "OldField", data_type = "double" },
]

[[event_types]]
id = "NewEvent"
display_name = "新事件类型"
fields = [
  { name = "NewField", data_type = "double" },
]

[[event_types]]
id = "ChildEvent"
display_name = "子事件类型"
super_type = "OldEvent"
fields = [
  { name = "ChildField", data_type = "double" },
]

[[objects]]
id = "Inst"
parent = "Process"
browse_name = "Inst"
display_name = "实例对象"
type_definition = "OldObjType"

[[points]]
id = "InstPoint"
parent = "Process"
browse_name = "InstPoint"
display_name = "实例点位"
data_type = "double"
initial_value = 2.5
access = "read_write"
type_definition = "OldVarType"
"#;
    let updated = r#"[[objects]]
id = "Process"
browse_name = "Process"
display_name = "Process"

[[object_types]]
id = "OldObjType"
namespace = "urn:dtsp:opcua:aux"
display_name = "旧对象类型"
members = [
  { browse_name = "OldMember", display_name = "旧成员", data_type = "double" },
]

[[object_types]]
id = "NewObjType"
display_name = "新对象类型"
members = [
  { browse_name = "NewMember", display_name = "新成员", data_type = "double" },
]

[[object_types]]
id = "ChildObjType"
display_name = "子对象类型"
super_type = "NewObjType"

[[variable_types]]
id = "OldVarType"
namespace = "urn:dtsp:opcua:aux"
display_name = "旧变量类型"
data_type = "double"

[[variable_types]]
id = "NewVarType"
display_name = "新变量类型"
data_type = "double"

[[variable_types]]
id = "ChildVarType"
display_name = "子变量类型"
super_type = "NewVarType"
data_type = "double"

[[event_types]]
id = "OldEvent"
namespace = "urn:dtsp:opcua:aux"
display_name = "旧事件类型"
fields = [
  { name = "OldField", data_type = "double" },
]

[[event_types]]
id = "NewEvent"
display_name = "新事件类型"
fields = [
  { name = "NewField", data_type = "double" },
]

[[event_types]]
id = "ChildEvent"
display_name = "子事件类型"
super_type = "NewEvent"
fields = [
  { name = "ChildField", data_type = "double" },
]

[[objects]]
id = "Inst"
parent = "Process"
browse_name = "Inst"
display_name = "实例对象"
type_definition = "NewObjType"

[[points]]
id = "InstPoint"
parent = "Process"
browse_name = "InstPoint"
display_name = "实例点位"
data_type = "double"
initial_value = 2.5
access = "read_write"
type_definition = "NewVarType"
"#;
    let config = TempConfig::write(
        port,
        &common::server_toml_with_namespaces(port, &["urn:dtsp:opcua:lab", "urn:dtsp:opcua:aux"]),
        initial,
    )?;
    let points_file = config.dir().join("config").join("points.toml");
    let (mut server, mut logs) = spawn_server_capture(config.dir())?;

    let client = wait_connectable(&endpoint).await?;
    let ns = resolve_namespace(&client, "urn:dtsp:opcua:lab").await?;
    let aux_ns = resolve_namespace(&client, "urn:dtsp:opcua:aux").await?;
    let inst_point = ua::NodeId::string(ns, "InstPoint");
    assert_eq!(read_typed_value(&client, &inst_point).await?, "2.500");

    std::fs::write(&points_file, updated)?;
    let applied = wait_for_line(&mut logs, "[ConfigReload]", "点位配置已增量应用").await?;
    assert!(applied.contains("会话与订阅保持"), "{applied}");

    let new_obj_type = ua::NodeId::string(ns, "NewObjType");
    let new_var_type = ua::NodeId::string(ns, "NewVarType");
    let new_event = ua::NodeId::string(ns, "NewEvent");
    let child_obj_type = ua::NodeId::string(ns, "ChildObjType");
    let child_var_type = ua::NodeId::string(ns, "ChildVarType");
    let child_event = ua::NodeId::string(ns, "ChildEvent");
    assert_eq!(
        subtype_parents(&client, &child_obj_type).await?,
        vec![new_obj_type.clone()],
        "ObjectType 子类型应只保留新父类型引用"
    );
    assert_eq!(
        subtype_parents(&client, &child_var_type).await?,
        vec![new_var_type.clone()],
        "VariableType 子类型应只保留新父类型引用"
    );
    assert_eq!(
        subtype_parents(&client, &child_event).await?,
        vec![new_event.clone()],
        "EventType 子类型应只保留新父类型引用"
    );

    let inst = ua::NodeId::string(ns, "Inst");
    assert_eq!(
        type_definition_refs(&client, &inst).await?,
        vec![new_obj_type],
        "对象应只保留新类型定义引用"
    );
    assert_eq!(
        type_definition_refs(&client, &inst_point).await?,
        vec![new_var_type],
        "点位应只保留新类型定义引用"
    );
    assert_eq!(read_typed_value(&client, &inst_point).await?, "2.500");
    write_typed_value(&client, &inst_point, "3.5").await?;
    assert_eq!(read_typed_value(&client, &inst_point).await?, "3.500");

    for old_id in ["OldObjType", "OldVarType", "OldEvent"] {
        assert_eq!(
            read_browse_name_text(&client, &ua::NodeId::string(ns, old_id)).await?,
            None,
            "旧命名空间下 {old_id} 应已失效"
        );
        assert!(
            read_browse_name_text(&client, &ua::NodeId::string(aux_ns, old_id))
                .await?
                .is_some(),
            "迁移后的 {old_id} 应存在于新命名空间"
        );
    }

    let _ = client.disconnect().await;
    let _ = server.kill();
    let _ = server.wait();
    Ok(())
}

/// `data_type = "struct"` 语法糖展开后的结构对象/字段点位与普通标量点位互相切换，
/// 以及结构字段集合在线增删改类型，均走增量热重载并保留会话。
#[tokio::test]
async fn struct_sugar_point_transitions_hot_reload_incrementally() -> Result<()> {
    let port = free_port()?;
    let endpoint = format!("opc.tcp://127.0.0.1:{port}");
    let scalar_initial = r#"[[objects]]
id = "Process"
browse_name = "Process"
display_name = "Process"

[[views]]
id = "DataView"
display_name = "数据视图"
nodes = ["Temperature"]

[[points]]
id = "Temperature"
parent = "Process"
browse_name = "Temperature"
display_name = "温度"
data_type = "double"
initial_value = 1.5
access = "read_write"
"#;
    let struct_two_fields = r#"[[objects]]
id = "Process"
browse_name = "Process"
display_name = "Process"

[[views]]
id = "DataView"
display_name = "数据视图"
nodes = ["Temperature"]

[[points]]
id = "Temperature"
parent = "Process"
browse_name = "Temperature"
display_name = "温度"
data_type = "struct"
access = "read_write"

[points.struct]
fields = [
  { id = "Value", browse_name = "Value", display_name = "数值", data_type = "double", initial_value = 2.5, access = "read_write" },
  { id = "Status", browse_name = "Status", display_name = "状态", data_type = "string", initial_value = "ok", access = "read_only" },
]
"#;
    let struct_updated_fields = r#"[[objects]]
id = "Process"
browse_name = "Process"
display_name = "Process"

[[views]]
id = "DataView"
display_name = "数据视图"
nodes = ["Temperature"]

[[points]]
id = "Temperature"
parent = "Process"
browse_name = "Temperature"
display_name = "温度"
data_type = "struct"
access = "read_write"

[points.struct]
fields = [
  { id = "Value", browse_name = "Value", display_name = "数值", data_type = "int32", initial_value = 9, access = "read_write" },
  { id = "Extra", browse_name = "Extra", display_name = "扩展", data_type = "double", initial_value = 7.5, access = "read_only" },
]
"#;
    let scalar_final = r#"[[objects]]
id = "Process"
browse_name = "Process"
display_name = "Process"

[[views]]
id = "DataView"
display_name = "数据视图"
nodes = ["Temperature"]

[[points]]
id = "Temperature"
parent = "Process"
browse_name = "Temperature"
display_name = "温度"
data_type = "double"
initial_value = 4.5
access = "read_write"
"#;
    let config = TempConfig::write(port, &common::server_toml(port), scalar_initial)?;
    let points_file = config.dir().join("config").join("points.toml");
    let (mut server, mut logs) = spawn_server_capture(config.dir())?;

    let client = wait_connectable(&endpoint).await?;
    let ns = resolve_namespace(&client, "urn:dtsp:opcua:lab").await?;
    let temperature = ua::NodeId::string(ns, "Temperature");
    assert_eq!(read_typed_value(&client, &temperature).await?, "1.500");

    // 标量点位 → 语法糖结构（同 ID 变成对象 + 字段子点位）。
    std::fs::write(&points_file, struct_two_fields)?;
    let applied = wait_for_line(&mut logs, "[ConfigReload]", "点位配置已增量应用").await?;
    assert!(applied.contains("会话与订阅保持"), "{applied}");
    let views = browse_tree(&client, ua::NodeId::ns0(87), ns, MAX_BROWSE_DEPTH).await?;
    let data_view = views
        .iter()
        .find(|node| node.browse_name.ends_with("DataView"))
        .context("DataView 应保留")?;
    assert_eq!(
        data_view.children.len(),
        1,
        "View 目标引用在节点重建后应保持"
    );
    assert_eq!(
        read_browse_name_text(&client, &temperature).await?,
        Some("Temperature".to_owned())
    );
    let value_node = ua::NodeId::string(ns, "Temperature.Value");
    let status_node = ua::NodeId::string(ns, "Temperature.Status");
    assert_eq!(read_typed_value(&client, &value_node).await?, "2.500");
    assert_eq!(read_typed_value(&client, &status_node).await?, "ok");

    // 结构字段集合在线改类型、删旧增新。
    std::fs::write(&points_file, struct_updated_fields)?;
    let applied = wait_for_line(&mut logs, "[ConfigReload]", "点位配置已增量应用").await?;
    assert!(applied.contains("会话与订阅保持"), "{applied}");
    let views = browse_tree(&client, ua::NodeId::ns0(87), ns, MAX_BROWSE_DEPTH).await?;
    let data_view = views
        .iter()
        .find(|node| node.browse_name.ends_with("DataView"))
        .context("DataView 应保留")?;
    assert_eq!(
        data_view.children.len(),
        1,
        "View 目标引用在节点重建后应保持"
    );
    assert_eq!(read_typed_value(&client, &value_node).await?, "9");
    assert!(
        read_browse_name_text(&client, &status_node)
            .await?
            .is_none()
    );
    let extra_node = ua::NodeId::string(ns, "Temperature.Extra");
    assert_eq!(read_typed_value(&client, &extra_node).await?, "7.500");
    write_typed_value(&client, &value_node, "12").await?;
    assert_eq!(read_typed_value(&client, &value_node).await?, "12");

    // 语法糖结构 → 标量点位（原对象删除，同 ID 重建为变量点位）。
    std::fs::write(&points_file, scalar_final)?;
    let applied = wait_for_line(&mut logs, "[ConfigReload]", "点位配置已增量应用").await?;
    assert!(applied.contains("会话与订阅保持"), "{applied}");
    let views = browse_tree(&client, ua::NodeId::ns0(87), ns, MAX_BROWSE_DEPTH).await?;
    let data_view = views
        .iter()
        .find(|node| node.browse_name.ends_with("DataView"))
        .context("DataView 应保留")?;
    assert_eq!(
        data_view.children.len(),
        1,
        "View 目标引用在节点重建后应保持"
    );
    assert_eq!(read_typed_value(&client, &temperature).await?, "4.500");
    assert!(read_browse_name_text(&client, &value_node).await?.is_none());
    assert!(read_browse_name_text(&client, &extra_node).await?.is_none());
    write_typed_value(&client, &temperature, "6.5").await?;
    assert_eq!(read_typed_value(&client, &temperature).await?, "6.500");

    let _ = client.disconnect().await;
    let _ = server.kill();
    let _ = server.wait();
    Ok(())
}

/// 点位以字符串 NodeId（如 `ns=2;s=AuxTypeA`）引用配置内 VariableType 时，
/// 运行时按配置类型 ID 解析到其实际命名空间节点，而不是按字面 `ns=2` 建引用；
/// 切换类型时旧成员删除、新成员实例化并更新 TypeDefinition。
#[tokio::test]
async fn node_id_string_variable_type_reference_hot_reloads_incrementally() -> Result<()> {
    let port = free_port()?;
    let endpoint = format!("opc.tcp://127.0.0.1:{port}");
    let initial = r#"[[objects]]
id = "AuxProcess"
namespace = "urn:dtsp:opcua:aux"
browse_name = "AuxProcess"
display_name = "AuxProcess"

[[variable_types]]
id = "AuxTypeA"
namespace = "urn:dtsp:opcua:aux"
display_name = "AuxTypeA"
data_type = "double"
members = [
  { browse_name = "GainA", display_name = "Gain A", data_type = "double", property = true },
]

[[points]]
id = "AuxPressure"
namespace = "urn:dtsp:opcua:aux"
parent = "AuxProcess"
browse_name = "AuxPressure"
display_name = "AuxPressure"
data_type = "double"
initial_value = 12.5
access = "read_write"
type_definition = "ns=2;s=AuxTypeA"
"#;
    let updated = format!(
        r#"{}

[[variable_types]]
id = "AuxTypeB"
namespace = "urn:dtsp:opcua:aux"
display_name = "AuxTypeB"
data_type = "double"
members = [
  {{ browse_name = "GainB", display_name = "Gain B", data_type = "double", property = true }},
]
"#,
        initial.replace(
            "type_definition = \"ns=2;s=AuxTypeA\"",
            "type_definition = \"ns=2;s=AuxTypeB\"",
        )
    );
    assert!(
        updated.contains("type_definition = \"ns=2;s=AuxTypeB\""),
        "测试配置替换失败"
    );
    let config = TempConfig::write(
        port,
        &common::server_toml_with_namespaces(port, &["urn:dtsp:opcua:lab", "urn:dtsp:opcua:aux"]),
        initial,
    )?;
    let points_file = config.dir().join("config").join("points.toml");
    let (mut server, mut logs) = spawn_server_capture(config.dir())?;

    let client = wait_connectable(&endpoint).await?;
    let aux_ns = resolve_namespace(&client, "urn:dtsp:opcua:aux").await?;
    let pressure = ua::NodeId::string(aux_ns, "AuxPressure");
    let type_a = ua::NodeId::string(aux_ns, "AuxTypeA");
    let type_b = ua::NodeId::string(aux_ns, "AuxTypeB");
    assert_eq!(
        type_definition_refs(&client, &pressure).await?,
        vec![type_a.clone()],
        "字符串 NodeId 应映射到配置内 VariableType 在 aux 命名空间的实际节点"
    );
    let mut children = child_names(&client, &pressure).await?;
    children.sort();
    assert_eq!(
        children,
        vec![
            "Description".to_owned(),
            "GainA".to_owned(),
            "PointKind".to_owned()
        ],
        "点位应实例化字符串引用所指 VariableType 的成员"
    );
    assert_eq!(read_typed_value(&client, &pressure).await?, "12.500");

    std::fs::write(&points_file, updated)?;
    let applied = wait_for_line(&mut logs, "[ConfigReload]", "点位配置已增量应用").await?;
    assert!(applied.contains("会话与订阅保持"), "{applied}");
    assert_eq!(
        type_definition_refs(&client, &pressure).await?,
        vec![type_b.clone()],
        "切换字符串 NodeId 引用后 TypeDefinition 应指向 AuxTypeB 的 aux 节点"
    );
    let mut children = child_names(&client, &pressure).await?;
    children.sort();
    assert_eq!(
        children,
        vec![
            "Description".to_owned(),
            "GainB".to_owned(),
            "PointKind".to_owned()
        ],
        "切换类型后应删除旧成员 GainA 并实例化新成员 GainB"
    );
    assert_eq!(read_typed_value(&client, &pressure).await?, "12.500");

    let _ = client.disconnect().await;
    let _ = server.kill();
    let _ = server.wait();
    Ok(())
}

#[tokio::test]
async fn node_id_string_variable_type_super_type_hot_reloads_incrementally() -> Result<()> {
    tokio::task::LocalSet::new()
        .run_until(Box::pin(
            node_id_string_variable_type_super_type_hot_reloads_incrementally_inner(),
        ))
        .await
}

async fn node_id_string_variable_type_super_type_hot_reloads_incrementally_inner() -> Result<()> {
    let port = free_port()?;
    let endpoint = format!("opc.tcp://127.0.0.1:{port}");
    let initial = r#"[[objects]]
id = "AuxProcess"
namespace = "urn:dtsp:opcua:aux"
browse_name = "AuxProcess"
display_name = "AuxProcess"

[[variable_types]]
id = "AuxBaseA"
namespace = "urn:dtsp:opcua:aux"
display_name = "AuxBaseA"
data_type = "double"
members = [
  { browse_name = "BaseAGain", display_name = "Base A Gain", data_type = "double", property = true },
]

[[variable_types]]
id = "AuxChild"
namespace = "urn:dtsp:opcua:aux"
display_name = "AuxChild"
super_type = "ns=2;s=AuxBaseA"
data_type = "double"
members = [
  { browse_name = "ChildGain", display_name = "Child Gain", data_type = "double", property = true },
]

[[points]]
id = "AuxValve"
namespace = "urn:dtsp:opcua:aux"
parent = "AuxProcess"
browse_name = "AuxValve"
display_name = "AuxValve"
data_type = "double"
initial_value = 12.5
access = "read_write"
type_definition = "ns=2;s=AuxChild"
"#;
    let updated = initial
        .replace("id = \"AuxBaseA\"", "id = \"AuxBaseB\"")
        .replace("display_name = \"AuxBaseA\"", "display_name = \"AuxBaseB\"")
        .replace("BaseAGain", "BaseBGain")
        .replace("Base A Gain", "Base B Gain")
        .replace("ns=2;s=AuxBaseA", "ns=2;s=AuxBaseB");
    assert!(
        updated.contains("super_type = \"ns=2;s=AuxBaseB\""),
        "测试配置替换失败"
    );
    assert!(updated.contains("BaseBGain"), "测试配置替换失败");
    let hidden = updated
        .replace(
            "id = \"AuxBaseB\"\nnamespace = \"urn:dtsp:opcua:aux\"\n",
            "id = \"AuxBaseB\"\nnamespace = \"urn:dtsp:opcua:unexposed\"\n",
        )
        .replace(
            "id = \"AuxChild\"\nnamespace = \"urn:dtsp:opcua:aux\"\n",
            "id = \"AuxChild\"\nnamespace = \"urn:dtsp:opcua:unexposed\"\n",
        )
        .replace(
            "id = \"AuxValve\"\nnamespace = \"urn:dtsp:opcua:aux\"\n",
            "id = \"AuxValve\"\nnamespace = \"urn:dtsp:opcua:unexposed\"\n",
        );
    assert!(hidden.contains("id = \"AuxBaseB\"\nnamespace = \"urn:dtsp:opcua:unexposed\""));
    assert!(hidden.contains("id = \"AuxChild\"\nnamespace = \"urn:dtsp:opcua:unexposed\""));
    assert!(hidden.contains("id = \"AuxValve\"\nnamespace = \"urn:dtsp:opcua:unexposed\""));

    let config = TempConfig::write(
        port,
        &common::server_toml_with_namespaces(port, &["urn:dtsp:opcua:lab", "urn:dtsp:opcua:aux"]),
        initial,
    )?;
    let points_file = config.dir().join("config").join("points.toml");
    let (mut server, mut logs) = spawn_server_capture(config.dir())?;

    let client = wait_connectable(&endpoint).await?;
    let aux_ns = resolve_namespace(&client, "urn:dtsp:opcua:aux").await?;
    let aux_child = ua::NodeId::string(aux_ns, "AuxChild");
    let aux_base_a = ua::NodeId::string(aux_ns, "AuxBaseA");
    let aux_base_b = ua::NodeId::string(aux_ns, "AuxBaseB");
    let aux_valve = ua::NodeId::string(aux_ns, "AuxValve");
    assert_eq!(
        subtype_parents(&client, &aux_child).await?,
        vec![aux_base_a.clone()],
        "字符串 NodeId super_type 应建立到配置父类型真实 aux 节点的 HasSubtype 引用"
    );
    let children = child_names(&client, &aux_valve).await?;
    assert!(
        children.iter().any(|name| name == "BaseAGain")
            && children.iter().any(|name| name == "ChildGain"),
        "点位应实例化父链上的 BaseAGain 与 ChildGain: {children:?}"
    );
    assert_eq!(read_typed_value(&client, &aux_valve).await?, "12.500");

    std::fs::write(&points_file, &updated)?;
    let applied = wait_for_line(&mut logs, "[ConfigReload]", "点位配置已增量应用").await?;
    assert!(applied.contains("会话与订阅保持"), "{applied}");
    assert_eq!(
        subtype_parents(&client, &aux_child).await?,
        vec![aux_base_b.clone()],
        "切换字符串 NodeId super_type 后 HasSubtype 应指向 AuxBaseB"
    );
    let children = child_names(&client, &aux_valve).await?;
    assert!(
        children.iter().any(|name| name == "BaseBGain")
            && children.iter().any(|name| name == "ChildGain"),
        "切换父类型后点位应同步 BaseBGain 与 ChildGain: {children:?}"
    );
    assert!(
        !children.iter().any(|name| name == "BaseAGain"),
        "切换父类型后不应残留 BaseAGain: {children:?}"
    );
    assert_eq!(read_typed_value(&client, &aux_valve).await?, "12.500");

    std::fs::write(&points_file, &hidden)?;
    let applied = wait_for_line(&mut logs, "[ConfigReload]", "点位配置已增量应用").await?;
    assert!(applied.contains("会话与订阅保持"), "{applied}");
    for node in [&aux_child, &aux_base_b, &aux_valve] {
        assert_eq!(
            read_browse_name_text(&client, node).await?,
            None,
            "命名空间隐藏后节点 {node:?} 应被删除"
        );
    }

    std::fs::write(&points_file, &updated)?;
    let applied = wait_for_line(&mut logs, "[ConfigReload]", "点位配置已增量应用").await?;
    assert!(applied.contains("会话与订阅保持"), "{applied}");
    assert_eq!(
        subtype_parents(&client, &aux_child).await?,
        vec![aux_base_b.clone()],
        "重新暴露后字符串 super_type 子类型应恢复 HasSubtype 引用"
    );
    let children = child_names(&client, &aux_valve).await?;
    assert!(
        children.iter().any(|name| name == "BaseBGain")
            && children.iter().any(|name| name == "ChildGain"),
        "重新暴露后点位应恢复父链成员: {children:?}"
    );
    assert_eq!(read_typed_value(&client, &aux_valve).await?, "12.500");

    let _ = client.disconnect().await;
    let _ = server.kill();
    let _ = server.wait();
    Ok(())
}

#[tokio::test]
async fn node_id_string_object_type_references_hot_reload_incrementally() -> Result<()> {
    tokio::task::LocalSet::new()
        .run_until(Box::pin(
            node_id_string_object_type_references_hot_reloads_incrementally_inner(),
        ))
        .await
}

async fn node_id_string_object_type_references_hot_reloads_incrementally_inner() -> Result<()> {
    let port = free_port()?;
    let endpoint = format!("opc.tcp://127.0.0.1:{port}");
    let initial = r#"[[objects]]
id = "AuxRoot"
namespace = "urn:dtsp:opcua:aux"
browse_name = "AuxRoot"
display_name = "AuxRoot"

[[object_types]]
id = "AuxBaseA"
namespace = "urn:dtsp:opcua:aux"
display_name = "AuxBaseA"
members = [
  { browse_name = "BaseAProp", display_name = "Base A Prop", data_type = "double", property = true },
]

[[object_types]]
id = "AuxChild"
namespace = "urn:dtsp:opcua:aux"
display_name = "AuxChild"
super_type = "ns=2;s=AuxBaseA"
members = [
  { browse_name = "ChildProp", display_name = "Child Prop", data_type = "double", property = true },
]

[[objects]]
id = "AuxDevice"
namespace = "urn:dtsp:opcua:aux"
parent = "AuxRoot"
browse_name = "AuxDevice"
display_name = "AuxDevice"
type_definition = "ns=2;s=AuxChild"
"#;
    let updated = initial
        .replace("AuxBaseA", "AuxBaseB")
        .replace("BaseAProp", "BaseBProp")
        .replace("Base A Prop", "Base B Prop");
    assert!(
        updated.contains("super_type = \"ns=2;s=AuxBaseB\""),
        "测试配置替换失败"
    );
    assert!(updated.contains("BaseBProp"), "测试配置替换失败");
    let switched = format!(
        "{}\n[[object_types]]\nid = \"AuxAlt\"\nnamespace = \"urn:dtsp:opcua:aux\"\ndisplay_name = \"AuxAlt\"\nmembers = [\n  {{ browse_name = \"AltProp\", display_name = \"Alt Prop\", data_type = \"double\", property = true }},\n]\n",
        updated.replace(
            "type_definition = \"ns=2;s=AuxChild\"",
            "type_definition = \"ns=2;s=AuxAlt\""
        )
    );
    assert!(
        switched.contains("type_definition = \"ns=2;s=AuxAlt\""),
        "测试配置替换失败"
    );
    let hidden = switched
        .replace(
            "id = \"AuxBaseB\"\nnamespace = \"urn:dtsp:opcua:aux\"\n",
            "id = \"AuxBaseB\"\nnamespace = \"urn:dtsp:opcua:unexposed\"\n",
        )
        .replace(
            "id = \"AuxChild\"\nnamespace = \"urn:dtsp:opcua:aux\"\n",
            "id = \"AuxChild\"\nnamespace = \"urn:dtsp:opcua:unexposed\"\n",
        )
        .replace(
            "id = \"AuxAlt\"\nnamespace = \"urn:dtsp:opcua:aux\"\n",
            "id = \"AuxAlt\"\nnamespace = \"urn:dtsp:opcua:unexposed\"\n",
        )
        .replace(
            "id = \"AuxDevice\"\nnamespace = \"urn:dtsp:opcua:aux\"\n",
            "id = \"AuxDevice\"\nnamespace = \"urn:dtsp:opcua:unexposed\"\n",
        );
    assert!(hidden.contains("id = \"AuxBaseB\"\nnamespace = \"urn:dtsp:opcua:unexposed\""));
    assert!(hidden.contains("id = \"AuxDevice\"\nnamespace = \"urn:dtsp:opcua:unexposed\""));

    let config = TempConfig::write(
        port,
        &common::server_toml_with_namespaces(port, &["urn:dtsp:opcua:lab", "urn:dtsp:opcua:aux"]),
        initial,
    )?;
    let points_file = config.dir().join("config").join("points.toml");
    let (mut server, mut logs) = spawn_server_capture(config.dir())?;

    let client = wait_connectable(&endpoint).await?;
    let aux_ns = resolve_namespace(&client, "urn:dtsp:opcua:aux").await?;
    let aux_child = ua::NodeId::string(aux_ns, "AuxChild");
    let aux_base_a = ua::NodeId::string(aux_ns, "AuxBaseA");
    let aux_base_b = ua::NodeId::string(aux_ns, "AuxBaseB");
    let aux_alt = ua::NodeId::string(aux_ns, "AuxAlt");
    let aux_device = ua::NodeId::string(aux_ns, "AuxDevice");

    assert_eq!(
        subtype_parents(&client, &aux_child).await?,
        vec![aux_base_a],
        "字符串 NodeId ObjectType.super_type 应指向 aux 中真实父类型节点"
    );
    assert_eq!(
        type_definition_refs(&client, &aux_device).await?,
        vec![aux_child.clone()],
        "字符串 NodeId 对象 type_definition 应指向 aux 中真实类型节点"
    );
    let children = child_names(&client, &aux_device).await?;
    assert!(
        children.iter().any(|name| name == "BaseAProp")
            && children.iter().any(|name| name == "ChildProp"),
        "对象应实例化父链上的 BaseAProp 与 ChildProp: {children:?}"
    );

    std::fs::write(&points_file, &updated)?;
    let applied = wait_for_line(&mut logs, "[ConfigReload]", "点位配置已增量应用").await?;
    assert!(applied.contains("会话与订阅保持"), "{applied}");
    assert_eq!(
        subtype_parents(&client, &aux_child).await?,
        vec![aux_base_b.clone()],
        "切换字符串 NodeId 父类型后 ObjectType.super_type 应指向 AuxBaseB"
    );
    assert_eq!(
        type_definition_refs(&client, &aux_device).await?,
        vec![aux_child.clone()],
        "父类型切换后对象应仍指向 AuxChild"
    );
    let children = child_names(&client, &aux_device).await?;
    assert!(
        children.iter().any(|name| name == "BaseBProp")
            && children.iter().any(|name| name == "ChildProp"),
        "父类型切换后对象应同步 BaseBProp 与 ChildProp: {children:?}"
    );
    assert!(
        !children.iter().any(|name| name == "BaseAProp"),
        "父类型切换后不应残留 BaseAProp: {children:?}"
    );

    std::fs::write(&points_file, &switched)?;
    let applied = wait_for_line(&mut logs, "[ConfigReload]", "点位配置已增量应用").await?;
    assert!(applied.contains("会话与订阅保持"), "{applied}");
    assert_eq!(
        type_definition_refs(&client, &aux_device).await?,
        vec![aux_alt.clone()],
        "切换字符串 NodeId 对象 type_definition 后应指向 AuxAlt"
    );
    let children = child_names(&client, &aux_device).await?;
    assert!(
        children.iter().any(|name| name == "AltProp"),
        "切换对象类型后应同步 AltProp: {children:?}"
    );
    assert!(
        !children.iter().any(|name| name == "ChildProp")
            && !children.iter().any(|name| name == "BaseBProp"),
        "切换对象类型后不应残留旧类型成员: {children:?}"
    );

    std::fs::write(&points_file, &hidden)?;
    let applied = wait_for_line(&mut logs, "[ConfigReload]", "点位配置已增量应用").await?;
    assert!(applied.contains("会话与订阅保持"), "{applied}");
    for node in [&aux_child, &aux_base_b, &aux_alt, &aux_device] {
        assert_eq!(
            read_browse_name_text(&client, node).await?,
            None,
            "命名空间隐藏后节点 {node:?} 应被删除"
        );
    }

    std::fs::write(&points_file, &switched)?;
    let applied = wait_for_line(&mut logs, "[ConfigReload]", "点位配置已增量应用").await?;
    assert!(applied.contains("会话与订阅保持"), "{applied}");
    assert_eq!(
        subtype_parents(&client, &aux_child).await?,
        vec![aux_base_b],
        "重新暴露后字符串 super_type 子类型应恢复 HasSubtype 引用"
    );
    assert_eq!(
        type_definition_refs(&client, &aux_device).await?,
        vec![aux_alt],
        "重新暴露后对象应恢复字符串 NodeId 类型定义引用"
    );
    let children = child_names(&client, &aux_device).await?;
    assert!(
        children.iter().any(|name| name == "AltProp"),
        "重新暴露后对象应恢复类型成员: {children:?}"
    );

    let _ = client.disconnect().await;
    let _ = server.kill();
    let _ = server.wait();
    Ok(())
}

#[tokio::test]
async fn node_id_string_event_type_super_type_hot_reloads_incrementally() -> Result<()> {
    tokio::task::LocalSet::new()
        .run_until(Box::pin(
            node_id_string_event_type_super_type_hot_reloads_incrementally_inner(),
        ))
        .await
}

async fn node_id_string_event_type_super_type_hot_reloads_incrementally_inner() -> Result<()> {
    let port = free_port()?;
    let endpoint = format!("opc.tcp://127.0.0.1:{port}");
    let initial = r#"[[objects]]
id = "EventProcess"
namespace = "urn:dtsp:opcua:lab"
browse_name = "EventProcess"
display_name = "Event Process"

[[points]]
id = "Trigger"
namespace = "urn:dtsp:opcua:lab"
parent = "EventProcess"
browse_name = "Trigger"
display_name = "Trigger"
data_type = "double"
initial_value = 0.0
access = "read_write"

[[event_types]]
id = "AuxBaseA"
namespace = "urn:dtsp:opcua:aux"
display_name = "AuxBaseA"
fields = [
  { name = "CurrentValue", data_type = "double" },
  { name = "BaseTag", data_type = "string" },
]

[[event_types]]
id = "AuxChild"
namespace = "urn:dtsp:opcua:aux"
display_name = "AuxChild"
super_type = "ns=2;s=AuxBaseA"
fields = [
  { name = "ChildTag", data_type = "string" },
]

[[events]]
id = "AuxAlarm"
display_name = "Aux Alarm"
source = "EventProcess"
point = "Trigger"
condition = "above"
threshold = 30.0
severity = 700
message = "Aux alarm"
event_type = "AuxChild"
fields = { CurrentValue = "{value}", BaseTag = "base", ChildTag = "child" }
"#;
    let updated = initial
        .replace("AuxBaseA", "AuxBaseB")
        .replace("BaseTag", "BaseBTag");
    assert!(
        updated.contains("super_type = \"ns=2;s=AuxBaseB\""),
        "测试配置替换失败"
    );
    assert!(updated.contains("BaseBTag = \"base\""), "测试配置替换失败");
    let hidden_base = updated
        .replace(
            "id = \"AuxBaseB\"\nnamespace = \"urn:dtsp:opcua:aux\"\n",
            "id = \"AuxBaseB\"\nnamespace = \"urn:dtsp:opcua:unexposed\"\n",
        )
        .replace(
            "id = \"AuxChild\"\nnamespace = \"urn:dtsp:opcua:aux\"\n",
            "id = \"AuxChild\"\nnamespace = \"urn:dtsp:opcua:unexposed\"\n",
        );
    let cutoff = hidden_base
        .find("[[events]]")
        .context("测试配置缺少 events")?;
    let hidden = &hidden_base[..cutoff];

    let config = TempConfig::write(
        port,
        &common::server_toml_with_namespaces(port, &["urn:dtsp:opcua:lab", "urn:dtsp:opcua:aux"]),
        initial,
    )?;
    let points_file = config.dir().join("config").join("points.toml");
    let (mut server, mut logs) = spawn_server_capture(config.dir())?;

    let client = wait_connectable(&endpoint).await?;
    let lab_ns = resolve_namespace(&client, "urn:dtsp:opcua:lab").await?;
    let aux_ns = resolve_namespace(&client, "urn:dtsp:opcua:aux").await?;
    let process = ua::NodeId::string(lab_ns, "EventProcess");
    let trigger = ua::NodeId::string(lab_ns, "Trigger");
    let aux_child = ua::NodeId::string(aux_ns, "AuxChild");
    let aux_base_a = ua::NodeId::string(aux_ns, "AuxBaseA");
    let aux_base_b = ua::NodeId::string(aux_ns, "AuxBaseB");

    assert_eq!(
        subtype_parents(&client, &aux_child).await?,
        vec![aux_base_a],
        "字符串 NodeId EventType.super_type 应指向 aux 中真实父类型节点"
    );

    let (tx, mut rx) = mpsc::unbounded_channel();
    let options = EventOptions {
        extra_fields: vec!["CurrentValue".into(), "BaseTag".into(), "ChildTag".into()],
        ..EventOptions::default()
    };
    let events = EventSession::start(&client, &process, tx, options).await?;
    write_typed_value(&client, &trigger, "42").await?;
    let event = timeout(Duration::from_secs(5), rx.recv())
        .await
        .context("等待字符串 NodeId 事件类型继承事件超时")?
        .context("事件通道关闭")?;
    let extras: std::collections::HashMap<_, _> = event.extra_fields.iter().cloned().collect();
    assert_eq!(extras.get("BaseTag").map(String::as_str), Some("base"));
    assert_eq!(extras.get("ChildTag").map(String::as_str), Some("child"));
    assert!(
        extras
            .get("CurrentValue")
            .is_some_and(|value| value.starts_with("42")),
        "继承字段 CurrentValue 应携带模板值: {extras:?}"
    );
    drop(events);

    std::fs::write(&points_file, &updated)?;
    let applied = wait_for_line(&mut logs, "[ConfigReload]", "点位配置已增量应用").await?;
    assert!(applied.contains("会话与订阅保持"), "{applied}");
    assert_eq!(
        subtype_parents(&client, &aux_child).await?,
        vec![aux_base_b.clone()],
        "切换字符串 NodeId super_type 后 HasSubtype 应指向 AuxBaseB"
    );

    let (tx, mut rx) = mpsc::unbounded_channel();
    let options = EventOptions {
        extra_fields: vec!["CurrentValue".into(), "BaseBTag".into(), "ChildTag".into()],
        ..EventOptions::default()
    };
    let events = EventSession::start(&client, &process, tx, options).await?;
    write_typed_value(&client, &trigger, "25").await?;
    tokio::time::sleep(Duration::from_millis(200)).await;
    write_typed_value(&client, &trigger, "45").await?;
    let event = timeout(Duration::from_secs(5), rx.recv())
        .await
        .context("等待切换父类型后事件超时")?
        .context("事件通道关闭")?;
    let extras: std::collections::HashMap<_, _> = event.extra_fields.iter().cloned().collect();
    assert_eq!(extras.get("BaseBTag").map(String::as_str), Some("base"));
    assert_eq!(extras.get("ChildTag").map(String::as_str), Some("child"));
    assert!(
        extras
            .get("CurrentValue")
            .is_some_and(|value| value.starts_with("45")),
        "切换父类型后继承字段应生效: {extras:?}"
    );
    drop(events);

    std::fs::write(&points_file, hidden)?;
    let applied = wait_for_line(&mut logs, "[ConfigReload]", "点位配置已增量应用").await?;
    assert!(applied.contains("会话与订阅保持"), "{applied}");
    for node in [&aux_child, &aux_base_b] {
        assert_eq!(
            read_browse_name_text(&client, node).await?,
            None,
            "命名空间隐藏后事件类型 {node:?} 应被删除"
        );
    }

    std::fs::write(&points_file, &updated)?;
    let applied = wait_for_line(&mut logs, "[ConfigReload]", "点位配置已增量应用").await?;
    assert!(applied.contains("会话与订阅保持"), "{applied}");
    assert_eq!(
        subtype_parents(&client, &aux_child).await?,
        vec![aux_base_b],
        "重新暴露后字符串 super_type 事件子类型应恢复 HasSubtype 引用"
    );
    let (tx, mut rx) = mpsc::unbounded_channel();
    let options = EventOptions {
        extra_fields: vec!["CurrentValue".into(), "BaseBTag".into(), "ChildTag".into()],
        ..EventOptions::default()
    };
    let _events = EventSession::start(&client, &process, tx, options).await?;
    write_typed_value(&client, &trigger, "25").await?;
    tokio::time::sleep(Duration::from_millis(200)).await;
    write_typed_value(&client, &trigger, "46").await?;
    let event = timeout(Duration::from_secs(5), rx.recv())
        .await
        .context("等待重新暴露后事件超时")?
        .context("事件通道关闭")?;
    let extras: std::collections::HashMap<_, _> = event.extra_fields.iter().cloned().collect();
    assert_eq!(extras.get("BaseBTag").map(String::as_str), Some("base"));
    assert_eq!(extras.get("ChildTag").map(String::as_str), Some("child"));

    let _ = client.disconnect().await;
    let _ = server.kill();
    let _ = server.wait();
    Ok(())
}

#[tokio::test]
async fn node_id_string_struct_type_super_type_hot_reloads_incrementally() -> Result<()> {
    tokio::task::LocalSet::new()
        .run_until(Box::pin(
            node_id_string_struct_type_super_type_hot_reloads_incrementally_inner(),
        ))
        .await
}

async fn node_id_string_struct_type_super_type_hot_reloads_incrementally_inner() -> Result<()> {
    let port = free_port()?;
    let endpoint = format!("opc.tcp://127.0.0.1:{port}");
    // 子类型声明在父类型之前，覆盖启动与重新暴露时的依赖排序。
    let initial = r#"[[objects]]
id = "AuxRoot"
namespace = "urn:dtsp:opcua:aux"
browse_name = "AuxRoot"
display_name = "AuxRoot"

[[points]]
id = "AuxParam"
namespace = "urn:dtsp:opcua:aux"
parent = "AuxRoot"
browse_name = "AuxParam"
display_name = "AuxParam"
data_type = "structure"
struct_type = "AuxChild"
initial_value = { Kp = 1.5, Count = 2 }
access = "read_write"

[[struct_types]]
id = "AuxChild"
namespace = "urn:dtsp:opcua:aux"
display_name = "AuxChild"
super_type = "ns=2;s=AuxBaseA"
fields = [
  { name = "Kp", data_type = "double" },
  { name = "Count", data_type = "int32" },
]

[[struct_types]]
id = "AuxBaseA"
namespace = "urn:dtsp:opcua:aux"
display_name = "AuxBaseA"
fields = [
  { name = "Kp", data_type = "double" },
]
"#;
    let updated = initial.replace("AuxBaseA", "AuxBaseB");
    assert!(
        updated.contains("super_type = \"ns=2;s=AuxBaseB\""),
        "测试配置替换失败"
    );
    assert!(updated.contains("id = \"AuxBaseB\""), "测试配置替换失败");
    let hidden = updated
        .replace(
            "id = \"AuxBaseB\"\nnamespace = \"urn:dtsp:opcua:aux\"\n",
            "id = \"AuxBaseB\"\nnamespace = \"urn:dtsp:opcua:unexposed\"\n",
        )
        .replace(
            "id = \"AuxChild\"\nnamespace = \"urn:dtsp:opcua:aux\"\n",
            "id = \"AuxChild\"\nnamespace = \"urn:dtsp:opcua:unexposed\"\n",
        )
        .replace(
            "id = \"AuxParam\"\nnamespace = \"urn:dtsp:opcua:aux\"\n",
            "id = \"AuxParam\"\nnamespace = \"urn:dtsp:opcua:unexposed\"\n",
        );
    assert!(hidden.contains("id = \"AuxChild\"\nnamespace = \"urn:dtsp:opcua:unexposed\""));
    assert!(hidden.contains("id = \"AuxParam\"\nnamespace = \"urn:dtsp:opcua:unexposed\""));

    let config = TempConfig::write(
        port,
        &common::server_toml_with_namespaces(port, &["urn:dtsp:opcua:lab", "urn:dtsp:opcua:aux"]),
        initial,
    )?;
    let points_file = config.dir().join("config").join("points.toml");
    let (mut server, mut logs) = spawn_server_capture(config.dir())?;

    let client = wait_connectable(&endpoint).await?;
    let aux_ns = resolve_namespace(&client, "urn:dtsp:opcua:aux").await?;
    let aux_child = ua::NodeId::string(aux_ns, "AuxChild");
    let aux_base_a = ua::NodeId::string(aux_ns, "AuxBaseA");
    let aux_base_b = ua::NodeId::string(aux_ns, "AuxBaseB");
    let aux_param = ua::NodeId::string(aux_ns, "AuxParam");

    assert_eq!(
        subtype_parents(&client, &aux_child).await?,
        vec![aux_base_a],
        "字符串 NodeId StructType.super_type 应指向 aux 中真实父类型节点"
    );
    assert_eq!(
        read_data_type(&client, &aux_param).await?,
        aux_child,
        "结构点位 DataType 应指向字符串父链子结构类型"
    );
    let (schema, value_before) = read_struct_schema_value(&client, &aux_param).await?;
    assert_eq!(
        schema
            .fields
            .iter()
            .map(|field| field.name.as_str())
            .collect::<Vec<_>>(),
        vec!["Kp", "Count"],
        "结构点位字段应与新结构类型一致"
    );
    assert!(
        value_before.contains("1.5") && value_before.contains('2'),
        "结构点位当前值应保持初始值: {value_before}"
    );

    std::fs::write(&points_file, &updated)?;
    let applied = wait_for_line(&mut logs, "[ConfigReload]", "点位配置已增量应用").await?;
    assert!(applied.contains("会话与订阅保持"), "{applied}");
    assert_eq!(
        subtype_parents(&client, &aux_child).await?,
        vec![aux_base_b.clone()],
        "切换字符串 NodeId 父类型后 StructType.super_type 应指向 AuxBaseB"
    );
    assert_eq!(
        read_data_type(&client, &aux_param).await?,
        aux_child,
        "父类型切换后结构点位应仍指向 AuxChild"
    );
    let (_, value_after) = read_struct_schema_value(&client, &aux_param).await?;
    assert_eq!(
        value_after, value_before,
        "父类型切换后结构点位当前值应保持"
    );

    std::fs::write(&points_file, &hidden)?;
    let applied = wait_for_line(&mut logs, "[ConfigReload]", "点位配置已增量应用").await?;
    assert!(applied.contains("会话与订阅保持"), "{applied}");
    for node in [&aux_child, &aux_base_b, &aux_param] {
        assert_eq!(
            read_browse_name_text(&client, node).await?,
            None,
            "命名空间隐藏后结构节点 {node:?} 应被删除"
        );
    }

    std::fs::write(&points_file, &updated)?;
    let applied = wait_for_line(&mut logs, "[ConfigReload]", "点位配置已增量应用").await?;
    assert!(applied.contains("会话与订阅保持"), "{applied}");
    assert_eq!(
        subtype_parents(&client, &aux_child).await?,
        vec![aux_base_b],
        "重新暴露后字符串 super_type 子结构应恢复 HasSubtype 引用"
    );
    assert_eq!(
        read_data_type(&client, &aux_param).await?,
        aux_child,
        "重新暴露后结构点位 DataType 应恢复指向 AuxChild"
    );
    let (_, value_restored) = read_struct_schema_value(&client, &aux_param).await?;
    assert_eq!(
        value_restored, value_before,
        "重新暴露后结构点位当前值应由 PointStore 保留"
    );

    let _ = client.disconnect().await;
    let _ = server.kill();
    let _ = server.wait();
    Ok(())
}
