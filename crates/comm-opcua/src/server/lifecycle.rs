//! 生命周期：多实例共享点位存储、按代运行、文件变更后重建。
//!
//! 每一代 `Server` 由 [`build_runtimes`](super::builder::build_runtimes) 装配；
//! 诊断线程用 `thread::scope` 借用本代句柄，配置变更或停止信号到达时整代退出。

use crate::data_source::WriteStats;
use anyhow::{Context, Result};
use comm_config::{OpcuaConnections, OpcuaRole, PointsConfig, load_points, validate_points};
use comm_core::{PointStore, PointValue};
use open62541::ua;
use std::{
    path::Path,
    sync::{
        Arc, RwLock,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

use super::address_space::ServerRuntime;
use super::builder::build_runtimes;
use super::diagnostics::write_u64;
use super::events::{EventConfigSlot, EventMonitorConfig, EventTarget, monitor_events};
use super::history::{HistorySlot, HistoryStore};
use super::hot_update::{self, IncrementalOutcome, LiveServer, history_point_configs};
use super::node_registry::{
    apply_points_store, convert_point_store_data_types, ensure_compatible_points,
    restore_point_store_values, unregister_removed_points_store,
};
use super::reload::{Baseline, ReloadKind, wait_for_file_change_or_shutdown};
use super::simulation::{
    PointUpdateSink, PointValueSource, PointValueUpdate, SimulationSource, SourceRuntimeContext,
};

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
    points: &'a PointsConfig,
    point_store: &'a PointStore,
    write_back: Option<&'a comm_core::WriteBackQueue>,
    /// 增量热更新需要更新的共享状态：点位配置、历史槽、代次计数与历史基准目录。
    points_config: &'a RwLock<PointsConfig>,
    history_slot: &'a HistorySlot,
    points_generation: &'a Arc<AtomicU64>,
    history_base: &'a Path,
}

/// 运行一代 Server 实例，直到收到停止信号或配置文件发生变化。
fn run_generation(
    runtimes: Vec<ServerRuntime>,
    context: &ServerContext<'_>,
    baseline: Baseline,
) -> Result<GenerationEnd> {
    let running = AtomicBool::new(true);
    let failed = AtomicBool::new(false);

    thread::scope(|scope| -> Result<GenerationEnd> {
        let mut stats_handles = Vec::new();
        let mut runner_handles = Vec::new();

        // 事件监控线程与 Server 同代；规则与事件源映射可通过共享槽在线替换。
        let event_source_slots = runtimes
            .iter()
            .map(|runtime| Arc::new(RwLock::new(runtime.event_sources.clone())))
            .collect::<Vec<_>>();
        let event_type_slots = runtimes
            .iter()
            .map(|runtime| Arc::new(RwLock::new(runtime.event_types.clone())))
            .collect::<Vec<_>>();
        let event_targets: Vec<EventTarget> = runtimes
            .iter()
            .zip(event_source_slots.iter().zip(&event_type_slots))
            .map(|(runtime, (sources, event_types))| EventTarget {
                server: runtime.server.clone(),
                sources: Arc::clone(sources),
                event_types: Arc::clone(event_types),
            })
            .collect();
        let event_config: EventConfigSlot = Arc::new(RwLock::new(EventMonitorConfig {
            rules: context.points.events.clone(),
            event_type_defs: context.points.event_types.clone(),
            source_names: context
                .points
                .objects
                .iter()
                .map(|object| (object.id.clone(), object.display_name.clone()))
                .collect(),
            version: 0,
        }));
        let event_running = Arc::new(AtomicBool::new(true));
        let event_history = runtimes
            .first()
            .map(|runtime| Arc::clone(&runtime._history));
        let store = context.point_store.clone();
        let event_stats = Arc::clone(context.write_stats);
        let running_for_events = Arc::clone(&event_running);
        let monitor_config = Arc::clone(&event_config);
        let event_monitor = scope.spawn(move || {
            monitor_events(
                &event_targets,
                &monitor_config,
                &store,
                event_history.as_ref(),
                &event_stats,
                &running_for_events,
            );
        });

        // 主线程保留各实例句柄，用于运行中增量热更新（不重建 Server）。
        let mut live_servers = runtimes
            .iter()
            .zip(event_source_slots.into_iter().zip(event_type_slots))
            .map(|(runtime, (event_sources, event_types))| LiveServer {
                server: runtime.server.clone(),
                layout: runtime.layout.clone(),
                authorization: runtime.authorization.clone(),
                point_count: runtime.diagnostics.point_count.clone(),
                event_sources,
                event_types,
            })
            .collect::<Vec<_>>();

        for runtime in runtimes {
            let ServerRuntime {
                runner,
                server,
                diagnostics,
                authorization,
                event_sources: _,
                event_types: _,
                _history: _,
                layout: _,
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
                            comm_core::log_err!("[Diagnostics] 写入会话数失败: {err:#}");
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
                    write_u64(
                        &stats_server,
                        &diagnostics.method_calls,
                        stats_write_stats.method_accepted.load(Ordering::Relaxed),
                    );
                    write_u64(
                        &stats_server,
                        &diagnostics.method_rejects,
                        stats_write_stats.method_rejected.load(Ordering::Relaxed),
                    );
                    write_u64(
                        &stats_server,
                        &diagnostics.event_triggers,
                        stats_write_stats.event_triggers.load(Ordering::Relaxed),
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

        // 主线程轮询停止标志与文件指纹；points.toml 变化先尝试增量应用（会话与订阅
        // 保持），配置无效或类型约束不兼容时直接拒绝本次变更并继续当前代；仅在增量
        // 应用过程出现预期外失败时才结束本代 Server 回退整代重建。其余变更直接重建。
        let mut current_points = context.points.clone();
        let mut baseline = baseline;
        let mut end = GenerationEnd::Shutdown;
        while !context.shutdown.load(Ordering::Relaxed) && !failed.load(Ordering::Relaxed) {
            if let Some(kind) = baseline.changed(
                context.connections,
                context.points_path,
                context.server_path,
            ) {
                if kind == ReloadKind::Points
                    && let Some(points_path) = context.points_path
                {
                    match hot_update::try_apply_points_reload(
                        points_path,
                        context.history_base,
                        &current_points,
                        context.points_config,
                        context.history_slot,
                        context.points_generation,
                        context.point_store,
                        context.write_stats,
                        context.write_back,
                        &mut live_servers,
                        &event_config,
                    ) {
                        IncrementalOutcome::Applied(next) => {
                            current_points = *next;
                            baseline = Baseline::current(
                                context.connections,
                                context.points_path,
                                context.server_path,
                            );
                            continue;
                        }
                        IncrementalOutcome::Rejected(reason) => {
                            comm_core::log_err!(
                                "[ConfigReload] 拒绝 points.toml 变更: {reason}；继续使用旧配置"
                            );
                            baseline = Baseline::current(
                                context.connections,
                                context.points_path,
                                context.server_path,
                            );
                            continue;
                        }
                        IncrementalOutcome::Failed(error) => {
                            comm_core::log_err!(
                                "[ConfigReload] 增量应用失败，回退整代重建: {error:#}"
                            );
                        }
                    }
                }
                end = GenerationEnd::Reload(kind);
                break;
            }
            thread::sleep(Duration::from_millis(200));
        }
        running.store(false, Ordering::Relaxed);
        event_running.store(false, Ordering::Relaxed);

        event_monitor.join().expect("Event 线程异常");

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

/// 数据源日志里的值格式化；Double 保持三位小数，其他类型用调试格式。
fn format_value(value: &PointValue) -> String {
    match value {
        PointValue::Double(value) => format!("{value:.3}"),
        other => format!("{other:?}"),
    }
}

pub fn run_server(
    connections: &OpcuaConnections,
    points: &PointsConfig,
    points_path: Option<&Path>,
    server_path: Option<&Path>,
) -> Result<()> {
    run_server_with_source(
        connections,
        points,
        points_path,
        server_path,
        Box::new(SimulationSource::default()),
    )
}

/// 与 [`run_server`] 相同，但允许注入自定义点位数据源。
///
/// 正式采集程序实现 [`PointValueSource`] 后从这里传入，即可复用 Server 生命周期、
/// 地址空间、订阅与诊断；数据源只负责产生点位值，不直接操作 UA Server。
/// 等待任一终止信号：Unix 上监听 Ctrl-C / SIGTERM / SIGHUP，其他平台只监听 Ctrl-C。
///
/// 返回信号名仅用于日志；注册失败时退化为只等 Ctrl-C。
#[cfg(unix)]
async fn wait_for_shutdown_signal() -> Option<&'static str> {
    use tokio::signal::unix::{SignalKind, signal};

    let (Ok(mut terminate), Ok(mut hangup)) = (
        signal(SignalKind::terminate()),
        signal(SignalKind::hangup()),
    ) else {
        comm_core::log_err!("[Shutdown] 注册 SIGTERM/SIGHUP 失败，仅监听 Ctrl-C");
        return tokio::signal::ctrl_c().await.ok().map(|()| "Ctrl-C");
    };

    tokio::select! {
        result = tokio::signal::ctrl_c() => result.ok().map(|()| "Ctrl-C"),
        _ = terminate.recv() => Some("SIGTERM"),
        _ = hangup.recv() => Some("SIGHUP"),
    }
}

#[cfg(not(unix))]
async fn wait_for_shutdown_signal() -> Option<&'static str> {
    tokio::signal::ctrl_c().await.ok().map(|()| "Ctrl-C")
}

/// 父进程消失后主动收尾，避免变成占着端口的孤儿。
///
/// 只在 Unix 上做：以启动时的 `getppid()` 为基线，之后变成 1 或换成别的 PID
/// 都说明原父进程已退出。启动时父进程本来就是 1（systemd / init 托管）则跳过。
#[cfg(unix)]
fn spawn_orphan_watchdog(shutdown: Arc<AtomicBool>) {
    // Safety: getppid 是只读系统调用，无内存副作用。
    let initial_parent = unsafe { libc::getppid() };
    if initial_parent <= 1 {
        return;
    }

    thread::spawn(move || {
        loop {
            if shutdown.load(Ordering::Relaxed) {
                return;
            }
            // Safety: 同上，仅读取当前父进程 PID。
            let current = unsafe { libc::getppid() };
            if current != initial_parent || current <= 1 {
                comm_core::log_err!("[Shutdown] 父进程 {initial_parent} 已退出，Server 主动收尾");
                shutdown.store(true, Ordering::Relaxed);
                return;
            }
            thread::sleep(Duration::from_secs(1));
        }
    });
}

/// 非 Unix 平台没有 getppid 语义，交给父进程的 SIGTERM/SIGKILL。
#[cfg(not(unix))]
fn spawn_orphan_watchdog(_shutdown: Arc<AtomicBool>) {}

pub fn run_server_with_source(
    connections: &OpcuaConnections,
    points: &PointsConfig,
    points_path: Option<&Path>,
    server_path: Option<&Path>,
    source: Box<dyn PointValueSource + Send>,
) -> Result<()> {
    // 1. 初始化统一点位存储：所有 Server 实例共享，任一实例写入对其他实例可见。
    let point_store = PointStore::new(1024);
    let write_stats = Arc::new(WriteStats::default());
    let simulation_updates = Arc::new(AtomicU64::new(0));
    apply_points_store(&point_store, points)?;

    // 点位配置由数据源线程与重载流程共享；generation 用于重载后让数据源重置计时。
    let points_config: Arc<RwLock<PointsConfig>> = Arc::new(RwLock::new((*points).clone()));
    let points_generation = Arc::new(AtomicU64::new(0));

    // 2. 终止信号由 tokio 监听：所有 Server 都改由取消标志驱动，便于进程内重启。
    //    除了 Ctrl-C（SIGINT），还要接管 SIGTERM 与 SIGHUP——TUI 退出时先发 SIGTERM，
    //    终端被直接关掉走 SIGHUP；不处理这两个信号的话进程会变成孤儿继续占端口。
    let shutdown = Arc::new(AtomicBool::new(false));
    let signal_shutdown = Arc::clone(&shutdown);

    thread::spawn(move || {
        let Ok(runtime) = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
        else {
            comm_core::log_err!("[Shutdown] 无法创建信号监听运行时");
            return;
        };

        runtime.block_on(async move {
            match wait_for_shutdown_signal().await {
                Some(name) => {
                    comm_core::log_err!("[Shutdown] 收到 {name}，正在停止 Server");
                    signal_shutdown.store(true, Ordering::Relaxed);
                }
                None => comm_core::log_err!("[Shutdown] 未能注册任何终止信号，仅能用 kill 强杀"),
            }
        });
    });

    // 2.1 孤儿兜底：TUI 被强杀 / 崩溃时不会走 Drop，server 会留在 PPID=1 继续占端口。
    //     看门狗每秒核对父进程，一旦发现父没了就自己收尾，不依赖父进程的礼貌。
    spawn_orphan_watchdog(Arc::clone(&shutdown));

    let uptime_start = Instant::now();
    let history_base = points_path
        .and_then(Path::parent)
        .filter(|path| !path.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let history = Arc::new(HistoryStore::from_config(
        &points.history,
        history_point_configs(points),
        history_base,
    )?);
    let history_slot = Arc::new(RwLock::new(history));

    thread::scope(|scope| -> Result<()> {
        // 3.1 数据源线程：自己控制节奏，通过 sink 推送到 PointStore。
        // 生命周期不再轮询；模拟器按 interval_ms 推送，正式采集实现同一接缝。
        let source_name = source.name().to_owned();
        let sink_store = point_store.clone();
        let sink_counter = Arc::clone(&simulation_updates);
        let sink_shutdown = Arc::clone(&shutdown);
        let sink_history = Arc::clone(&history_slot);
        let mut sink = PointUpdateSink::new(move |update: PointValueUpdate| {
            if sink_shutdown.load(Ordering::Relaxed) {
                return false;
            }
            // 采集侧读失败时用 Bad 推同一点位：值可能没变，但质量必须体现出来。
            let quality = update.quality;
            match sink_store.update_with_quality_at(
                &update.point_id,
                update.value,
                quality,
                update.source_time,
            ) {
                Ok(state) => {
                    let history = sink_history
                        .read()
                        .unwrap_or_else(|err| err.into_inner())
                        .clone();
                    history.record(&update.point_id, &state);
                    sink_counter.fetch_add(1, Ordering::Relaxed);
                    comm_core::log_out!(
                        "[Source:{source_name}] {} = {}, quality={:?}, revision={}",
                        update.point_id,
                        format_value(&state.value),
                        state.quality,
                        state.revision
                    );
                }
                Err(error) => {
                    comm_core::log_err!(
                        "[Source:{source_name}] {} 更新失败: {error}",
                        update.point_id
                    );
                }
            }
            true
        });

        // 上层写入（UA 客户端）落库后经这条队列交给设备侧数据源下发。
        // 只在这里创建一次：Server 与数据源共享同一个队列，热重载不会打断。
        let write_back = comm_core::WriteBackQueue::new();
        let source_context = SourceRuntimeContext::new(
            Arc::clone(&points_config),
            Arc::clone(&points_generation),
            Arc::clone(&shutdown),
            point_store.clone(),
        )
        .with_write_back(write_back.clone());
        let mut source = source;
        let source_thread = scope.spawn(move || {
            source.run(&source_context, &mut sink);
        });

        // 3.2 逐代运行：配置文件变化时重建全部 Server；
        // PointStore、数据源线程与诊断计数跨代保留。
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
                    &history_slot,
                    Some(&write_back),
                ) {
                    Ok(runtimes) => runtimes,
                    Err(err) if !started => return Err(err),
                    Err(err) => {
                        comm_core::log_err!("[ConfigReload] 重新创建 Server 失败: {err:#}");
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
                        comm_core::log_out!("[CertReload] Server 已重新加载安全配置并重启");
                    }
                    Some(ReloadKind::Points) => {
                        comm_core::log_out!("[ConfigReload] 点位配置已重载，Server 已重启");
                    }
                    Some(ReloadKind::Server) => {
                        comm_core::log_out!("[ConfigReload] server.toml 已重载，Server 已重启");
                    }
                    None => {}
                }

                // mDNS 注册：活到本代 Server 结束；失败只打日志（多播可能被拦）。
                let _mdns_registrations = crate::mdns::register_servers(&current_connections);
                // LDS 周期注册：活到本代 Server 结束（Drop 时向 LDS 注销）。
                let _lds_registrations = crate::lds::register_servers(&current_connections);

                let was_started = started;
                let context = ServerContext {
                    connections: &current_connections,
                    shutdown: &shutdown,
                    points_path,
                    server_path,
                    uptime_start,
                    write_stats: &write_stats,
                    simulation_updates: &simulation_updates,
                    points: &current_points,
                    point_store: &point_store,
                    write_back: Some(&write_back),
                    points_config: points_config.as_ref(),
                    history_slot: &history_slot,
                    points_generation: &points_generation,
                    history_base,
                };

                match run_generation(runtimes, &context, baseline) {
                    Ok(GenerationEnd::Shutdown) => break,
                    Ok(GenerationEnd::Reload(kind)) => {
                        started = true;
                        pending_reload = Some(kind);

                        match kind {
                            ReloadKind::Security => {
                                comm_core::log_out!(
                                    "[CertReload] 检测到服务端安全文件变更，正在重启 Server"
                                );
                            }
                            ReloadKind::Points => {
                                comm_core::log_out!(
                                    "[ConfigReload] 检测到 points.toml 变更，正在重载点位配置"
                                );

                                let mut converted_values = Vec::new();
                                let result = (|| -> Result<()> {
                                    let path = points_path
                                        .context("未配置 points.toml 路径，无法热重载")?;
                                    let next = load_points(path)?;
                                    validate_points(&next)?;
                                    ensure_compatible_points(&current_points, &next)?;
                                    let next_history = Arc::new(HistoryStore::from_config(
                                        &next.history,
                                        history_point_configs(&next),
                                        history_base,
                                    )?);
                                    {
                                        let current_history = history_slot
                                            .read()
                                            .unwrap_or_else(|err| err.into_inner())
                                            .clone();
                                        next_history.merge_from(&current_history);
                                    }
                                    converted_values = convert_point_store_data_types(
                                        &current_points,
                                        &next,
                                        &point_store,
                                    )?;
                                    apply_points_store(&point_store, &next)?;
                                    unregister_removed_points_store(
                                        &point_store,
                                        &current_points,
                                        &next,
                                    )?;

                                    let mut config = points_config
                                        .write()
                                        .unwrap_or_else(|err| err.into_inner());
                                    *config = next;
                                    *history_slot.write().unwrap_or_else(|err| err.into_inner()) =
                                        next_history;
                                    points_generation.fetch_add(1, Ordering::Relaxed);

                                    Ok(())
                                })();

                                if let Err(err) = result {
                                    restore_point_store_values(&point_store, &converted_values);
                                    comm_core::log_err!(
                                        "[ConfigReload] 拒绝 points.toml 变更: {err:#}；继续使用旧配置"
                                    );
                                    pending_reload = None;
                                }
                            }
                            ReloadKind::Server => {
                                comm_core::log_out!(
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
                                    comm_core::log_err!(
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
                        comm_core::log_err!("[CertReload] Server 运行失败: {err:#}");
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

        // 无论正常结束还是失败，都先停下数据源线程。
        shutdown.store(true, Ordering::Relaxed);
        source_thread.join().expect("数据源线程异常");
        result
    })
}
