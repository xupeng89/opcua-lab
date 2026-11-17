use crate::state::{App, Device, InputMode, PendingWrite};
use crossterm::event::{self, Event, KeyCode, KeyEventKind, KeyModifiers};
use open62541::ua;
use std::time::Duration;
use tokio::sync::mpsc;
pub fn spawn_keyboard(tx: mpsc::UnboundedSender<event::KeyEvent>) {
    std::thread::spawn(move || {
        loop {
            match event::poll(Duration::from_millis(100)) {
                Ok(true) => match event::read() {
                    Ok(Event::Key(key)) if key.kind == KeyEventKind::Press => {
                        if tx.send(key).is_err() {
                            break;
                        }
                    }
                    Err(_) => break,
                    _ => {}
                },
                Ok(false) => {}
                Err(_) => break,
            }
        }
    });
}

/// 把 `host` / `host:port` / `opc.tcp://host:port` 归一到可连接的 endpoint URL。
///
/// 端口缺省 4840（标准 OPC UA 端口）；空串或端口非数字视为非法。
pub fn normalize_endpoint(input: &str) -> Option<String> {
    let text = input.trim();
    if text.is_empty() {
        return None;
    }

    let body = text.strip_prefix("opc.tcp://").unwrap_or(text);
    // IPv6 字面量（含 `:`）不在此处支持，交给配置里的 endpoint 写。
    let (host, port) = match body.rsplit_once(':') {
        Some((host, port)) => (host, port.parse::<u16>().ok().filter(|port| *port > 0)?),
        None => (body, 4840),
    };

    if host.is_empty() {
        return None;
    }

    Some(format!("opc.tcp://{host}:{port}"))
}

pub enum Command {
    Read(String, ua::NodeId),
    Write(String, ua::NodeId, String),
    /// 局域网探测发现：把扫描放到后台执行，结果回填 `App::scan_report`。
    Scan,
    /// 切换到发现列表里选中的服务器：断开会话并按新端点重连。
    Switch(String),
}

pub fn handle_key(app: &mut App, key: event::KeyEvent) -> Option<Command> {
    // raw mode 下 Ctrl-C 是按键事件而非信号，统一按退出处理（输入中先放弃输入）。
    if key.code == KeyCode::Char('c') && key.modifiers.contains(KeyModifiers::CONTROL) {
        app.input = None;
        app.pending_write = None;
        app.quit = true;
        return None;
    }

    // 写入确认：只有 y 提交，其他任意键取消。
    if let Some(pending) = app.pending_write.take() {
        if matches!(key.code, KeyCode::Char('y' | 'Y')) {
            return Some(Command::Write(pending.name, pending.node_id, pending.value));
        }
        app.log(format!(
            "Write cancelled: {} = {}",
            pending.name, pending.value
        ));
        return None;
    }

    if let Some(input) = app.input.take() {
        match input {
            InputMode::Filter(mut text) => {
                let changed = match key.code {
                    KeyCode::Esc => {
                        app.filter = None;
                        app.input = None;
                        true
                    }
                    KeyCode::Enter => {
                        let text = text.trim();
                        app.filter = (!text.is_empty()).then(|| text.to_owned());
                        app.input = None;
                        true
                    }
                    KeyCode::Backspace => {
                        text.pop();
                        app.input = Some(InputMode::Filter(text));
                        true
                    }
                    KeyCode::Char(c) => {
                        text.push(c);
                        app.input = Some(InputMode::Filter(text));
                        true
                    }
                    _ => {
                        app.input = Some(InputMode::Filter(text));
                        false
                    }
                };
                if changed {
                    app.refresh_visible();
                }
            }
            InputMode::Device(mut text) => match key.code {
                KeyCode::Esc => app.log("Add device cancelled"),
                KeyCode::Enter => match normalize_endpoint(&text) {
                    Some(endpoint) => {
                        app.devices.push(Device {
                            group: "手动".into(),
                            endpoint: endpoint.clone(),
                            detail: "手动添加".into(),
                        });
                        app.discovery_focus = true;
                        app.discovery_selected = app.devices.len() - 1;
                        app.log(format!("Device added: {endpoint}（会话内，不写回配置）"));
                    }
                    None => app.log("Invalid endpoint: 需要 host 或 host:port"),
                },
                KeyCode::Backspace => {
                    text.pop();
                    app.input = Some(InputMode::Device(text));
                }
                KeyCode::Char(c) => {
                    text.push(c);
                    app.input = Some(InputMode::Device(text));
                }
                _ => app.input = Some(InputMode::Device(text)),
            },
            InputMode::Write(mut text) => match key.code {
                KeyCode::Esc => app.log("Write cancelled"),
                KeyCode::Enter => match app.selected_entry() {
                    Some(entry) => {
                        app.pending_write = Some(PendingWrite {
                            name: entry.name.clone(),
                            node_id: entry.node_id.clone(),
                            value: text,
                        });
                    }
                    None => app.log("No node selected"),
                },
                KeyCode::Backspace => {
                    text.pop();
                    app.input = Some(InputMode::Write(text));
                }
                KeyCode::Char(c) => {
                    text.push(c);
                    app.input = Some(InputMode::Write(text));
                }
                _ => app.input = Some(InputMode::Write(text)),
            },
        }
        return None;
    }

    // 发现列表获得焦点时，方向键/Enter 归它用，节点树暂不响应。
    if app.discovery_focus && !app.devices.is_empty() {
        let count = app.devices.len();
        match key.code {
            KeyCode::Char('q') => app.quit = true,
            KeyCode::Char('d') => return Some(Command::Scan),
            KeyCode::Char('a') => {
                app.input = Some(InputMode::Device(String::new()));
            }
            KeyCode::Esc | KeyCode::Tab => {
                app.discovery_focus = false;
                app.log("Discovery list unfocused");
            }
            KeyCode::Up | KeyCode::Char('k') => {
                app.discovery_selected = app.discovery_selected.saturating_sub(1);
            }
            KeyCode::Down | KeyCode::Char('j') => {
                app.discovery_selected = (app.discovery_selected + 1).min(count - 1);
            }
            KeyCode::PageUp => app.discovery_selected = app.discovery_selected.saturating_sub(5),
            KeyCode::PageDown => {
                app.discovery_selected = (app.discovery_selected + 5).min(count - 1)
            }
            KeyCode::Home => app.discovery_selected = 0,
            KeyCode::End => app.discovery_selected = count - 1,
            KeyCode::Enter | KeyCode::Char(' ') => {
                if let Some(endpoint) = app
                    .devices
                    .get(app.discovery_selected)
                    .map(|device| device.endpoint.clone())
                {
                    // 选定即收起面板：回到干净的节点树视图，重连结果进日志。
                    app.discovery_focus = false;
                    app.devices.clear();
                    app.scan_report = None;
                    app.scan_error = None;
                    return Some(Command::Switch(endpoint));
                }
            }
            _ => {}
        }
        return None;
    }

    match key.code {
        KeyCode::Char('q') => app.quit = true,
        KeyCode::Up | KeyCode::Char('k') => app.selected = app.selected.saturating_sub(1),
        KeyCode::Home => app.selected = 0,
        KeyCode::End => app.selected = app.visible.len().saturating_sub(1),
        KeyCode::PageUp => app.selected = app.selected.saturating_sub(10),
        KeyCode::PageDown => {
            app.selected = (app.selected + 10).min(app.visible.len().saturating_sub(1))
        }
        KeyCode::Down | KeyCode::Char('j') => {
            if !app.visible.is_empty() {
                app.selected = (app.selected + 1).min(app.visible.len() - 1);
            }
        }
        KeyCode::Enter | KeyCode::Char(' ') if app.filter_text().is_none() => {
            app.toggle_selected_collapse();
        }
        KeyCode::Char('/') => {
            app.input = Some(InputMode::Filter(app.filter.clone().unwrap_or_default()));
            app.refresh_visible();
        }
        KeyCode::Char('r') => {
            if let Some(e) = app.selected_entry()
                && e.data_type != "Object"
            {
                return Some(Command::Read(e.name.clone(), e.node_id.clone()));
            }
        }
        KeyCode::Char('d') => return Some(Command::Scan),
        KeyCode::Tab if !app.devices.is_empty() => {
            app.discovery_focus = true;
        }
        KeyCode::Char('a') => {
            app.input = Some(InputMode::Device(String::new()));
        }
        KeyCode::Char('w') => {
            if let Some(e) = app.selected_entry() {
                if e.writable && app.connected {
                    app.input = Some(InputMode::Write(String::new()));
                } else {
                    app.log("Selected node is read-only or disconnected");
                }
            }
        }
        _ => {}
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::Entry;

    fn key(code: KeyCode) -> event::KeyEvent {
        event::KeyEvent::new(code, KeyModifiers::NONE)
    }

    fn app_with(names: &[(&str, bool)]) -> App {
        let mut app = App::new();
        app.connected = true;
        app.entries = names
            .iter()
            .map(|(name, writable)| Entry {
                name: (*name).into(),
                depth: 0,
                node_id: ua::NodeId::string(1, name),
                data_type: "Double".into(),
                writable: *writable,
            })
            .collect();
        app.refresh_visible();
        app
    }

    #[test]
    fn write_is_committed_only_after_confirmation() {
        let mut app = app_with(&[("Temperature", true)]);

        handle_key(&mut app, key(KeyCode::Char('w')));
        for c in "42".chars() {
            handle_key(&mut app, key(KeyCode::Char(c)));
        }
        assert!(matches!(app.input, Some(InputMode::Write(ref text)) if text == "42"));

        assert!(handle_key(&mut app, key(KeyCode::Enter)).is_none());
        assert!(app.pending_write.is_some());

        // 首次确认前按其他键只取消，不会产生写入命令。
        assert!(handle_key(&mut app, key(KeyCode::Char('x'))).is_none());
        assert!(app.pending_write.is_none());

        handle_key(&mut app, key(KeyCode::Char('w')));
        for c in "42".chars() {
            handle_key(&mut app, key(KeyCode::Char(c)));
        }
        handle_key(&mut app, key(KeyCode::Enter));

        let command = handle_key(&mut app, key(KeyCode::Char('y')));
        assert!(matches!(
            command,
            Some(Command::Write(name, _, value))
                if name == "Temperature" && value == "42"
        ));
    }

    #[test]
    fn enter_folds_object_and_space_expands_it_again() {
        let mut app = App::new();
        app.connected = true;
        app.entries = vec![
            Entry {
                name: "Process".into(),
                depth: 0,
                node_id: ua::NodeId::string(1, "Process"),
                data_type: "Object".into(),
                writable: false,
            },
            Entry {
                name: "Temperature".into(),
                depth: 1,
                node_id: ua::NodeId::string(1, "Temperature"),
                data_type: "Double".into(),
                writable: true,
            },
        ];
        app.refresh_visible();
        assert_eq!(app.visible.len(), 2);

        handle_key(&mut app, key(KeyCode::Enter));
        assert_eq!(app.visible.len(), 1);
        assert_eq!(app.collapsed.len(), 1);

        handle_key(&mut app, key(KeyCode::Char(' ')));
        assert_eq!(app.visible.len(), 2);
        assert!(app.collapsed.is_empty());
    }

    #[test]
    fn filter_narrows_visible_nodes_and_esc_clears() {
        let mut app = app_with(&[("Process.Temperature", false), ("Server.Status", false)]);

        handle_key(&mut app, key(KeyCode::Char('/')));
        for c in "server".chars() {
            handle_key(&mut app, key(KeyCode::Char(c)));
        }
        assert_eq!(app.visible.len(), 1);

        handle_key(&mut app, key(KeyCode::Enter));
        assert_eq!(app.filter.as_deref(), Some("server"));

        handle_key(&mut app, key(KeyCode::Char('/')));
        handle_key(&mut app, key(KeyCode::Esc));
        assert!(app.filter.is_none());
        assert_eq!(app.visible.len(), 2);
    }

    fn devices_with(endpoints: &[&str]) -> Vec<Device> {
        endpoints
            .iter()
            .map(|endpoint| Device {
                group: "none".into(),
                endpoint: (*endpoint).into(),
                detail: "3ms".into(),
            })
            .collect()
    }

    #[test]
    fn enter_on_discovery_list_switches_endpoint() {
        let mut app = App::new();
        app.devices = devices_with(&["opc.tcp://192.168.1.10:4840", "opc.tcp://192.168.1.11:4840"]);
        app.discovery_focus = true;

        // 列表获得焦点时，j/k 只移动列表选项，不动节点树。
        handle_key(&mut app, key(KeyCode::Down));
        assert_eq!(app.discovery_selected, 1);

        let command = handle_key(&mut app, key(KeyCode::Enter));
        assert!(matches!(
            command,
            Some(Command::Switch(endpoint)) if endpoint == "opc.tcp://192.168.1.11:4840"
        ));
        assert!(!app.discovery_focus, "切换后焦点回到节点树");
        assert!(app.devices.is_empty(), "选定后发现面板应收起");
        assert!(app.scan_report.is_none());
        assert!(app.scan_error.is_none());
    }

    #[test]
    fn normalize_endpoint_fills_default_port_and_scheme() {
        assert_eq!(
            normalize_endpoint(" 192.168.1.10 ").as_deref(),
            Some("opc.tcp://192.168.1.10:4840")
        );
        assert_eq!(
            normalize_endpoint("opc.tcp://10.0.0.5:8840").as_deref(),
            Some("opc.tcp://10.0.0.5:8840")
        );
        assert_eq!(normalize_endpoint(""), None);
        assert_eq!(normalize_endpoint("10.0.0.5:abc"), None);
        assert_eq!(normalize_endpoint(":4840"), None);
    }

    #[test]
    fn a_key_adds_manual_device_in_session_only() {
        let mut app = App::new();
        handle_key(&mut app, key(KeyCode::Char('a')));
        assert!(matches!(app.input, Some(InputMode::Device(_))));

        for c in "10.0.0.7:8840".chars() {
            handle_key(&mut app, key(KeyCode::Char(c)));
        }
        assert!(handle_key(&mut app, key(KeyCode::Enter)).is_none());
        assert!(app.input.is_none(), "添加完成后退出输入模式");

        assert_eq!(app.devices.len(), 1);
        assert_eq!(app.devices[0].group, "手动");
        assert_eq!(app.devices[0].endpoint, "opc.tcp://10.0.0.7:8840");
        assert!(app.discovery_focus, "添加后焦点落在设备列表");
        assert_eq!(app.discovery_selected, 0);
    }

    #[test]
    fn esc_returns_tree_keys_to_node_list() {
        let mut app = App::new();
        app.connected = true;
        app.entries = vec![
            Entry {
                name: "Process".into(),
                depth: 0,
                node_id: ua::NodeId::string(1, "Process"),
                data_type: "Object".into(),
                writable: false,
            },
            Entry {
                name: "Temperature".into(),
                depth: 1,
                node_id: ua::NodeId::string(1, "Temperature"),
                data_type: "Double".into(),
                writable: true,
            },
        ];
        app.refresh_visible();
        app.devices = devices_with(&["opc.tcp://192.168.1.10:4840"]);
        app.discovery_focus = true;

        assert!(handle_key(&mut app, key(KeyCode::Esc)).is_none());
        assert!(!app.discovery_focus);

        // 焦点回到节点树后，Enter 恢复折叠语义。
        handle_key(&mut app, key(KeyCode::Enter));
        assert_eq!(app.visible.len(), 1);
    }
}
