use crate::authorization::{Authorization, ServerAccessControl};
use crate::data_source::{PointDataSource, WriteStats};
use crate::security::SecuritySettings;
use anyhow::{Context, Result};
use comm_config::{
    AppConfig, OpcuaConfig, OpcuaRole, PointAccess, PointConfig, PointDataType, PointsConfig,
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
    UA_NS0ID_ORGANIZES, UA_NS0ID_STRING, UA_NS0ID_UINT32, UA_NS0ID_UINT64,
};
use std::{
    collections::HashMap,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

/// 外部写入范围优先取 limits；未配置时回退到 simulation 的 min/max（兼容旧配置）。
fn write_limits(point: &PointConfig) -> (Option<f64>, Option<f64>) {
    point
        .limits
        .as_ref()
        .map(|limits| (Some(limits.min), Some(limits.max)))
        .or_else(|| {
            point
                .simulation
                .as_ref()
                .map(|simulation| (Some(simulation.min), Some(simulation.max)))
        })
        .unwrap_or((None, None))
}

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
            let n = value.as_integer().context("Int64 初始值必须为整数")?;
            PointValue::Int64(n)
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

/// 按配置创建 Server：启用安全策略时加载本端证书；未显式 accept_all 时用信任列表
/// （可选 CRL）校验客户端证书。配置了用户时同时启用角色授权，否则保持默认匿名访问。
fn build_server(
    endpoint: &str,
    security: &SecuritySettings,
    authorization: Option<&Authorization>,
) -> Result<(Server, ServerRunner)> {
    let trust_list = if security.is_secure() && !security.accept_all {
        anyhow::ensure!(
            security.trust_list.is_some(),
            "启用安全策略但未配置 security.trust_list；如需跳过客户端证书校验，请显式设置 security.accept_all = true（仅限实验环境）"
        );
        Some(
            security
                .server_trust_list()
                .context("加载服务端信任列表失败")?,
        )
    } else {
        None
    };

    let builder = if security.is_secure() {
        let (certificate, private_key) = security.load_certificate()?;
        let builder = ServerBuilder::default_with_security_policies(
            DEFAULT_PORT_NUMBER,
            &certificate,
            &private_key,
        )
        .context("创建安全策略 Server 失败")?
        .server_urls(&[endpoint]);

        if security.accept_all {
            builder.accept_all()
        } else {
            builder
        }
    } else {
        ServerBuilder::default().server_urls(&[endpoint])
    };

    let access_control = if authorization.is_some() || trust_list.is_some() {
        Some(ServerAccessControl::new(
            authorization.map(Authorization::access_control),
            trust_list,
        ))
    } else {
        None
    };

    let builder = if let Some(access_control) = access_control {
        builder
            .access_control(access_control)
            .context("配置证书信任列表/节点级访问控制失败")?
    } else {
        builder
    };

    Ok(builder.build())
}

/// 服务端内部诊断变量；固定 NodeId 读取，不参与业务点位发现。
#[derive(Clone)]
struct DiagnosticsNodes {
    session_count: ua::NodeId,
    uptime: ua::NodeId,
    simulation_updates: ua::NodeId,
    external_writes: ua::NodeId,
    write_rejects: ua::NodeId,
}

/// 单个已配置完成、等待启动的 Server 实例。
struct ServerRuntime {
    server: Server,
    runner: ServerRunner,
    diagnostics: DiagnosticsNodes,
    /// 访问控制回调在 Server 运行期间必须保持有效，不能提前释放。
    _authorization: Option<Authorization>,
}

fn write_u64(server: &Server, node: &ua::NodeId, value: u64) {
    if let Err(err) = server.write_value(node, &ua::Variant::scalar(ua::UInt64::new(value))) {
        eprintln!("[Diagnostics] 写入 {node:?} 失败: {err:#}");
    }
}

/// 在诊断对象下创建只读变量节点。
fn add_diagnostic_node(
    server: &Server,
    ns: u16,
    parent: &ua::NodeId,
    node_id: &str,
    browse_name: &str,
    data_type: u32,
) -> Result<ua::NodeId> {
    let display_name = ua::LocalizedText::new("zh-CN", browse_name)?;

    Ok(server.add_variable_node(VariableNode {
        requested_new_node_id: Some(ua::NodeId::string(ns, node_id)),
        parent_node_id: parent.clone(),
        reference_type_id: ua::NodeId::ns0(UA_NS0ID_HASCOMPONENT),
        browse_name: ua::QualifiedName::new(ns, browse_name),
        type_definition: ua::NodeId::ns0(UA_NS0ID_BASEDATAVARIABLETYPE),
        attributes: ua::VariableAttributes::default()
            .with_data_type(&ua::NodeId::ns0(data_type))
            .with_access_level(&ua::AccessLevelType::NONE.with_current_read(true))
            .with_display_name(&display_name)
            .with_value_rank(-1),
    })?)
}

/// 创建一个 Server 实例：注册命名空间、诊断节点、对象层级与点位节点。
/// 多个实例共享同一个 `PointStore`。
fn configure_server(
    opcua: &OpcuaConfig,
    points: &PointsConfig,
    point_store: &PointStore,
    write_stats: &Arc<WriteStats>,
) -> Result<ServerRuntime> {
    let endpoint = opcua.endpoint.trim();

    if !endpoint.starts_with("opc.tcp://") {
        anyhow::bail!("无效的 OPC UA Endpoint: {endpoint}");
    }

    let security = SecuritySettings::from_config(opcua)?;
    let authorization = Authorization::from_config(&security, points)?;
    let (server, runner) = build_server(endpoint, &security, authorization.as_ref())?;

    // 注册命名空间
    let ns = server.add_namespace(&opcua.namespace_uri);

    // 诊断对象：所有内部指标集中在这里，并由 browse_tree 整体排除，
    // 避免混入业务点位发现与订阅。值由后台线程每秒刷新。
    let diagnostics_name = ua::LocalizedText::new("zh-CN", "ServerDiagnostics")?;
    let diagnostics_parent = server.add_object_node(ObjectNode {
        requested_new_node_id: Some(ua::NodeId::string(ns, crate::DIAGNOSTICS_OBJECT_ID)),
        parent_node_id: ua::NodeId::ns0(UA_NS0ID_OBJECTSFOLDER),
        reference_type_id: ua::NodeId::ns0(UA_NS0ID_ORGANIZES),
        browse_name: ua::QualifiedName::new(ns, "ServerDiagnostics"),
        type_definition: ua::NodeId::ns0(UA_NS0ID_BASEOBJECTTYPE),
        attributes: ua::ObjectAttributes::default().with_display_name(&diagnostics_name),
    })?;

    let session_count = add_diagnostic_node(
        &server,
        ns,
        &diagnostics_parent,
        crate::SESSION_COUNT_NODE_ID,
        "ClientSessionCount",
        UA_NS0ID_UINT32,
    )?;
    let uptime = add_diagnostic_node(
        &server,
        ns,
        &diagnostics_parent,
        crate::UPTIME_NODE_ID,
        "ServerUptimeSeconds",
        UA_NS0ID_UINT64,
    )?;
    let point_count = add_diagnostic_node(
        &server,
        ns,
        &diagnostics_parent,
        crate::POINT_COUNT_NODE_ID,
        "ServerPointCount",
        UA_NS0ID_UINT32,
    )?;
    let simulation_updates = add_diagnostic_node(
        &server,
        ns,
        &diagnostics_parent,
        crate::SIMULATION_UPDATES_NODE_ID,
        "SimulationUpdates",
        UA_NS0ID_UINT64,
    )?;
    let external_writes = add_diagnostic_node(
        &server,
        ns,
        &diagnostics_parent,
        crate::EXTERNAL_WRITES_NODE_ID,
        "ExternalWrites",
        UA_NS0ID_UINT64,
    )?;
    let write_rejects = add_diagnostic_node(
        &server,
        ns,
        &diagnostics_parent,
        crate::WRITE_REJECTS_NODE_ID,
        "WriteRejects",
        UA_NS0ID_UINT64,
    )?;

    // 点位数在启动后不变，只写一次；其余指标由诊断线程刷新。
    server.write_value(
        &point_count,
        &ua::Variant::scalar(ua::UInt32::new(
            u32::try_from(points.points.len()).unwrap_or(u32::MAX),
        )),
    )?;
    // 先写 0 保证诊断线程第一次刷新前也能读到完整指标，TUI 不必等下一轮心跳。
    for node in [
        &uptime,
        &simulation_updates,
        &external_writes,
        &write_rejects,
    ] {
        write_u64(&server, node, 0);
    }

    // 创建 OPC UA Object 节点：按父子依赖分层，父对象必须先创建。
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

    // 创建 OPC UA Variable 节点（读写都由 PointDataSource 回调处理）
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
                node_id: point_node_id.clone(),
                store: point_store.clone(),
                writable: matches!(point.access, PointAccess::ReadWrite),
                write_stats: write_stats.clone(),
            },
        )?;

        if let Some(authorization) = &authorization {
            authorization.register_point(point_node_id, point);
        }
    }

    Ok(ServerRuntime {
        server,
        runner,
        diagnostics: DiagnosticsNodes {
            session_count,
            uptime,
            simulation_updates,
            external_writes,
            write_rejects,
        },
        _authorization: authorization,
    })
}

pub fn run_server(app: &AppConfig, points: &PointsConfig) -> Result<()> {
    // 1. 初始化统一点位存储：所有 Server 实例共享，任一实例写入对其他实例可见。
    let point_store = PointStore::new(1024);
    let write_stats = Arc::new(WriteStats::default());
    let simulation_updates = Arc::new(AtomicU64::new(0));

    for point in &points.points {
        let initial_value =
            point_initial_value(point).with_context(|| format!("点位 {} 初始值错误", point.id))?;

        point_store.register(point.id.clone(), initial_value)?;
        let (min, max) = write_limits(point);
        point_store.register_metadata(
            point.id.clone(),
            PointMetadata {
                writable: matches!(point.access, PointAccess::ReadWrite),
                min,
                max,
            },
        )?;
    }

    // 2. 为每个启用的 Server 连接创建独立实例。
    let mut runtimes = Vec::new();

    for (id, opcua) in app.enabled_opcua_connections(OpcuaRole::Server) {
        runtimes.push(
            configure_server(opcua, points, &point_store, &write_stats)
                .with_context(|| format!("Server 连接 {id} 初始化失败"))?,
        );
    }

    anyhow::ensure!(!runtimes.is_empty(), "未找到启用的 OPC UA Server 配置");

    // 3. 启动运行时
    let running = AtomicBool::new(true);

    thread::scope(|scope| -> Result<()> {
        // 3.1 Simulation 线程：只更新 PointStore，不直接操作 OPC UA Server
        let simulation_store = point_store.clone();
        let simulation_running = &running;
        let simulation_points = points;
        let simulation_counter = Arc::clone(&simulation_updates);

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
                            simulation_counter.fetch_add(1, Ordering::Relaxed);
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

        // 3.2 每个 Server 一个诊断线程：UA_Server_getStatistics 线程安全。
        let diagnostics_started = Instant::now();
        let stats_threads: Vec<_> = runtimes
            .iter()
            .map(|runtime| {
                let stats_server = runtime.server.clone();
                let nodes = runtime.diagnostics.clone();
                let stats_write_stats = Arc::clone(&write_stats);
                let stats_simulation_updates = Arc::clone(&simulation_updates);
                let stats_running = &running;

                scope.spawn(move || {
                    let mut last_sessions = None;
                    while stats_running.load(Ordering::Relaxed) {
                        thread::sleep(Duration::from_secs(1));

                        let count = stats_server.statistics().ss().current_session_count();
                        if last_sessions != Some(count) {
                            let value = u32::try_from(count).unwrap_or(u32::MAX);
                            if let Err(err) = stats_server.write_value(
                                &nodes.session_count,
                                &ua::Variant::scalar(ua::UInt32::new(value)),
                            ) {
                                eprintln!("[Diagnostics] 写入会话数失败: {err:#}");
                            }
                            last_sessions = Some(count);
                        }

                        write_u64(
                            &stats_server,
                            &nodes.uptime,
                            diagnostics_started.elapsed().as_secs(),
                        );
                        write_u64(
                            &stats_server,
                            &nodes.simulation_updates,
                            stats_simulation_updates.load(Ordering::Relaxed),
                        );
                        write_u64(
                            &stats_server,
                            &nodes.external_writes,
                            stats_write_stats.accepted.load(Ordering::Relaxed),
                        );
                        write_u64(
                            &stats_server,
                            &nodes.write_rejects,
                            stats_write_stats.rejected.load(Ordering::Relaxed),
                        );
                    }
                })
            })
            .collect();

        // 3.3 第一个 Server 在主线程运行并负责响应 Ctrl-C，其余实例在线程中运行。
        let primary = runtimes.remove(0);
        let ServerRuntime {
            runner,
            server: _primary_server,
            diagnostics: _,
            _authorization: _primary_authorization,
        } = primary;

        let mut extra_threads = Vec::new();

        for runtime in runtimes {
            let extra_running = &running;

            extra_threads.push(scope.spawn(move || {
                let ServerRuntime {
                    runner,
                    server: _server,
                    diagnostics: _,
                    _authorization,
                } = runtime;

                runner.run_until_cancelled(|| !extra_running.load(Ordering::Relaxed))
            }));
        }

        let primary_result = runner.run_until_interrupt();

        // 停止模拟器和所有额外 Server。
        running.store(false, Ordering::Relaxed);

        simulation_thread.join().expect("Simulation 线程异常");

        for thread in stats_threads {
            thread.join().expect("Diagnostics 线程异常");
        }

        primary_result?;

        for thread in extra_threads {
            thread.join().expect("Server 线程异常")?;
        }

        Ok(())
    })
}

#[cfg(test)]
mod tests {
    use super::write_limits;
    use comm_config::PointsConfig;

    fn point_with(extra: &str) -> comm_config::PointConfig {
        let config: PointsConfig = toml::from_str(&format!(
            r#"[[objects]]
id = "Process"
browse_name = "Process"
display_name = "Process"

[[points]]
id = "Temperature"
parent = "Process"
browse_name = "Temperature"
display_name = "Temperature"
data_type = "double"
initial_value = 25.0
access = "read_write"
{extra}
"#
        ))
        .expect("测试 TOML 解析失败");

        config.points.into_iter().next().unwrap()
    }

    #[test]
    fn limits_override_simulation_bounds() {
        let point = point_with(
            r#"[points.simulation]
enabled = false
interval_ms = 1000
mode = "increment"
step = 0.5
min = 25.0
max = 40.0

[points.limits]
min = 0.0
max = 100.0"#,
        );

        assert_eq!(write_limits(&point), (Some(0.0), Some(100.0)));
    }

    #[test]
    fn simulation_bounds_are_the_fallback() {
        let point = point_with(
            r#"[points.simulation]
enabled = false
interval_ms = 1000
mode = "increment"
step = 0.5
min = 25.0
max = 40.0"#,
        );

        assert_eq!(write_limits(&point), (Some(25.0), Some(40.0)));
    }

    #[test]
    fn point_without_limits_has_no_write_range() {
        assert_eq!(write_limits(&point_with("")), (None, None));
    }
}
