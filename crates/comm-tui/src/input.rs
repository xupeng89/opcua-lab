use crate::state::{App, InputMode, PendingWrite};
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

pub enum Command {
    Read(String, ua::NodeId),
    Write(String, ua::NodeId, String),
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
}
