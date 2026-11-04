use crate::authorization::Authorization;
use crate::data_source::PointDataSource;
use crate::security::SecuritySettings;
use anyhow::{Context, Result};
use comm_config::{
    AppConfig, ConnectionConfig, OpcuaRole, PointAccess, PointConfig, PointDataType, PointsConfig,
};
use comm_core::PointMetadata;
use comm_core::{PointStore, PointValue};
use open62541::{
    Attributes, DEFAULT_PORT_NUMBER, ObjectNode, Server, ServerBuilder, ServerRunner, VariableNode,
    ua,
};
use open62541_sys::{
    UA_NS0ID_BASEDATAVARIABLETYPE, UA_NS0ID_BASEOBJECTTYPE, UA_NS0ID_BOOLEAN, UA_NS0ID_DOUBLE,
    UA_NS0ID_HASCOMPONENT, UA_NS0ID_INT32, UA_NS0ID_INT64, UA_NS0ID_OBJECTSFOLDER,
    UA_NS0ID_ORGANIZES, UA_NS0ID_STRING, UA_NS0ID_UINT32,
};
use std::{
    collections::HashMap,
    sync::atomic::{AtomicBool, Ordering},
    thread,
    time::{Duration, Instant},
};

fn point_initial_value(point: &PointConfig) -> Result<PointValue> {
    let value = &point.initial_value;

    let result = match point.data_type {
        PointDataType::Boolean => {
            PointValue::Boolean(value.as_bool().context("Boolean 初始值必须为 true/false")?)
        }

        PointDataType::Int32 => {
            let n = value.as_integer().context("Int32 初始值必须为整数")?;
            PointValue::Int32(i32::try_from(n)?)
        }

        PointDataType::Int64 => {
            PointValue::Int64(value.as_integer().context("Int64 初始值必须为整数")?)
        }

        PointDataType::Double => {
            let n = value
                .as_float()
                .or_else(|| value.as_integer().map(|n| n as f64))
                .context("Double 初始值必须为数字")?;

            anyhow::ensure!(n.is_finite(), "Double 初始值不能是 NaN/Infinity");
            PointValue::Double(n)
        }

        PointDataType::String => PointValue::String(
            value
                .as_str()
                .context("String 初始值必须为字符串")?
                .to_owned(),
        ),
    };

    Ok(result)
}

fn point_ua_data_type(data_type: PointDataType) -> ua::NodeId {
    let id = match data_type {
        PointDataType::Boolean => UA_NS0ID_BOOLEAN,
        PointDataType::Int32 => UA_NS0ID_INT32,
        PointDataType::Int64 => UA_NS0ID_INT64,
        PointDataType::Double => UA_NS0ID_DOUBLE,
        PointDataType::String => UA_NS0ID_STRING,
    };

    ua::NodeId::ns0(id)
}

/// 按配置创建 Server：启用安全策略时加载本端证书并接受客户端证书（仅实验），
/// 配置了用户时启用角色授权，其余情况保持默认匿名访问。
fn build_server(
    endpoint: &str,
    security: &SecuritySettings,
    authorization: Option<&Authorization>,
) -> Result<(Server, ServerRunner)> {
    let builder = if security.is_secure() {
        // open62541 Rust 封装未暴露服务端信任列表/自定义校验，只能接受任意客户端证书。
        anyhow::ensure!(
            security.accept_all,
            "服务端尚不支持信任列表，启用安全策略时请设置 security.accept_all = true（仅限实验环境）"
        );
        let (certificate, private_key) = security.load_certificate()?;
        ServerBuilder::default_with_security_policies(
            DEFAULT_PORT_NUMBER,
            &certificate,
            &private_key,
        )
        .context("创建安全策略 Server 失败")?
        .server_urls(&[endpoint])
        .accept_all()
    } else {
        ServerBuilder::default().server_urls(&[endpoint])
    };

    let builder = if let Some(authorization) = authorization {
        builder
            .access_control(authorization.access_control())
            .context("配置节点级访问控制失败")?
    } else {
        builder
    };

    Ok(builder.build())
}

pub fn run_server(app: &AppConfig, points: &PointsConfig) -> Result<()> {
    // 1. 查找启用的 OPC UA Server 配置
    let opcua = app
        .connections
        .iter()
        .find_map(|connection| match connection {
            ConnectionConfig::Opcua {
                role: OpcuaRole::Server,
                enabled: true,
                opcua,
                ..
            } => Some(opcua),
            _ => None,
        })
        .context("未找到启用的 OPC UA Server 配置")?;

    // 2. 从 TOML 配置创建 Server
    let endpoint = opcua.endpoint.trim();

    if !endpoint.starts_with("opc.tcp://") {
        anyhow::bail!("无效的 OPC UA Endpoint: {endpoint}");
    }

    let security = SecuritySettings::from_config(opcua)?;
    let authorization = Authorization::from_config(&security, points)?;
    let (server, runner) = build_server(endpoint, &security, authorization.as_ref())?;

    // 3. 注册命名空间
    let ns = server.add_namespace(&opcua.namespace_uri);

    // 3.1 会话数诊断变量：由后台线程每秒写入，供 TUI 显示真实客户端连接数。
    let session_count_name = ua::LocalizedText::new("zh-CN", "ClientSessionCount")?;
    let session_count_node = server.add_variable_node(VariableNode {
        requested_new_node_id: Some(ua::NodeId::string(ns, crate::SESSION_COUNT_NODE_ID)),
        parent_node_id: ua::NodeId::ns0(UA_NS0ID_OBJECTSFOLDER),
        reference_type_id: ua::NodeId::ns0(UA_NS0ID_ORGANIZES),
        browse_name: ua::QualifiedName::new(ns, "ClientSessionCount"),
        type_definition: ua::NodeId::ns0(UA_NS0ID_BASEDATAVARIABLETYPE),
        attributes: ua::VariableAttributes::default()
            .with_data_type(&ua::NodeId::ns0(UA_NS0ID_UINT32))
            .with_access_level(&ua::AccessLevelType::NONE.with_current_read(true))
            .with_display_name(&session_count_name)
            .with_value_rank(-1),
    })?;

    // 4. 初始化统一点位存储
    let point_store = PointStore::new(1024);

    for point in &points.points {
        let initial_value =
            point_initial_value(point).with_context(|| format!("点位 {} 初始值错误", point.id))?;

        point_store.register(point.id.clone(), initial_value)?;
        point_store.register_metadata(
            point.id.clone(),
            PointMetadata {
                writable: matches!(point.access, PointAccess::ReadWrite),
                min: point.simulation.as_ref().map(|s| s.min),
                max: point.simulation.as_ref().map(|s| s.max),
            },
        )?;
    }

    // 5. 创建 OPC UA Object 节点：按父子依赖分层，父对象必须先创建。
    let mut objects: HashMap<String, ua::NodeId> = HashMap::new();
    let mut pending: Vec<_> = points.objects.iter().collect();

    while !pending.is_empty() {
        let before = pending.len();
        let mut unresolved = Vec::new();

        for object in pending {
            let parent_node_id = match object.parent.as_deref() {
                None => ua::NodeId::ns0(UA_NS0ID_OBJECTSFOLDER),
                Some(parent) => match objects.get(parent) {
                    Some(node_id) => node_id.clone(),
                    None => {
                        unresolved.push(object);
                        continue;
                    }
                },
            };

            let display_name = ua::LocalizedText::new("zh-CN", &object.display_name)?;

            let node_id = server.add_object_node(ObjectNode {
                requested_new_node_id: Some(ua::NodeId::string(ns, &object.id)),
                parent_node_id,
                reference_type_id: ua::NodeId::ns0(UA_NS0ID_ORGANIZES),
                browse_name: ua::QualifiedName::new(ns, &object.browse_name),
                type_definition: ua::NodeId::ns0(UA_NS0ID_BASEOBJECTTYPE),
                attributes: ua::ObjectAttributes::default().with_display_name(&display_name),
            })?;

            objects.insert(object.id.clone(), node_id);
        }

        // 校验会拦截缺失父对象和环；这里防御配置绕过校验的情况，避免死循环。
        anyhow::ensure!(
            unresolved.len() < before,
            "对象层级无法解析：父对象不存在或存在循环依赖"
        );
        pending = unresolved;
    }

    // 6. 创建 OPC UA Variable 节点（读写都由 PointDataSource 回调处理）
    // 注意：不要再对这类节点调用 server.write_value()，它会回调 DataSource::write，
    // 造成 PointStore.update → 回写 → update 的死循环。
    for point in &points.points {
        let parent = objects
            .get(&point.parent)
            .with_context(|| format!("找不到父对象: {}", point.parent))?;

        let access = match point.access {
            PointAccess::ReadOnly => ua::AccessLevelType::NONE.with_current_read(true),
            PointAccess::ReadWrite => ua::AccessLevelType::NONE
                .with_current_read(true)
                .with_current_write(true),
        };

        let display_name = ua::LocalizedText::new("zh-CN", &point.display_name)?;
        let point_node_id = ua::NodeId::string(ns, &point.id);

        server.add_data_source_variable_node(
            VariableNode {
                requested_new_node_id: Some(point_node_id.clone()),
                parent_node_id: parent.clone(),
                reference_type_id: ua::NodeId::ns0(UA_NS0ID_HASCOMPONENT),
                browse_name: ua::QualifiedName::new(ns, &point.browse_name),
                type_definition: ua::NodeId::ns0(UA_NS0ID_BASEDATAVARIABLETYPE),
                attributes: ua::VariableAttributes::default()
                    .with_data_type(&point_ua_data_type(point.data_type))
                    .with_access_level(&access)
                    .with_display_name(&display_name)
                    .with_value_rank(-1),
            },
            PointDataSource {
                point_id: point.id.clone(),
                store: point_store.clone(),
                writable: matches!(point.access, PointAccess::ReadWrite),
            },
        )?;

        if let Some(authorization) = &authorization {
            authorization.register_point(point_node_id, point);
        }
    }

    // 7. 启动运行时
    let running = AtomicBool::new(true);

    thread::scope(|scope| -> Result<()> {
        // 7.1 Simulation 线程
        // 只更新 PointStore，不直接操作 OPC UA Server
        let simulation_store = point_store.clone();
        let simulation_running = &running;
        let simulation_points = points;

        let simulation_thread = scope.spawn(move || {
            let mut last_updates: Vec<Instant> = simulation_points
                .points
                .iter()
                .map(|_| Instant::now())
                .collect();

            while simulation_running.load(Ordering::Relaxed) {
                thread::sleep(Duration::from_millis(20));

                for (i, point) in simulation_points.points.iter().enumerate() {
                    if !simulation_running.load(Ordering::Relaxed) {
                        break;
                    }

                    let Some(sim) = &point.simulation else {
                        continue;
                    };
                    // 当前 Simulation 只支持 Double
                    if point.data_type != PointDataType::Double {
                        continue;
                    }

                    if !sim.enabled {
                        continue;
                    }

                    if last_updates[i].elapsed() < Duration::from_millis(sim.interval_ms) {
                        continue;
                    }

                    last_updates[i] = Instant::now();

                    let current = match simulation_store.get(&point.id) {
                        Ok(state) => state,
                        Err(err) => {
                            eprintln!("[Simulation] {} 读取失败: {err}", point.id);
                            continue;
                        }
                    };

                    let PointValue::Double(current_value) = current.value else {
                        eprintln!("[Simulation] {} 不是 Double 类型", point.id);
                        continue;
                    };

                    let mut next_value = current_value + sim.step;

                    if next_value > sim.max {
                        next_value = sim.min;
                    }

                    match simulation_store.update(&point.id, PointValue::Double(next_value)) {
                        Ok(state) => {
                            println!(
                                "[Simulation] {} = {:.3}, revision={}",
                                point.id, next_value, state.revision
                            );
                        }
                        Err(err) => {
                            eprintln!("[Simulation] {} 更新失败: {err}", point.id);
                        }
                    }
                }
            }
        });

        // 7.2 会话数诊断线程：UA_Server_getStatistics 线程安全，按秒刷新变量节点。
        let stats_server = &server;
        let stats_running = &running;
        let stats_node = session_count_node.clone();

        let stats_thread = scope.spawn(move || {
            let mut last = None;
            while stats_running.load(Ordering::Relaxed) {
                thread::sleep(Duration::from_secs(1));

                let count = stats_server.statistics().ss().current_session_count();
                if last == Some(count) {
                    continue;
                }

                let value = u32::try_from(count).unwrap_or(u32::MAX);
                if let Err(err) = stats_server
                    .write_value(&stats_node, &ua::Variant::scalar(ua::UInt32::new(value)))
                {
                    eprintln!("[Diagnostics] 写入会话数失败: {err:#}");
                }
                last = Some(count);
            }
        });

        // 8. 主线程运行 OPC UA Server
        let result = runner.run_until_interrupt();

        // 停止模拟器产生新事件
        running.store(false, Ordering::Relaxed);

        simulation_thread.join().expect("Simulation 线程异常");
        stats_thread.join().expect("Diagnostics 线程异常");

        result?;

        Ok(())
    })
}
