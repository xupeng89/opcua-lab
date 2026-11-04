use crate::state::App;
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
        app.quit = true;
        return None;
    }
    if let Some(input) = &mut app.input {
        match key.code {
            KeyCode::Esc => {
                app.input = None;
            }
            KeyCode::Backspace => {
                input.pop();
            }
            KeyCode::Char(c) => {
                input.push(c);
            }
            KeyCode::Enter => {
                let value = app.input.take().unwrap_or_default();
                if let Some(entry) = app.selected_entry() {
                    return Some(Command::Write(
                        entry.name.clone(),
                        entry.node_id.clone(),
                        value,
                    ));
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
        KeyCode::End => app.selected = app.entries.len().saturating_sub(1),
        KeyCode::PageUp => app.selected = app.selected.saturating_sub(10),
        KeyCode::PageDown => {
            app.selected = (app.selected + 10).min(app.entries.len().saturating_sub(1))
        }
        KeyCode::Down | KeyCode::Char('j') => {
            if !app.entries.is_empty() {
                app.selected = (app.selected + 1).min(app.entries.len() - 1);
            }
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
                    app.input = Some(String::new());
                } else {
                    app.log("Selected node is read-only or disconnected");
                }
            }
        }
        _ => {}
    }
    None
}
