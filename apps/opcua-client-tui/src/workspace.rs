//! Client TUI 多 Server Workspace。
//!
//! 每个 Server 有独立的会话状态和输入队列，后台会话继续连接/订阅；
//! 主循环只渲染当前选中的 Server，避免多终端互相覆盖。

use anyhow::{Context, Result};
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
    state::{App, BrowseRoot},
    terminal::TerminalGuard,
    view,
};
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use std::time::Duration;
use tokio::sync::mpsc;

/// 一个 Client 会话的静态配置。
pub struct ClientSpec {
    pub id: String,
    pub endpoint: String,
    pub namespace_uri: String,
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
    id: String,
    endpoint: String,
    role: String,
    app: App,
    keys: mpsc::UnboundedSender<KeyEvent>,
}

struct Snapshot {
    tab: usize,
    app: App,
}

/// 后台会话的绘制出口：不发终端，只把最新 App 快照送回 Workspace。
struct SnapshotUi {
    tab: usize,
    tx: mpsc::UnboundedSender<Snapshot>,
}

impl SessionUi for SnapshotUi {
    fn draw(&mut self, app: &App, _endpoint: &str, _role: &str) -> Result<()> {
        let _ = self.tx.send(Snapshot {
            tab: self.tab,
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

fn draw_active(terminal: &mut TerminalGuard, tabs: &mut [Tab], active: usize) -> Result<()> {
    let line = tab_line(tabs, active);
    let tab = tabs
        .get_mut(active)
        .context("active server tab does not exist")?;
    tab.app.tabs_line = Some(line);
    terminal.draw(|frame| view::draw(frame, &tab.app, &tab.endpoint, &tab.role))
}

/// 启动并运行所有 Client 会话；返回时所有后台任务随 LocalSet 结束。
pub async fn run_workspace(specs: Vec<ClientSpec>, root: Option<BrowseRoot>) -> Result<()> {
    anyhow::ensure!(!specs.is_empty(), "没有启用的 OPC UA Client 连接");

    let mut terminal = TerminalGuard::new()?;
    let (snapshot_tx, mut snapshots) = mpsc::unbounded_channel::<Snapshot>();
    let (key_tx, mut keys) = mpsc::unbounded_channel();
    spawn_keyboard(key_tx);

    let mut tabs = Vec::with_capacity(specs.len());
    for (index, spec) in specs.into_iter().enumerate() {
        let (tab_key_tx, mut tab_key_rx) = mpsc::unbounded_channel();
        let mut app = App::new();
        if let Some(root) = root.clone() {
            app.browse_root = root;
        }
        tabs.push(Tab {
            id: spec.id.clone(),
            endpoint: spec.endpoint.clone(),
            role: spec.role.clone(),
            app: app.clone(),
            keys: tab_key_tx,
        });

        let snapshot_tx = snapshot_tx.clone();
        tokio::task::spawn_local(async move {
            let mut ui = SnapshotUi {
                tab: index,
                tx: snapshot_tx.clone(),
            };
            let result = run(
                &spec.endpoint,
                &spec.namespace_uri,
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
            let _ = snapshot_tx.send(Snapshot { tab: index, app });
        });
    }

    let mut active = 0usize;
    let mut dirty = true;
    loop {
        if dirty {
            draw_active(&mut terminal, &mut tabs, active)?;
            dirty = false;
        }

        tokio::select! {
            Some(snapshot) = snapshots.recv() => {
                if let Some(tab) = tabs.get_mut(snapshot.tab) {
                    tab.app = snapshot.app;
                    dirty = true;
                }
            }
            Some(key) = keys.recv() => {
                let global = tabs
                    .get(active)
                    .is_some_and(|tab| tab.app.input.is_none());
                if global && key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('c') {
                    break;
                }
                if global {
                    match key.code {
                        KeyCode::Char('[') => {
                            active = active.saturating_sub(1);
                            dirty = true;
                            continue;
                        }
                        KeyCode::Char(']') => {
                            active = (active + 1).min(tabs.len().saturating_sub(1));
                            dirty = true;
                            continue;
                        }
                        KeyCode::Char('q') => {
                            // 未处于输入模式时 q 退出整个 Workspace；输入字符 q 仍交给当前会话。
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

#[cfg(test)]
mod tests {
    use super::{Tab, tab_line};
    use comm_tui::state::App;
    use tokio::sync::mpsc;

    fn tab(id: &str, connected: bool) -> Tab {
        let mut app = App::new();
        app.connected = connected;
        app.status = if connected { "Connected" } else { "Stopped" }.into();
        let (keys, _rx) = mpsc::unbounded_channel();
        Tab {
            id: id.into(),
            endpoint: format!("opc.tcp://127.0.0.1/{id}"),
            role: format!("client {id}"),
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
}
