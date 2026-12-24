//! Client TUI 多 Server Workspace。
//!
//! 每个 Server 有独立的会话状态和输入队列，后台会话继续连接/订阅；
//! 主循环只渲染当前选中的 Server，避免多终端互相覆盖。

use crate::security_panel::ClientSecurityPanel;
use anyhow::Result;
use comm_config::{
    ClientProject, ProjectBrowseMode, ProjectConnection, ProjectDevice, ProjectDeviceSource,
    ProjectWatchSelection, ProjectWatchView, load_client_project, save_client_project,
};
use comm_opcua::{
    DiscoveryConfig, DiscoveryScanConfig,
    client::{EventOptions, SubscriptionOptions},
    lds::LdsConfig,
    mdns::MdnsConfig,
    reliability::ReliabilitySettings,
    security::SecuritySettings,
};
use comm_tui::{
    input::spawn_keyboard,
    runtime::{SessionUi, run},
    state::{App, BrowseMode, BrowseRoot, Device, DeviceSource, PointGroup, parse_browse_root},
    terminal::TerminalGuard,
    view,
};
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use std::{
    path::{Path, PathBuf},
    time::{Duration, Instant},
};
use tokio::sync::mpsc;

/// 一个 Client 会话的静态配置。
#[derive(Clone)]
pub struct ClientSpec {
    pub id: String,
    pub endpoint: String,
    pub application_uri: String,
    pub namespace_uris: Vec<String>,
    pub namespace_aliases: std::collections::HashMap<String, String>,
    pub role: String,
    pub subscription: SubscriptionOptions,
    pub event_options: EventOptions,
    pub reliability: ReliabilitySettings,
    pub security: SecuritySettings,
    pub discovery: Option<DiscoveryConfig>,
    pub scan: Option<DiscoveryScanConfig>,
    pub mdns: Option<MdnsConfig>,
    pub lds: Option<LdsConfig>,
}

struct Tab {
    /// 进程内会话 ID；标签增删后快照仍能找回自己的会话。
    session: u64,
    id: String,
    endpoint: String,
    role: String,
    /// 关闭标签时放回待启动列表，供 `N` 再次启动。
    spec: ClientSpec,
    app: App,
    keys: mpsc::UnboundedSender<KeyEvent>,
}

struct Snapshot {
    session: u64,
    app: App,
}

/// 后台快照的最小间隔：每个 Server 标签每秒最多回传 4 份 App 快照。
///
/// 会话循环每转一圈画一帧，多 Server 时每帧都要克隆整份 App（点位值、Browse 树、事件队列）；
/// 不限速的话，点位越多、标签越多，克隆与主循环重绘的开销按乘积增长。
/// 标签行依赖的连接状态一变化就立即发送，不受间隔限制。
const SNAPSHOT_MIN_INTERVAL: Duration = Duration::from_millis(250);

/// 快照通道容量：主循环重绘或处理按键时到达的快照只留最新几份，其余丢弃。
/// 用有界通道而不是无界队列，卡顿再久也不会攒出与运行时长成正比的内存。
const SNAPSHOT_QUEUE: usize = 8;

/// 后台会话的绘制出口：不发终端，只把最新 App 快照送回 Workspace。
struct SnapshotUi {
    session: u64,
    tx: mpsc::Sender<Snapshot>,
    /// 上一次发送快照的时刻；间隔内的帧直接丢弃，由后续帧补上。
    last_sent: Option<Instant>,
    /// 上一次发送时的连接状态；变化时不节流，保证标签行的 ●/◐/○ 及时刷新。
    last_status: Option<(bool, String)>,
}

impl SessionUi for SnapshotUi {
    fn draw(&mut self, app: &App, _endpoint: &str, _role: &str) -> Result<()> {
        let status = (app.connected, app.status.clone());
        let status_changed = self.last_status.as_ref() != Some(&status);
        if !status_changed
            && self
                .last_sent
                .is_some_and(|last| last.elapsed() < SNAPSHOT_MIN_INTERVAL)
        {
            return Ok(());
        }
        self.last_sent = Some(Instant::now());
        self.last_status = Some(status);
        // 通道满说明主循环还没来得及消费；丢掉这一帧，下一帧（≤250ms 后）会带最新状态。
        let _ = self.tx.try_send(Snapshot {
            session: self.session,
            app: app.clone(),
        });
        Ok(())
    }
}

fn tab_line(tabs: &[Tab], active: usize) -> String {
    let mut line = String::new();
    for (index, tab) in tabs.iter().enumerate() {
        let marker = if tab.app.connected {
            "●"
        } else if tab.app.status.starts_with("Reconnecting")
            || tab.app.status.starts_with("Connecting")
        {
            "◐"
        } else {
            "○"
        };
        let sub = tab
            .app
            .subscription
            .map(|snapshot| format!(" {}/{}", snapshot.monitored_items, tab.app.values.len()))
            .unwrap_or_default();
        line.push_str(&format!(
            "{}[{}] {marker} {}{sub}  ",
            if index == active { ">" } else { " " },
            index + 1,
            tab.id
        ));
    }
    line
}

fn draw_active(
    terminal: &mut TerminalGuard,
    tabs: &mut [Tab],
    active: usize,
    status: Option<&str>,
    panel: Option<&ClientSecurityPanel>,
) -> Result<()> {
    let mut line = tab_line(tabs, active);
    if let Some(status) = status {
        line.push_str(&format!("  |  {status}"));
    }
    let Some(tab) = tabs.get_mut(active) else {
        let mut app = App::new();
        app.tabs_line = Some(line);
        app.status = "No active server; N add / q quit".into();
        return terminal.draw(|frame| view::draw(frame, &app, "", ""));
    };
    tab.app.tabs_line = Some(line);
    terminal.draw(|frame| {
        view::draw(frame, &tab.app, &tab.endpoint, &tab.role);
        if let Some(panel) = panel {
            panel.draw(frame);
        }
    })
}

fn mode_for_root(root: &BrowseRoot) -> BrowseMode {
    match root {
        BrowseRoot::Standard(87) | BrowseRoot::Local(_) => BrowseMode::Views,
        _ => BrowseMode::Objects,
    }
}

/// 把项目文件中的连接状态合并到新建的 App；命令行 `--root` 优先级最高。
fn apply_project_connection(
    app: &mut App,
    saved: Option<&ProjectConnection>,
    cli_root: Option<&BrowseRoot>,
) {
    if let Some(root) = cli_root {
        app.browse_mode = mode_for_root(root);
        app.browse_root = root.clone();
    } else if let Some(saved) = saved {
        if let Ok(root) = parse_browse_root(&saved.browse_root) {
            app.browse_root = root;
        }
        app.browse_mode = match saved.browse_mode {
            ProjectBrowseMode::Objects => BrowseMode::Objects,
            ProjectBrowseMode::Views => BrowseMode::Views,
            ProjectBrowseMode::Watch => BrowseMode::Watch,
        };
    }

    let Some(saved) = saved else {
        return;
    };
    // 已保存的服务器先回到发现面板：用户不必每次启动都重扫。
    // 来源保留，后续 `d` / `m` / `l` 只替换同源条目，不会清掉手动添加的设备。
    app.devices = saved
        .devices
        .iter()
        .map(|device| Device {
            group: device.group.clone(),
            endpoint: device.endpoint.clone(),
            detail: device.detail.clone(),
            source: match device.source {
                ProjectDeviceSource::Scan => DeviceSource::Scan,
                ProjectDeviceSource::Mdns => DeviceSource::Mdns,
                ProjectDeviceSource::Lds => DeviceSource::Lds,
                ProjectDeviceSource::Manual => DeviceSource::Manual,
            },
        })
        .collect();
    app.groups = saved
        .views
        .iter()
        .map(|view| PointGroup {
            name: view.name.clone(),
            enabled: view.enabled,
            points: view.points.iter().cloned().collect(),
        })
        .collect();
    app.active_group = None;
    app.group_panel = false;
    app.group_selected = 0;
    match saved.watch_selection {
        ProjectWatchSelection::All => {
            app.subscribe_all = true;
            app.watch_empty = false;
        }
        ProjectWatchSelection::Views => {
            app.subscribe_all = false;
            app.watch_empty = false;
        }
        ProjectWatchSelection::Empty => {
            app.subscribe_all = false;
            app.watch_empty = true;
        }
    }
    app.show_scope_view();
}

fn project_connection(tab: &Tab) -> ProjectConnection {
    let selection = if tab.app.watch_empty {
        ProjectWatchSelection::Empty
    } else if tab.app.subscribe_all {
        ProjectWatchSelection::All
    } else {
        ProjectWatchSelection::Views
    };
    ProjectConnection {
        id: tab.id.clone(),
        browse_mode: match tab.app.browse_mode {
            BrowseMode::Objects => ProjectBrowseMode::Objects,
            BrowseMode::Views => ProjectBrowseMode::Views,
            BrowseMode::Watch => ProjectBrowseMode::Watch,
        },
        browse_root: tab.app.browse_root.config_value(),
        watch_selection: selection,
        views: tab
            .app
            .groups
            .iter()
            .map(|view| {
                ProjectWatchView::new(view.name.clone(), view.points.iter().cloned(), view.enabled)
            })
            .collect(),
        devices: tab
            .app
            .devices
            .iter()
            .map(|device| ProjectDevice {
                group: device.group.clone(),
                endpoint: device.endpoint.clone(),
                detail: device.detail.clone(),
                source: match device.source {
                    DeviceSource::Scan => ProjectDeviceSource::Scan,
                    DeviceSource::Mdns => ProjectDeviceSource::Mdns,
                    DeviceSource::Lds => ProjectDeviceSource::Lds,
                    DeviceSource::Manual => ProjectDeviceSource::Manual,
                },
            })
            .collect(),
    }
}

fn project_from_tabs(tabs: &[Tab], active: usize, parked: &[ProjectConnection]) -> ClientProject {
    let mut connections: Vec<ProjectConnection> = tabs.iter().map(project_connection).collect();
    for connection in parked {
        if !connections
            .iter()
            .any(|current| current.id == connection.id)
        {
            connections.push(connection.clone());
        }
    }
    ClientProject {
        version: comm_config::CLIENT_PROJECT_VERSION,
        active_connection: tabs.get(active).map(|tab| tab.id.clone()),
        connections,
    }
}

fn save_workspace(
    path: &Path,
    tabs: &[Tab],
    active: usize,
    parked: &[ProjectConnection],
) -> Result<()> {
    save_client_project(path, &project_from_tabs(tabs, active, parked))
}

/// 每个连接独立的写入队列快照路径：`<project 目录>/write_queue/<安全化连接 id>.json`。
fn write_queue_path(project_path: &Path, connection_id: &str) -> PathBuf {
    let safe_id: String = connection_id
        .chars()
        .map(|character| {
            if character.is_ascii_alphanumeric() || character == '_' || character == '-' {
                character
            } else {
                '_'
            }
        })
        .collect();
    let directory = project_path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    directory
        .join("write_queue")
        .join(format!("write_queue_{safe_id}.json"))
}

/// 启动并运行所有 Client 会话；返回时所有后台任务随 LocalSet 结束。
///
/// `specs` 是启动时立即连接的连接，`standby` 是配置里可用但暂不连接的连接；
/// 运行中按 `N` 从 `standby` 取下一个启动，按 `C` 关闭当前标签并放回 `standby`。
pub async fn run_workspace(
    specs: Vec<ClientSpec>,
    mut standby: Vec<ClientSpec>,
    root: Option<BrowseRoot>,
    project_path: PathBuf,
    client_config_path: PathBuf,
) -> Result<()> {
    anyhow::ensure!(!specs.is_empty(), "没有启用的 OPC UA Client 连接");

    let (project, mut project_status) = match load_client_project(&project_path) {
        Ok(project) => (project, None),
        Err(error) => (None, Some(format!("Project load failed: {error:#}"))),
    };
    let known_ids: Vec<&str> = specs
        .iter()
        .chain(standby.iter())
        .map(|spec| spec.id.as_str())
        .collect();
    let mut parked: Vec<ProjectConnection> = project
        .as_ref()
        .map(|project| {
            project
                .connections
                .iter()
                .filter(|connection| known_ids.iter().any(|id| *id == connection.id))
                .cloned()
                .collect()
        })
        .unwrap_or_default();

    let mut terminal = TerminalGuard::new()?;
    let (snapshot_tx, mut snapshots) = mpsc::channel::<Snapshot>(SNAPSHOT_QUEUE);
    let (key_tx, mut keys) = mpsc::unbounded_channel();
    // 服务端证书通过 GetEndpoints 异步读取，结果回填到证书页的状态行。
    let (fetch_tx, mut fetch_rx) = mpsc::unbounded_channel::<Result<Vec<u8>, String>>();
    spawn_keyboard(key_tx);

    let mut tabs = Vec::with_capacity(specs.len() + standby.len());
    let mut next_session = 0_u64;
    for spec in specs {
        next_session += 1;
        let saved = project
            .as_ref()
            .and_then(|project| project.connection(&spec.id));
        let tab = start_session(
            spec,
            saved,
            root.as_ref(),
            next_session,
            &snapshot_tx,
            &project_path,
        );
        tabs.push(tab);
    }

    let mut active = project
        .as_ref()
        .and_then(|project| project.active_connection.as_deref())
        .and_then(|id| tabs.iter().position(|tab| tab.id == id))
        .unwrap_or(0);
    let mut dirty = true;
    let mut panel: Option<ClientSecurityPanel> = None;
    loop {
        if dirty {
            draw_active(
                &mut terminal,
                &mut tabs,
                active,
                project_status.as_deref(),
                panel.as_ref(),
            )?;
            dirty = false;
        }

        tokio::select! {
            Some(snapshot) = snapshots.recv() => {
                // 把排队中的快照一次取完：每个标签只留下最新一份，主循环只重绘一帧。
                let mut latest = vec![snapshot];
                while let Ok(snapshot) = snapshots.try_recv() {
                    latest.push(snapshot);
                }
                for snapshot in latest {
                    if let Some(tab) = tabs.iter_mut().find(|tab| tab.session == snapshot.session) {
                        tab.app = snapshot.app;
                        dirty = true;
                    }
                }
            }
            Some(result) = fetch_rx.recv() => {
                if let Some(panel) = panel.as_mut() {
                    panel.set_server_certificate(result);
                }
                dirty = true;
            }
            Some(key) = keys.recv() => {
                // Ctrl-C 是工作区级出口：不区分是否在输入，先保存项目再整体退出。
                // 若交给会话处理，只会结束当前标签、留下一个 Stopped 的标签继续占屏幕。
                if key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('c') {
                    let _ = save_workspace(&project_path, &tabs, active, &parked);
                    break;
                }
                // 证书页是当前标签的一层叠加：打开时独占按键，关闭后按 K 再开。
                let mut fetch_certificate = false;
                let mut consumed_by_panel = false;
                if let Some(existing) = panel.as_mut()
                    && existing.handle_key(key)
                {
                    // 证书页可能改了路径/信任目录；同步到标签配置，关闭/重启标签时使用新值。
                    if let Some(tab) = tabs.get_mut(active) {
                        tab.spec.security = existing.security().clone();
                    }
                    fetch_certificate = existing.take_fetch_request();
                    consumed_by_panel = true;
                }
                if consumed_by_panel {
                    if fetch_certificate
                        && let Some(endpoint) = tabs.get(active).map(|tab| tab.endpoint.clone())
                    {
                        let tx = fetch_tx.clone();
                        tokio::spawn(async move {
                            let result = comm_opcua::client::fetch_server_certificate(
                                &endpoint,
                                Duration::from_secs(5),
                            )
                            .await
                            .map_err(|error| format!("{error:#}"));
                            let _ = tx.send(result);
                        });
                    }
                    dirty = true;
                    continue;
                }
                if key.code == KeyCode::Char('K')
                    && tabs.get(active).is_some_and(|tab| {
                        tab.app.input.is_none() && !tab.app.subscription_panel.open
                    })
                    && let Some(tab) = tabs.get(active)
                {
                    panel = Some(ClientSecurityPanel::new(
                        &client_config_path,
                        &tab.id,
                        &tab.endpoint,
                        &tab.spec.application_uri,
                        &tab.spec.security,
                    ));
                    dirty = true;
                    continue;
                }
                let global = tabs
                    .get(active)
                    .is_none_or(|tab| tab.app.input.is_none() && !tab.app.subscription_panel.open);
                if global {
                    match key.code {
                        KeyCode::Char('[') => {
                            active = active.saturating_sub(1);
                            panel = None;
                            dirty = true;
                            continue;
                        }
                        KeyCode::Char(']') => {
                            active = (active + 1).min(tabs.len().saturating_sub(1));
                            panel = None;
                            dirty = true;
                            continue;
                        }
                        KeyCode::Char('N') => {
                            if standby.is_empty() {
                                project_status = Some("No configured server available to add".into());
                                dirty = true;
                                continue;
                            }
                            let spec = standby.remove(0);
                            let id = spec.id.clone();
                            let saved = parked
                                .iter()
                                .find(|connection| connection.id == id)
                                .cloned()
                                .or_else(|| {
                                    project
                                        .as_ref()
                                        .and_then(|project| project.connection(&id))
                                        .cloned()
                                });
                            next_session += 1;
                            let tab = start_session(
                                spec,
                                saved.as_ref(),
                                root.as_ref(),
                                next_session,
                                &snapshot_tx,
                                &project_path,
                            );
                            parked.retain(|connection| connection.id != id);
                            tabs.push(tab);
                            active = tabs.len() - 1;
                            panel = None;
                            project_status = Some(format!("Server added: {id}"));
                            dirty = true;
                            continue;
                        }
                        KeyCode::Char('C') => {
                            if tabs.is_empty() {
                                project_status = Some("No active server to close".into());
                                dirty = true;
                                continue;
                            }
                            let tab = tabs.remove(active);
                            let id = tab.id.clone();
                            let _ = tab.keys.send(KeyEvent::new(
                                KeyCode::Char('c'),
                                KeyModifiers::CONTROL,
                            ));
                            parked.push(project_connection(&tab));
                            standby.push(tab.spec);
                            active = active.min(tabs.len().saturating_sub(1));
                            panel = None;
                            project_status = Some(format!("Server closed: {id}"));
                            dirty = true;
                            continue;
                        }
                        KeyCode::Char('S') => {
                            match save_workspace(&project_path, &tabs, active, &parked) {
                                Ok(()) => {
                                    project_status = Some(format!(
                                        "Project saved: {}",
                                        project_path.display()
                                    ));
                                }
                                Err(error) => {
                                    project_status = Some(format!("Project save failed: {error:#}"));
                                }
                            }
                            dirty = true;
                            continue;
                        }
                        KeyCode::Char('q') => {
                            // 未处于输入模式时 q 退出整个 Workspace；退出前保存当前项目。
                            let _ = save_workspace(&project_path, &tabs, active, &parked);
                            // 输入字符 q 仍交给当前会话。
                            for tab in &tabs {
                                let _ = tab.keys.send(KeyEvent::new(KeyCode::Char('q'), KeyModifiers::NONE));
                            }
                            break;
                        }
                        _ => {}
                    }
                }
                if let Some(tab) = tabs.get(active) {
                    let _ = tab.keys.send(key);
                }
            }
            else => break,
        }
    }

    // 让工作线程看到通道关闭/退出键后自行清理；不在这里无限等待断开。
    tokio::time::sleep(Duration::from_millis(50)).await;
    Ok(())
}

fn start_session(
    spec: ClientSpec,
    saved: Option<&ProjectConnection>,
    root: Option<&BrowseRoot>,
    session: u64,
    snapshot_tx: &mpsc::Sender<Snapshot>,
    project_path: &Path,
) -> Tab {
    let (tab_key_tx, mut tab_key_rx) = mpsc::unbounded_channel();
    let mut app = App::new();
    apply_project_connection(&mut app, saved, root);
    app.write_queue_path = Some(write_queue_path(project_path, &spec.id));
    app.load_write_queue();
    let tab = Tab {
        session,
        id: spec.id.clone(),
        endpoint: spec.endpoint.clone(),
        role: spec.role.clone(),
        spec: spec.clone(),
        app: app.clone(),
        keys: tab_key_tx,
    };

    let snapshot_tx = snapshot_tx.clone();
    tokio::task::spawn_local(async move {
        let mut ui = SnapshotUi {
            session,
            tx: snapshot_tx.clone(),
            last_sent: None,
            last_status: None,
        };
        let result = run(
            &spec.endpoint,
            &spec.namespace_uris,
            &spec.namespace_aliases,
            &spec.role,
            &mut app,
            &mut tab_key_rx,
            &mut ui,
            spec.subscription,
            spec.event_options,
            spec.reliability,
            None,
            spec.security,
            spec.discovery,
            spec.scan,
            spec.mdns,
            spec.lds,
        )
        .await;

        // run 正常退出时也补一张最终快照，让标签显示 Stopped 而不是一直 Connecting。
        app.quit = true;
        app.status = match result {
            Ok(()) => "Stopped".into(),
            Err(error) => format!("Stopped: {error:#}"),
        };
        // 最终快照用 await 发：主循环还在消费，容量满也只是等它腾出一格，
        // 保证标签一定落到 Stopped，而不是停在最后一张 Running 快照。
        let _ = snapshot_tx.send(Snapshot { session, app }).await;
    });

    tab
}

#[cfg(test)]
mod tests {
    use super::{
        SNAPSHOT_MIN_INTERVAL, SNAPSHOT_QUEUE, SnapshotUi, Tab, apply_project_connection,
        project_connection, project_from_tabs, save_workspace, tab_line, write_queue_path,
    };
    use comm_config::{
        ProjectBrowseMode, ProjectDeviceSource, ProjectWatchSelection, load_client_project,
    };
    use comm_tui::runtime::SessionUi;
    use comm_tui::state::{App, BrowseMode, BrowseRoot, Device, DeviceSource};
    use std::time::Instant;
    use tokio::sync::mpsc;

    fn tab(id: &str, connected: bool) -> Tab {
        let mut app = App::new();
        app.connected = connected;
        app.status = if connected { "Connected" } else { "Stopped" }.into();
        let (keys, _rx) = mpsc::unbounded_channel();
        Tab {
            session: 1,
            id: id.into(),
            endpoint: format!("opc.tcp://127.0.0.1/{id}"),
            role: format!("client {id}"),
            spec: super::ClientSpec {
                id: id.into(),
                endpoint: format!("opc.tcp://127.0.0.1/{id}"),
                application_uri: "urn:test:client".into(),
                namespace_uris: vec!["urn:test".into()],
                namespace_aliases: Default::default(),
                role: format!("client {id}"),
                subscription: comm_opcua::client::SubscriptionOptions::default(),
                event_options: comm_opcua::client::EventOptions::default(),
                reliability: comm_opcua::reliability::ReliabilitySettings::default(),
                security: comm_opcua::security::SecuritySettings::default(),
                discovery: None,
                scan: None,
                mdns: None,
                lds: None,
            },
            app,
            keys,
        }
    }

    #[test]
    fn server_tabs_mark_active_and_connection_state() {
        let tabs = vec![tab("plant-a", true), tab("plant-b", false)];
        let line = tab_line(&tabs, 1);
        assert!(line.contains(">[2] ○ plant-b"), "{line}");
        assert!(line.contains(" [1] ● plant-a"), "{line}");
        let empty = tab_line(&[], 0);
        assert!(empty.is_empty());
    }
    fn tab_with_project_state() -> Tab {
        let mut tab = tab("opcua-client-main", true);
        tab.app.browse_mode = BrowseMode::Views;
        tab.app.browse_root = BrowseRoot::Standard(87);
        tab.app.subscribe_all = false;
        tab.app.watch_empty = false;
        let view = tab.app.create_group("drive").unwrap();
        tab.app.groups[view].points.insert("Process.A".into());
        tab.app.groups[view].points.insert("Process.B".into());
        tab
    }

    #[test]
    fn project_captures_per_connection_watch_state() {
        let tabs = vec![tab_with_project_state(), tab("secondary", false)];
        let project = project_from_tabs(&tabs, 0, &[]);
        assert_eq!(
            project.active_connection.as_deref(),
            Some("opcua-client-main")
        );
        assert_eq!(project.connections.len(), 2);
        let main = project.connection("opcua-client-main").unwrap();
        assert_eq!(main.browse_mode, ProjectBrowseMode::Views);
        assert_eq!(main.browse_root, "views");
        assert_eq!(main.watch_selection, ProjectWatchSelection::Views);
        assert_eq!(main.views.len(), 1);
        assert_eq!(main.views[0].name, "drive");
        assert!(main.views[0].enabled);
        assert_eq!(main.views[0].points, vec!["Process.A", "Process.B"]);
    }

    #[test]
    fn project_round_trips_into_new_app() {
        let tabs = vec![tab_with_project_state()];
        let project = project_from_tabs(&tabs, 0, &[]);
        let mut app = App::new();
        apply_project_connection(&mut app, project.connection("opcua-client-main"), None);
        assert_eq!(app.browse_mode, BrowseMode::Views);
        assert_eq!(app.browse_root, BrowseRoot::Standard(87));
        assert!(!app.subscribe_all);
        assert!(!app.watch_empty);
        assert_eq!(app.groups.len(), 1);
        assert_eq!(app.groups[0].name, "drive");
        assert!(app.groups[0].points.contains("Process.A"));
    }

    #[test]
    fn command_line_root_wins_over_project_root() {
        let tabs = vec![tab_with_project_state()];
        let project = project_from_tabs(&tabs, 0, &[]);
        let mut app = App::new();
        apply_project_connection(
            &mut app,
            project.connection("opcua-client-main"),
            Some(&BrowseRoot::Standard(85)),
        );
        assert_eq!(app.browse_mode, BrowseMode::Objects);
        assert_eq!(app.browse_root, BrowseRoot::Standard(85));
        // 项目里的 Watch View 仍然保留。
        assert_eq!(app.groups.len(), 1);
    }

    #[test]
    fn empty_selection_is_restored_with_view_definitions() {
        let mut tab = tab_with_project_state();
        tab.app.clear_watch();
        let project = project_from_tabs(&[tab], 0, &[]);
        let saved = project.connection("opcua-client-main").unwrap();
        assert_eq!(saved.watch_selection, ProjectWatchSelection::Empty);
        assert_eq!(saved.views.len(), 1);

        let mut app = App::new();
        apply_project_connection(&mut app, Some(saved), None);
        assert!(app.watch_empty);
        assert_eq!(app.groups.len(), 1);
    }

    #[test]
    fn closed_connection_state_is_kept_in_project() {
        let tab = tab_with_project_state();
        let parked = vec![project_connection(&tab)];
        let project = project_from_tabs(&[], 0, &parked);
        assert!(project.active_connection.is_none());
        assert_eq!(
            project
                .connection("opcua-client-main")
                .unwrap()
                .watch_selection,
            ProjectWatchSelection::Views
        );
    }

    #[test]
    fn save_workspace_writes_and_reloads_project_file() {
        let tabs = vec![tab_with_project_state()];
        let path =
            std::env::temp_dir().join(format!("opcua-client-project-{}.toml", std::process::id()));
        let _ = std::fs::remove_file(&path);
        save_workspace(&path, &tabs, 0, &[]).unwrap();
        let loaded = load_client_project(&path).unwrap().unwrap();
        assert_eq!(
            loaded.active_connection.as_deref(),
            Some("opcua-client-main")
        );
        assert_eq!(
            loaded
                .connection("opcua-client-main")
                .unwrap()
                .watch_selection,
            ProjectWatchSelection::Views
        );
        let _ = std::fs::remove_file(&path);
    }

    /// 手动基线：10,000 点位时克隆一份 App 的耗时，乘以每标签每秒 4 次即快照开销上限。
    #[test]
    #[ignore = "手动执行：10,000 点位 App 克隆开销基线"]
    fn app_clone_cost_at_ten_thousand_points() {
        let mut app = App::new();
        for index in 0..10_000 {
            app.values.insert(
                format!("Plant.Area.Unit.Line.Point.{index}"),
                comm_tui::state::LiveValue::new(Some("1.25".into()), comm_core::PointQuality::Good),
            );
        }
        const ROUNDS: usize = 100;
        let start = Instant::now();
        for _ in 0..ROUNDS {
            std::hint::black_box(app.clone());
        }
        let per_clone = start.elapsed() / ROUNDS as u32;
        println!(
            "App(10k points) clone: {:.3} ms/次；每标签每秒上限 {} 次 ≈ {:.2} ms/s",
            per_clone.as_secs_f64() * 1000.0,
            (1.0 / SNAPSHOT_MIN_INTERVAL.as_secs_f64()).round(),
            per_clone.as_secs_f64() * 1000.0 / SNAPSHOT_MIN_INTERVAL.as_secs_f64()
        );
    }

    #[test]
    fn background_snapshots_are_rate_limited() {
        let (tx, mut rx) = mpsc::channel(SNAPSHOT_QUEUE);
        let mut ui = SnapshotUi {
            session: 1,
            tx,
            last_sent: None,
            last_status: None,
        };
        let mut app = App::new();
        app.connected = true;
        app.status = "Connected".into();

        // 一次发布里的多帧只回传一份快照。
        for _ in 0..50 {
            ui.draw(&app, "", "").unwrap();
        }
        assert_eq!(rx.try_recv().unwrap().session, 1);
        assert!(rx.try_recv().is_err(), "间隔内不应再发快照");

        // 间隔过后恢复发送。
        ui.last_sent = None;
        ui.draw(&app, "", "").unwrap();
        assert!(rx.try_recv().is_ok());

        // 连接状态变化不受间隔限制：标签行的状态标记必须及时刷新。
        app.connected = false;
        app.status = "Reconnecting".into();
        ui.draw(&app, "", "").unwrap();
        let snapshot = rx.try_recv().expect("状态变化应立即发送");
        assert!(!snapshot.app.connected);
    }

    #[test]
    fn discovered_devices_survive_save_and_restore() {
        let mut tab = tab("opcua-client-main", true);
        tab.app.devices = vec![
            Device {
                group: "Manual".into(),
                endpoint: "opc.tcp://10.0.0.5:4840".into(),
                detail: "manual add".into(),
                source: DeviceSource::Manual,
            },
            Device {
                group: "Basic256Sha256".into(),
                endpoint: "opc.tcp://10.0.0.6:4840".into(),
                detail: "1 endpoint(s) · 3ms".into(),
                source: DeviceSource::Scan,
            },
        ];
        let project = project_from_tabs(&[tab], 0, &[]);
        let saved = &project.connection("opcua-client-main").unwrap().devices;
        assert_eq!(saved.len(), 2);
        assert_eq!(saved[0].source, ProjectDeviceSource::Manual);
        assert_eq!(saved[1].source, ProjectDeviceSource::Scan);

        let mut restored = App::new();
        apply_project_connection(&mut restored, project.connection("opcua-client-main"), None);
        assert_eq!(restored.devices.len(), 2);
        // 来源必须原样恢复：`d` 重扫只替换 Scan 条目，手动设备不能被清掉。
        assert_eq!(restored.devices[0].source, DeviceSource::Manual);
        assert_eq!(restored.devices[1].source, DeviceSource::Scan);
        assert_eq!(restored.devices[1].group, "Basic256Sha256");
    }

    #[test]
    fn devices_round_trip_through_the_project_file() {
        let mut tab = tab("opcua-client-main", true);
        tab.app.devices.push(Device {
            group: "Manual".into(),
            endpoint: "opc.tcp://10.0.0.5:4840".into(),
            detail: "manual add".into(),
            source: DeviceSource::Manual,
        });
        let tabs = vec![tab];
        let path =
            std::env::temp_dir().join(format!("opcua-client-devices-{}.toml", std::process::id()));
        let _ = std::fs::remove_file(&path);
        save_workspace(&path, &tabs, 0, &[]).unwrap();
        let loaded = load_client_project(&path).unwrap().unwrap();
        let devices = &loaded.connection("opcua-client-main").unwrap().devices;
        assert_eq!(devices.len(), 1);
        assert_eq!(devices[0].endpoint, "opc.tcp://10.0.0.5:4840");
        assert_eq!(devices[0].source, ProjectDeviceSource::Manual);
        let _ = std::fs::remove_file(&path);
    }
    #[test]
    fn write_queue_path_isolated_per_connection_under_project_directory() {
        let path = write_queue_path(
            std::path::Path::new("/tmp/config/client_project.toml"),
            "line/1 main",
        );
        assert_eq!(
            path,
            std::path::PathBuf::from("/tmp/config/write_queue/write_queue_line_1_main.json")
        );
    }
}
