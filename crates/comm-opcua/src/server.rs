use crate::authorization::{Authorization, ServerAccessControl};
use crate::data_source::{PointDataSource, WriteStats};
use crate::security::SecuritySettings;
use anyhow::{Context, Result};
use comm_config::{
    OpcuaConfig, OpcuaConnections, OpcuaRole, PointAccess, PointConfig, PointDataType,
    PointsConfig, load_points, validate_points,
};
use comm_core::PointMetadata;
use comm_core::{PointError, PointStore, PointValue};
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
    fs,
    path::{Path, PathBuf},
    sync::{
        Arc, RwLock,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    thread,
    time::{Duration, Instant, UNIX_EPOCH},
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

/// 证书/私钥文件的轻量指纹：修改时间（纳秒）与文件大小。
fn file_stamp(path: &Path) -> Option<(u128, u64)> {
    let metadata = fs::metadata(path).ok()?;
    let modified = metadata
        .modified()
        .ok()?
        .duration_since(UNIX_EPOCH)
        .ok()?
        .as_nanos();
    Some((modified, metadata.len()))
}

/// 收集需要监听变更的安全文件：服务端证书、私钥，以及信任/CRL 目录中的文件。
/// open62541 没有运行中换证书或信任列表的 API，变更后只能重建 UA_Server。
fn security_stamp(connections: &OpcuaConnections) -> Vec<(PathBuf, Option<(u128, u64)>)> {
    let mut stamps = Vec::new();

    for connection in connections.iter() {
        let Ok(security) = SecuritySettings::from_config(&connection.opcua) else {
            continue;
        };
        if !security.is_secure() {
            continue;
        }

        for path in [security.certificate, security.private_key]
            .into_iter()
            .flatten()
        {
            stamps.push((path.clone(), file_stamp(&path)));
        }

        for dir in [security.trust_list, security.crl_list]
            .into_iter()
            .flatten()
        {
            let Ok(entries) = std::fs::read_dir(&dir) else {
                continue;
            };
            let mut entries = entries
                .flatten()
                .map(|entry| entry.path())
                .filter(|path| path.is_file())
                .map(|path| {
                    let stamp = file_stamp(&path);
                    (path, stamp)
                })
                .collect::<Vec<_>>();
            // read_dir 顺序不稳定，排序后比较才能避免误判。
            entries.sort_by(|left, right| left.0.cmp(&right.0));
            stamps.extend(entries);
        }
    }

    stamps
}

fn wait_for_file_change_or_shutdown(
    connections: &OpcuaConnections,
    points_path: Option<&Path>,
    server_path: Option<&Path>,
    baseline: &Baseline,
    shutdown: &AtomicBool,
) {
    while !shutdown.load(Ordering::Relaxed) {
        if baseline
            .changed(connections, points_path, server_path)
            .is_some()
        {
            break;
        }
        thread::sleep(Duration::from_millis(200));
    }
}

fn build_runtimes(
    connections: &OpcuaConnections,
    points: &PointsConfig,
    point_store: &PointStore,
    write_stats: &Arc<WriteStats>,
) -> Result<Vec<ServerRuntime>> {
    let mut runtimes = Vec::new();

    for connection in connections.iter() {
        runtimes.push(
            configure_server(&connection.opcua, points, point_store, write_stats)
                .with_context(|| format!("Server 连接 {} 初始化失败", connection.id))?,
        );
    }

    anyhow::ensure!(!runtimes.is_empty(), "未找到启用的 OPC UA Server 配置");
    Ok(runtimes)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ReloadKind {
    Security,
    Points,
    Server,
}

#[derive(Clone, PartialEq, Eq)]
struct Baseline {
    security: Vec<(PathBuf, Option<(u128, u64)>)>,
    points: Option<(u128, u64)>,
    server: Option<(u128, u64)>,
}

impl Baseline {
    fn current(
        connections: &OpcuaConnections,
        points_path: Option<&Path>,
        server_path: Option<&Path>,
    ) -> Self {
        Self {
            security: security_stamp(connections),
            points: points_path.and_then(file_stamp),
            server: server_path.and_then(file_stamp),
        }
    }

    fn changed(
        &self,
        connections: &OpcuaConnections,
        points_path: Option<&Path>,
        server_path: Option<&Path>,
    ) -> Option<ReloadKind> {
        // server.toml 可能改变证书路径，先处理它，后续指纹按新配置计算。
        if server_path.and_then(file_stamp) != self.server {
            return Some(ReloadKind::Server);
        }
        if security_stamp(connections).as_slice() != self.security.as_slice() {
            return Some(ReloadKind::Security);
        }
        if points_path.and_then(file_stamp) != self.points {
            return Some(ReloadKind::Points);
        }
        None
    }
}

enum GenerationEnd {
    Shutdown,
    Reload(ReloadKind),
}

/// 跨代共享的 Server 运行参数。
struct ServerContext<'a> {
    connections: &'a OpcuaConnections,
    shutdown: &'a AtomicBool,
    points_path: Option<&'a Path>,
    server_path: Option<&'a Path>,
    uptime_start: Instant,
    write_stats: &'a Arc<WriteStats>,
    simulation_updates: &'a Arc<AtomicU64>,
}

/// 运行一代 Server 实例，直到收到停止信号或配置文件发生变化。
fn run_generation(
    runtimes: Vec<ServerRuntime>,
    context: &ServerContext<'_>,
    baseline: &Baseline,
) -> Result<GenerationEnd> {
    let running = AtomicBool::new(true);
    let failed = AtomicBool::new(false);

    thread::scope(|scope| -> Result<GenerationEnd> {
        let mut stats_handles = Vec::new();
        let mut runner_handles = Vec::new();

        for runtime in runtimes {
            let ServerRuntime {
                runner,
                server,
                diagnostics,
                _authorization: authorization,
            } = runtime;

            // 每个 Server 一个诊断线程：UA_Server_getStatistics 线程安全。
            let stats_server = server.clone();
            let stats_write_stats = Arc::clone(context.write_stats);
            let stats_simulation_updates = Arc::clone(context.simulation_updates);
            let stats_uptime_start = context.uptime_start;
            let stats_running = &running;

            stats_handles.push(scope.spawn(move || {
                let mut last_sessions = None;
                while stats_running.load(Ordering::Relaxed) {
                    thread::sleep(Duration::from_secs(1));

                    let count = stats_server.statistics().ss().current_session_count();
                    if last_sessions != Some(count) {
                        let value = u32::try_from(count).unwrap_or(u32::MAX);
                        if let Err(err) = stats_server.write_value(
                            &diagnostics.session_count,
                            &ua::Variant::scalar(ua::UInt32::new(value)),
                        ) {
                            eprintln!("[Diagnostics] 写入会话数失败: {err:#}");
                        }
                        last_sessions = Some(count);
                    }

                    write_u64(
                        &stats_server,
                        &diagnostics.uptime,
                        stats_uptime_start.elapsed().as_secs(),
                    );
                    write_u64(
                        &stats_server,
                        &diagnostics.simulation_updates,
                        stats_simulation_updates.load(Ordering::Relaxed),
                    );
                    write_u64(
                        &stats_server,
                        &diagnostics.external_writes,
                        stats_write_stats.accepted.load(Ordering::Relaxed),
                    );
                    write_u64(
                        &stats_server,
                        &diagnostics.write_rejects,
                        stats_write_stats.rejected.load(Ordering::Relaxed),
                    );
                }
            }));

            let runner_running = &running;
            let runner_failed = &failed;
            runner_handles.push(scope.spawn(move || {
                // 访问控制回调在 Server 运行期间必须保持有效。
                let _authorization = authorization;
                let result = runner.run_until_cancelled(|| !runner_running.load(Ordering::Relaxed));
                if result.is_err() {
                    runner_failed.store(true, Ordering::Relaxed);
                }
                result
            }));
        }

        // 主线程轮询停止标志与文件指纹，任一变化都结束本代 Server。
        let mut end = GenerationEnd::Shutdown;
        while !context.shutdown.load(Ordering::Relaxed) && !failed.load(Ordering::Relaxed) {
            if let Some(kind) = baseline.changed(
                context.connections,
                context.points_path,
                context.server_path,
            ) {
                end = GenerationEnd::Reload(kind);
                break;
            }
            thread::sleep(Duration::from_millis(200));
        }
        running.store(false, Ordering::Relaxed);

        for handle in stats_handles {
            handle.join().expect("Diagnostics 线程异常");
        }

        let mut first_error = None;
        for handle in runner_handles {
            let result = handle
                .join()
                .map_err(|_| anyhow::anyhow!("Server 线程异常"))?;
            if let Err(error) = result {
                first_error.get_or_insert(error);
            }
        }

        if let Some(error) = first_error {
            return Err(error.into());
        }
        Ok(end)
    })
}

/// 已有点位的数据类型变化无法在运行中平滑迁移，拒绝本次更新并保留旧配置。
fn ensure_compatible_points(current: &PointsConfig, next: &PointsConfig) -> Result<()> {
    for point in &next.points {
        if let Some(old) = current.points.iter().find(|old| old.id == point.id)
            && old.data_type != point.data_type
        {
            anyhow::bail!("点位 {} 数据类型变化需要重启进程", point.id);
        }
    }
    Ok(())
}

/// 把点位配置同步到 PointStore：新点位注册初始值，已有点位保留当前值，只刷新 metadata。
fn apply_points_store(store: &PointStore, points: &PointsConfig) -> Result<()> {
    for point in &points.points {
        if let Err(err) = store.get(&point.id) {
            if !matches!(err, PointError::NotFound(_)) {
                return Err(err.into());
            }

            let initial_value = point_initial_value(point)
                .with_context(|| format!("点位 {} 初始值错误", point.id))?;
            store.register(point.id.clone(), initial_value)?;
        }

        let (min, max) = write_limits(point);
        store.register_metadata(
            point.id.clone(),
            PointMetadata {
                writable: matches!(point.access, PointAccess::ReadWrite),
                min,
                max,
            },
        )?;
    }

    Ok(())
}

pub fn run_server(
    connections: &OpcuaConnections,
    points: &PointsConfig,
    points_path: Option<&Path>,
    server_path: Option<&Path>,
) -> Result<()> {
    // 1. 初始化统一点位存储：所有 Server 实例共享，任一实例写入对其他实例可见。
    let point_store = PointStore::new(1024);
    let write_stats = Arc::new(WriteStats::default());
    let simulation_updates = Arc::new(AtomicU64::new(0));
    apply_points_store(&point_store, points)?;

    // 点位配置由模拟线程与重载流程共享；generation 用于重载后重置模拟调度。
    let points_config: Arc<RwLock<PointsConfig>> = Arc::new(RwLock::new((*points).clone()));
    let points_generation = Arc::new(AtomicU64::new(0));

    // 2. Ctrl-C 由 tokio 监听：所有 Server 都改由取消标志驱动，便于进程内重启。
    let shutdown = Arc::new(AtomicBool::new(false));
    let signal_shutdown = Arc::clone(&shutdown);

    thread::spawn(move || {
        let Ok(runtime) = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
        else {
            eprintln!("[CertReload] 无法创建 Ctrl-C 监听运行时");
            return;
        };

        runtime.block_on(async {
            if tokio::signal::ctrl_c().await.is_err() {
                eprintln!("[CertReload] 监听 Ctrl-C 失败");
                return;
            }
            eprintln!("[Shutdown] 收到 Ctrl-C，正在停止 Server");
            signal_shutdown.store(true, Ordering::Relaxed);
        });
    });

    let uptime_start = Instant::now();

    thread::scope(|scope| -> Result<()> {
        // 3.1 Simulation 线程：只更新 PointStore，不直接操作 OPC UA Server
        let simulation_store = point_store.clone();
        let simulation_shutdown = &shutdown;
        let simulation_points = Arc::clone(&points_config);
        let simulation_generation = Arc::clone(&points_generation);
        let simulation_counter = Arc::clone(&simulation_updates);

        let simulation_thread = scope.spawn(move || {
            let mut last_updates: Vec<Instant> = Vec::new();
            let mut generation = u64::MAX;

            while !simulation_shutdown.load(Ordering::Relaxed) {
                thread::sleep(Duration::from_millis(20));

                // 点位配置重载后重置所有模拟定时，避免沿用旧点位的索引与计时。
                let points = simulation_points
                    .read()
                    .unwrap_or_else(|err| err.into_inner());
                let current_generation = simulation_generation.load(Ordering::Relaxed);
                if generation != current_generation {
                    last_updates = vec![Instant::now(); points.points.len()];
                    generation = current_generation;
                }

                for (i, point) in points.points.iter().enumerate() {
                    if simulation_shutdown.load(Ordering::Relaxed) {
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

        // 3.2 逐代运行：配置文件变化时重建全部 Server；
        // PointStore、模拟线程与诊断计数跨代保留。
        let result = (|| -> Result<()> {
            let mut started = false;
            let mut pending_reload = None;
            // server.toml 热重载后以新配置为准；旧配置在变更被拒绝时继续生效。
            let mut current_connections = connections.clone();

            loop {
                if shutdown.load(Ordering::Relaxed) {
                    break;
                }

                // 记录本次加载前的指纹，供运行期对比；文件在加载后又被修改时会再触发一次重启。
                let baseline = Baseline::current(&current_connections, points_path, server_path);
                let current_points = {
                    let guard = points_config.read().unwrap_or_else(|err| err.into_inner());
                    (*guard).clone()
                };

                let runtimes = match build_runtimes(
                    &current_connections,
                    &current_points,
                    &point_store,
                    &write_stats,
                ) {
                    Ok(runtimes) => runtimes,
                    Err(err) if !started => return Err(err),
                    Err(err) => {
                        eprintln!("[ConfigReload] 重新创建 Server 失败: {err:#}");
                        let failed =
                            Baseline::current(&current_connections, points_path, server_path);
                        wait_for_file_change_or_shutdown(
                            &current_connections,
                            points_path,
                            server_path,
                            &failed,
                            &shutdown,
                        );
                        continue;
                    }
                };

                match pending_reload.take() {
                    Some(ReloadKind::Security) => {
                        println!("[CertReload] Server 已重新加载安全配置并重启");
                    }
                    Some(ReloadKind::Points) => {
                        println!("[ConfigReload] 点位配置已重载，Server 已重启");
                    }
                    Some(ReloadKind::Server) => {
                        println!("[ConfigReload] server.toml 已重载，Server 已重启");
                    }
                    None => {}
                }

                let was_started = started;
                let context = ServerContext {
                    connections: &current_connections,
                    shutdown: &shutdown,
                    points_path,
                    server_path,
                    uptime_start,
                    write_stats: &write_stats,
                    simulation_updates: &simulation_updates,
                };

                match run_generation(runtimes, &context, &baseline) {
                    Ok(GenerationEnd::Shutdown) => break,
                    Ok(GenerationEnd::Reload(kind)) => {
                        started = true;
                        pending_reload = Some(kind);

                        match kind {
                            ReloadKind::Security => {
                                println!("[CertReload] 检测到服务端安全文件变更，正在重启 Server");
                            }
                            ReloadKind::Points => {
                                println!(
                                    "[ConfigReload] 检测到 points.toml 变更，正在重载点位配置"
                                );

                                let result = (|| -> Result<()> {
                                    let path = points_path
                                        .context("未配置 points.toml 路径，无法热重载")?;
                                    let next = load_points(path)?;
                                    validate_points(&next)?;
                                    ensure_compatible_points(&current_points, &next)?;
                                    apply_points_store(&point_store, &next)?;

                                    let mut config = points_config
                                        .write()
                                        .unwrap_or_else(|err| err.into_inner());
                                    *config = next;
                                    points_generation.fetch_add(1, Ordering::Relaxed);

                                    Ok(())
                                })();

                                if let Err(err) = result {
                                    eprintln!(
                                        "[ConfigReload] 拒绝 points.toml 变更: {err:#}；继续使用旧配置"
                                    );
                                    pending_reload = None;
                                }
                            }
                            ReloadKind::Server => {
                                println!(
                                    "[ConfigReload] 检测到 server.toml 变更，正在重载服务端配置"
                                );

                                let result = (|| -> Result<()> {
                                    let path = server_path
                                        .context("未配置 server.toml 路径，无法热重载")?;
                                    current_connections =
                                        OpcuaConnections::load(path, OpcuaRole::Server)?;
                                    Ok(())
                                })();

                                if let Err(err) = result {
                                    eprintln!(
                                        "[ConfigReload] 拒绝 server.toml 变更: {err:#}；继续使用旧配置"
                                    );
                                    pending_reload = None;
                                }
                            }
                        }

                        // 给旧端口的关闭留出时间，避免重建时端口仍被占用。
                        thread::sleep(Duration::from_millis(200));
                    }
                    Err(err) if !was_started => return Err(err),
                    Err(err) => {
                        eprintln!("[CertReload] Server 运行失败: {err:#}");
                        let failed =
                            Baseline::current(&current_connections, points_path, server_path);
                        wait_for_file_change_or_shutdown(
                            &current_connections,
                            points_path,
                            server_path,
                            &failed,
                            &shutdown,
                        );
                    }
                }
            }

            Ok(())
        })();

        // 无论正常结束还是失败，都先停下模拟线程。
        shutdown.store(true, Ordering::Relaxed);
        simulation_thread.join().expect("Simulation 线程异常");
        result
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
