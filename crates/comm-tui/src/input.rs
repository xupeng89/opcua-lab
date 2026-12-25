use crate::point_page;
use crate::state::{
    App, BrowseMode, BrowseRoot, Device, DeviceSource, EventPaneTab, InputMode, PendingWrite,
    ServerPage,
};
use crate::subscription_view::{self, PanelKeyOutcome};
use comm_opcua::client::{MethodValues, NodeRef, SubscriptionCommand, parse_method_arguments};
use crossterm::event::{self, Event, KeyCode, KeyEventKind, KeyModifiers};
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
    // 端点的 IPv6 字面量必须写成 `[::1]:4840`；裸 `::1` 也接受，输出统一补方括号。
    let (host, port) = if let Some(rest) = body.strip_prefix('[') {
        let (host, tail) = rest.split_once(']')?;
        let port = match tail {
            "" => 4840,
            _ => tail
                .strip_prefix(':')?
                .parse::<u16>()
                .ok()
                .filter(|port| *port > 0)?,
        };
        (host.to_owned(), port)
    } else if body.matches(':').count() >= 2 {
        (body.to_owned(), 4840)
    } else {
        match body.rsplit_once(':') {
            Some((host, port)) => (
                host.to_owned(),
                port.parse::<u16>().ok().filter(|port| *port > 0)?,
            ),
            None => (body.to_owned(), 4840),
        }
    };

    if host.is_empty() {
        return None;
    }

    let host = if host.contains(':') {
        format!("[{host}]")
    } else {
        host
    };
    Some(format!("opc.tcp://{host}:{port}"))
}

pub enum Command {
    Read(String, NodeRef),
    /// 一次请求读取当前视图里的全部点位（`R`）。
    ReadVisible(Vec<(String, NodeRef)>),
    /// 循环发布间隔（`p`）：按预设档位重建订阅。
    CyclePublishInterval,
    Write(String, NodeRef, String),
    /// 结构点位按字段写：点位名、NodeId、字段名、值（客户端读-改-写）。
    WriteStructField(String, NodeRef, String, String),
    /// 局域网探测发现：把扫描放到后台执行，结果并回 `App::devices`。
    Scan,
    /// 标准 mDNS 浏览：抓 `_opcua-tcp._tcp.local.` 服务列表。
    Mdns,
    /// 标准 LDS 查询：向配置的 LDS 发 FindServers。
    Lds,
    /// 切换到发现列表里选中的服务器：断开会话并按新端点重连。
    Switch(String),
    /// 按当前分组选择重建订阅（全量或启用分组并集）。
    ApplyGroups,
    /// 按 F3 当前服务端 View 收窄订阅范围并刷新实时值。
    ApplyServerViewScope,
    /// 以选中节点为浏览根重新 Browse（View 节点同样走这条路径）。
    BrowseRoot(BrowseRoot),
    /// 回到上一个浏览根。
    BrowseRootBack,
    /// 读取方法签名；运行时决定直接确认还是先输入参数。
    PrepareCall {
        name: String,
        object_id: NodeRef,
        method_id: NodeRef,
    },
    /// 订阅管理命令（T7.2）：运行时按会话世代校验后执行。
    Subscription(SubscriptionCommand),
    /// 参数已确认，执行 Call 服务。
    Call {
        name: String,
        object_id: NodeRef,
        method_id: NodeRef,
        arguments: MethodValues,
    },
}

/// 方法节点路径 `Parent.Method` 的父对象 NodeId；父对象丢了就要求重新 Browse。
fn parent_object_id(app: &App, name: &str) -> Option<NodeRef> {
    let (parent, _) = name.rsplit_once('.')?;
    app.entries
        .iter()
        .find(|entry| entry.name == parent && entry.data_type == "Object")
        .map(|entry| entry.node_id.clone())
}

/// Server TUI F2：节点树选择并维护 View 草稿；`s` 写回 `points.toml`（需重启服务端生效）。
fn handle_server_views_key(app: &mut App, key: event::KeyEvent) -> Option<Command> {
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
        KeyCode::Enter => {
            app.toggle_selected_collapse();
        }
        KeyCode::Char(' ') => match app.toggle_selected_node_in_view() {
            Ok((added, id)) => {
                let view = app
                    .draft_view()
                    .map(|view| view.id.clone())
                    .unwrap_or_else(|| "?".into());
                app.log(format!(
                    "{id} {} server View '{view}' (press s to save)",
                    if added { "added to" } else { "removed from" }
                ));
            }
            Err(error) => app.log(format!("View edit: {error}")),
        },
        KeyCode::Char('/') => {
            app.input = Some(InputMode::Filter(app.filter.clone().unwrap_or_default()));
            app.refresh_visible();
        }
        KeyCode::Char('[') | KeyCode::Char(']') => {
            let delta = if key.code == KeyCode::Char(']') {
                1
            } else {
                -1
            };
            if app.cycle_view_draft(delta) {
                let label = app
                    .draft_view()
                    .map(|view| {
                        format!(
                            "{} ({}/{})",
                            view.id,
                            app.view_editor.selected + 1,
                            app.view_editor.views.len()
                        )
                    })
                    .unwrap_or_default();
                app.log(format!("Editing View: {label}"));
            } else {
                app.log("No server View draft; press n to create one");
            }
        }
        KeyCode::Char('n') => {
            app.input = Some(InputMode::ViewName(String::new()));
        }
        KeyCode::Char('x') => match app.delete_selected_view_draft() {
            Some(id) => app.log(format!(
                "Server View '{id}' removed from draft (press s to save)"
            )),
            None => app.log("No server View draft to delete"),
        },
        KeyCode::Char('s') => match app.save_view_draft() {
            Ok(_) => {
                let name = app
                    .draft_view()
                    .map(|view| view.id.clone())
                    .unwrap_or_else(|| "?".into());
                app.log(format!("Server View '{name}' saved to points.toml"));
                return Some(Command::ApplyServerViewScope);
            }
            Err(error) => {
                app.view_editor.message = Some(point_page::PageNotice {
                    text: error,
                    error: true,
                });
            }
        },
        KeyCode::Char('r') => {
            app.reload_view_draft();
            app.log("View draft reloaded from points.toml");
        }
        _ => {}
    }
    None
}

pub fn handle_key(app: &mut App, key: event::KeyEvent) -> Option<Command> {
    // raw mode 下 Ctrl-C 是按键事件而非信号，统一按退出处理（输入中先放弃输入）。
    if key.code == KeyCode::Char('c') && key.modifiers.contains(KeyModifiers::CONTROL) {
        app.input = None;
        app.pending_write = None;
        app.pending_call = None;
        app.quit = true;
        return None;
    }

    // Server TUI 切页：F1 Overview 首页 / F2 Views 组 View / F3 ViewData 单 View 数据。
    // 功能键不参与文本输入，放在最前保证任何状态（含输入态/覆盖层）都能切页；
    // set_server_page 会清空模态。
    if app.server_monitor {
        match key.code {
            KeyCode::F(1) => {
                app.set_server_page(ServerPage::Overview);
                return None;
            }
            KeyCode::F(2) => {
                app.set_server_page(ServerPage::Views);
                app.prepare_server_views_page();
                return None;
            }
            KeyCode::F(3) => {
                app.set_server_page(ServerPage::ViewData);
                if app.prepare_server_data_page() {
                    return Some(Command::ApplyServerViewScope);
                }
                return None;
            }
            _ => {}
        }
    }

    // 订阅管理面板：模态覆盖层，按键全部归面板（Ctrl-C 已在最前面统一处理退出）。
    if app.subscription_panel.open {
        return match subscription_view::handle_panel_key(app, key) {
            PanelKeyOutcome::Consumed => None,
            PanelKeyOutcome::Command(command) => Some(Command::Subscription(command)),
        };
    }

    // 写入确认：只有 y 提交，其他任意键取消。
    if let Some(pending) = app.pending_write.take() {
        if matches!(key.code, KeyCode::Char('y' | 'Y')) {
            return Some(match pending.field {
                Some(field) => {
                    Command::WriteStructField(pending.name, pending.node_id, field, pending.value)
                }
                None => Command::Write(pending.name, pending.node_id, pending.value),
            });
        }
        app.log(match &pending.field {
            Some(field) => format!(
                "Write cancelled: {}.{field} = {}",
                pending.name, pending.value
            ),
            None => format!("Write cancelled: {} = {}", pending.name, pending.value),
        });
        return None;
    }

    // 方法确认：无输入模式时 y 提交；输入参数阶段由 InputMode::MethodArgs 处理。
    if app.input.is_none()
        && let Some(pending) = app.pending_call.take()
    {
        if matches!(key.code, KeyCode::Char('y' | 'Y')) {
            return Some(Command::Call {
                name: pending.name,
                object_id: pending.object_id,
                method_id: pending.method_id,
                arguments: pending.values,
            });
        }
        app.log(format!("Method call cancelled: {}", pending.name));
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
                        // 同一端点重复添加无意义：直接选中已有条目。
                        if let Some(index) = app
                            .devices
                            .iter()
                            .position(|device| device.endpoint == endpoint)
                        {
                            app.discovery_focus = true;
                            app.discovery_dismissed = false;
                            app.discovery_selected = index;
                            app.log(format!("Device already listed: {endpoint}"));
                        } else {
                            app.devices.push(Device {
                                group: "Manual".into(),
                                endpoint: endpoint.clone(),
                                detail: "manual add".into(),
                                source: DeviceSource::Manual,
                            });
                            app.discovery_focus = true;
                            app.discovery_dismissed = false;
                            app.discovery_selected = app.devices.len() - 1;
                            app.log(format!("Device added: {endpoint} (saved with project)"));
                        }
                    }
                    None => app.log("Invalid endpoint: expected host or host:port"),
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
            InputMode::GroupName(mut text) => match key.code {
                KeyCode::Esc => {
                    app.log("Watch view creation cancelled");
                    app.group_panel = true;
                }
                KeyCode::Enter => match app.create_group(&text) {
                    Some(index) => {
                        // 建组后直接进入勾选模式：节点树 Space 加入当前分组。
                        app.group_panel = false;
                        app.group_view = false;
                        app.rebuild_view();
                        app.log(format!(
                            "Watch view '{}' created; Space on nodes to add/remove, g to apply",
                            app.groups[index].name
                        ));
                    }
                    None => {
                        app.log("Watch view name empty, duplicated or too long (max 32 chars)");
                        app.input = Some(InputMode::GroupName(text));
                    }
                },
                KeyCode::Backspace => {
                    text.pop();
                    app.input = Some(InputMode::GroupName(text));
                }
                KeyCode::Char(c) => {
                    text.push(c);
                    app.input = Some(InputMode::GroupName(text));
                }
                _ => app.input = Some(InputMode::GroupName(text)),
            },
            InputMode::ViewName(mut text) => match key.code {
                KeyCode::Esc => {
                    app.log("Server View creation cancelled");
                    app.view_editor.message = None;
                }
                KeyCode::Enter => match app.create_view_draft(&text) {
                    Ok(_) => {
                        let name = app
                            .draft_view()
                            .map(|view| view.id.clone())
                            .unwrap_or_default();
                        app.view_editor.message = None;
                        app.log(format!(
                            "Server View '{name}' draft created; Space on Object/Point nodes to add/remove, s to save"
                        ));
                    }
                    Err(error) => {
                        app.log(format!("Server View creation failed: {error}"));
                        app.view_editor.message = Some(point_page::PageNotice {
                            text: error,
                            error: true,
                        });
                        app.input = Some(InputMode::ViewName(text));
                    }
                },
                KeyCode::Backspace => {
                    text.pop();
                    app.input = Some(InputMode::ViewName(text));
                }
                KeyCode::Char(c) => {
                    text.push(c);
                    app.input = Some(InputMode::ViewName(text));
                }
                _ => app.input = Some(InputMode::ViewName(text)),
            },
            InputMode::MethodArgs(mut text) => match key.code {
                KeyCode::Esc => {
                    app.pending_call = None;
                    app.log("Method call cancelled");
                }
                KeyCode::Enter => match app.pending_call.take() {
                    Some(mut pending) => match parse_method_arguments(&text, &pending.arguments) {
                        Ok(values) => {
                            pending.values = values;
                            app.pending_call = Some(pending);
                            app.log("Press y to call method, any other key cancels");
                        }
                        Err(error) => {
                            app.log(format!("Invalid method arguments: {error:#}"));
                            app.pending_call = Some(pending);
                            app.input = Some(InputMode::MethodArgs(text));
                        }
                    },
                    None => app.log("No pending method call"),
                },
                KeyCode::Backspace => {
                    text.pop();
                    app.input = Some(InputMode::MethodArgs(text));
                }
                KeyCode::Char(c) => {
                    text.push(c);
                    app.input = Some(InputMode::MethodArgs(text));
                }
                _ => app.input = Some(InputMode::MethodArgs(text)),
            },
            InputMode::Write(mut text) => match key.code {
                KeyCode::Esc => app.log("Write cancelled"),
                KeyCode::Enter => match app.selected_entry() {
                    Some(entry) => {
                        app.pending_write = Some(PendingWrite {
                            name: entry.name.clone(),
                            node_id: entry.node_id.clone(),
                            value: text,
                            field: None,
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
            InputMode::StructField { field, mut text } => match key.code {
                KeyCode::Esc => app.log("Write cancelled"),
                KeyCode::Enter => match app.selected_entry() {
                    Some(entry) => {
                        app.pending_write = Some(PendingWrite {
                            name: entry.name.clone(),
                            node_id: entry.node_id.clone(),
                            value: text,
                            field: Some(field),
                        });
                    }
                    None => app.log("No node selected"),
                },
                KeyCode::Backspace => {
                    text.pop();
                    app.input = Some(InputMode::StructField { field, text });
                }
                KeyCode::Char(c) => {
                    text.push(c);
                    app.input = Some(InputMode::StructField { field, text });
                }
                _ => app.input = Some(InputMode::StructField { field, text }),
            },
        }
        return None;
    }

    // Point page：模态覆盖层，带输入态时优先吞掉编辑按键；否则处理滚动/进入编辑。
    if app.point_page.open {
        if app.point_page.editing.is_some() {
            match key.code {
                KeyCode::Esc => {
                    app.point_page.editing = None;
                }
                KeyCode::Enter => point_page::commit_edit(app),
                KeyCode::Backspace => {
                    if let Some(editing) = app.point_page.editing.as_mut() {
                        editing.text.pop();
                        editing.error = None;
                    }
                }
                KeyCode::Char(c) => {
                    if let Some(editing) = app.point_page.editing.as_mut() {
                        editing.text.push(c);
                        editing.error = None;
                    }
                }
                _ => {}
            }
            return None;
        }
        let rows = app
            .point_page
            .entry
            .clone()
            .map(|entry| {
                point_page::build_rows(
                    app,
                    &entry,
                    &app.point_page.value_key,
                    std::time::Instant::now(),
                )
                .len()
            })
            .unwrap_or(0);
        let last = rows.saturating_sub(1);
        match key.code {
            KeyCode::Esc | KeyCode::Char('i') => point_page::close(app),
            KeyCode::Char('q') => app.quit = true,
            KeyCode::Up | KeyCode::Char('k') => {
                app.point_page.selected = app.point_page.selected.saturating_sub(1);
            }
            KeyCode::Down | KeyCode::Char('j') => {
                app.point_page.selected = (app.point_page.selected + 1).min(last);
            }
            KeyCode::Home => app.point_page.selected = 0,
            KeyCode::End => app.point_page.selected = last,
            KeyCode::PageUp => {
                app.point_page.selected = app.point_page.selected.saturating_sub(10);
            }
            KeyCode::PageDown => {
                app.point_page.selected = (app.point_page.selected + 10).min(last);
            }
            KeyCode::Enter => point_page::start_edit(app),
            _ => {}
        }
        return None;
    }

    // 结构字段选择面板：模态，按键先归面板。
    if app.struct_write_panel {
        let rows = app.struct_write_fields.len() + 1;
        match key.code {
            KeyCode::Esc => {
                app.struct_write_panel = false;
                app.struct_write_fields.clear();
                app.struct_write_selected = 0;
                app.log("Write cancelled");
            }
            KeyCode::Up | KeyCode::Char('k') => {
                app.struct_write_selected = app.struct_write_selected.saturating_sub(1);
            }
            KeyCode::Down | KeyCode::Char('j') => {
                app.struct_write_selected = (app.struct_write_selected + 1).min(rows - 1);
            }
            KeyCode::Enter => {
                let selected = app.struct_write_selected;
                let fields = std::mem::take(&mut app.struct_write_fields);
                app.struct_write_panel = false;
                app.struct_write_selected = 0;
                if selected == 0 {
                    // 首行：保留原有整值 JSON 写入。
                    app.input = Some(InputMode::Write(String::new()));
                } else if let Some(field) = fields.get(selected - 1).cloned() {
                    let entry = app.selected_entry().cloned();
                    let text = entry
                        .as_ref()
                        .and_then(|entry| {
                            let live = app.values.get(&entry.name)?;
                            let value = live.value.as_deref()?;
                            comm_opcua::client::struct_field_display_from_json(value, &field)
                        })
                        .unwrap_or_default();
                    app.input = Some(InputMode::StructField { field, text });
                }
            }
            _ => {}
        }
        return None;
    }

    // 批量读取面板：方向键与空格归面板，Enter 读取勾选点位。
    if app.batch_panel {
        let count = app.batch_points.len();
        match key.code {
            KeyCode::Esc | KeyCode::Char('b') => {
                app.batch_panel = false;
                app.log("Batch read cancelled");
            }
            KeyCode::Up | KeyCode::Char('k') => {
                app.batch_cursor = app.batch_cursor.saturating_sub(1);
            }
            KeyCode::Down | KeyCode::Char('j') => {
                app.batch_cursor = (app.batch_cursor + 1).min(count.saturating_sub(1));
            }
            KeyCode::Home => app.batch_cursor = 0,
            KeyCode::End => app.batch_cursor = count.saturating_sub(1),
            KeyCode::PageUp => app.batch_cursor = app.batch_cursor.saturating_sub(10),
            KeyCode::PageDown => {
                app.batch_cursor = (app.batch_cursor + 10).min(count.saturating_sub(1))
            }
            KeyCode::Char(' ') => {
                if !app.batch_selected.remove(&app.batch_cursor) {
                    app.batch_selected.insert(app.batch_cursor);
                }
            }
            KeyCode::Char('a') => app.batch_selected = (0..count).collect(),
            KeyCode::Char('n') => app.batch_selected.clear(),
            KeyCode::Enter => {
                let picks = app.batch_picks();
                if picks.is_empty() {
                    app.log("Batch read: no points selected");
                } else {
                    app.batch_panel = false;
                    return Some(Command::ReadVisible(picks));
                }
            }
            _ => {}
        }
        return None;
    }

    // Events 面板：e 打开/关闭；聚焦后方向键只动事件列表，不穿透到节点树。
    // Server TUI 不走这里：F1 首页日志恒聚焦、F2 无日志面板（只有一行最近日志），
    // 完整日志统一按 F1 看，e 在服务端两页都不切换焦点。
    if key.code == KeyCode::Char('e') {
        if !app.server_monitor {
            app.toggle_event_focus();
        }
        return None;
    }
    if app.event_focus {
        // 日志页签：↑/Home/PgUp 往更早翻，↓/End/PgDn 往更新翻，回到 0 恢复跟随最新。
        let logs_tab = app.event_tab == EventPaneTab::Logs;
        match key.code {
            KeyCode::Esc => {
                // Overview 首页保持日志聚焦；Esc 不退出焦点（切页用 F1/F2）。
                if !(app.server_monitor && app.server_page == ServerPage::Overview) {
                    app.toggle_event_focus();
                }
            }
            KeyCode::Char('q') => app.quit = true,
            KeyCode::Tab | KeyCode::Char('t') => app.cycle_event_tab(),
            KeyCode::Up | KeyCode::Char('k') => {
                if logs_tab {
                    app.scroll_logs_up(1);
                } else {
                    app.event_selected = app.event_selected.saturating_sub(1);
                }
            }
            KeyCode::Down | KeyCode::Char('j') => {
                if logs_tab {
                    app.scroll_logs_down(1);
                } else {
                    let last = app.events.len().saturating_sub(1);
                    app.event_selected = (app.event_selected + 1).min(last);
                }
            }
            KeyCode::Home => {
                if logs_tab {
                    app.scroll_logs_top();
                } else {
                    app.event_selected = 0;
                }
            }
            KeyCode::End => {
                if logs_tab {
                    app.scroll_logs_bottom();
                } else {
                    app.event_selected = app.events.len().saturating_sub(1);
                }
            }
            KeyCode::PageUp => {
                if logs_tab {
                    app.scroll_logs_up(10);
                } else {
                    app.event_selected = app.event_selected.saturating_sub(10);
                }
            }
            KeyCode::PageDown => {
                if logs_tab {
                    app.scroll_logs_down(10);
                } else {
                    let last = app.events.len().saturating_sub(1);
                    app.event_selected = (app.event_selected + 10).min(last);
                }
            }
            KeyCode::Char('x') => {
                if logs_tab {
                    app.clear_logs();
                    app.log("Logs cleared");
                } else {
                    app.clear_events();
                    app.log("Event queue cleared");
                }
            }
            _ => {}
        }
        return None;
    }

    // 分组面板获得焦点时，按键全部归面板使用。
    if app.group_panel {
        let rows = app.groups.len() + 1;
        match key.code {
            KeyCode::Char('q') => app.quit = true,
            KeyCode::Esc | KeyCode::Char('g') => {
                app.group_panel = false;
                app.active_group = None;
            }
            KeyCode::Char('n') => {
                app.input = Some(InputMode::GroupName(String::new()));
            }
            KeyCode::Up | KeyCode::Char('k') => {
                app.group_selected = app.group_selected.saturating_sub(1);
            }
            KeyCode::Down | KeyCode::Char('j') => {
                app.group_selected = (app.group_selected + 1).min(rows.saturating_sub(1));
            }
            KeyCode::Enter => {
                // 分组模式下一个点位都没选时不要重建空订阅（空订阅会立即结束会话）。
                if !app.subscribe_all
                    && app
                        .subscription_filter()
                        .is_some_and(|points| points.is_empty())
                {
                    app.log("No points selected: add points with Space before applying");
                    return None;
                }
                app.group_panel = false;
                app.active_group = None;
                // 视图切换放到订阅重建成功之后，失败时保持当前节点树。
                return Some(Command::ApplyGroups);
            }
            KeyCode::Char(' ') => {
                if app.group_selected == 0 {
                    app.subscribe_all = true;
                    app.watch_empty = false;
                    // 「全量」与分组勾选互斥：清掉分组勾选，避免面板同时显示两组对勾。
                    for group in &mut app.groups {
                        group.enabled = false;
                    }
                    app.log("Subscription scope: all points");
                } else if let Some(group) = app.groups.get_mut(app.group_selected - 1) {
                    group.enabled = !group.enabled;
                    let name = group.name.clone();
                    let enabled = group.enabled;
                    app.subscribe_all = false;
                    app.watch_empty = false;
                    app.log(format!(
                        "Watch view '{name}' {}",
                        if enabled { "enabled" } else { "disabled" }
                    ));
                }
            }
            KeyCode::Char('X') => {
                app.clear_watch();
                return Some(Command::ApplyGroups);
            }
            KeyCode::Char('A') => {
                app.restore_all_points();
                return Some(Command::ApplyGroups);
            }
            KeyCode::Char('1') => {
                app.set_browse_mode(BrowseMode::Objects);
                return Some(Command::BrowseRoot(BrowseRoot::Standard(85)));
            }
            KeyCode::Char('2') => {
                app.set_browse_mode(BrowseMode::Views);
                return Some(Command::BrowseRoot(BrowseRoot::Standard(87)));
            }
            KeyCode::Char('3') => {
                app.set_browse_mode(BrowseMode::Watch);
                return None;
            }
            KeyCode::Char('x') if app.group_selected > 0 => {
                let index = app.group_selected - 1;
                let removed = app.groups.remove(index);
                app.group_selected = app.group_selected.saturating_sub(1);
                app.active_group = None;
                if app.groups.is_empty() {
                    app.subscribe_all = true;
                    // 没有分组就回到全量树，避免面板关闭后残留分组视图。
                    app.group_view = false;
                    app.rebuild_view();
                }
                app.log(format!("Watch view '{}' removed", removed.name));
            }
            _ => {}
        }
        return None;
    }

    // Server TUI F2：组服务端 View 页面，节点树 Space 勾选成员，s 写回 points.toml。
    if app.server_monitor && app.server_page == ServerPage::Views {
        return handle_server_views_key(app, key);
    }

    // 发现列表获得焦点时，方向键/Enter 归它用，节点树暂不响应。
    if app.discovery_focus && !app.devices.is_empty() {
        let count = app.devices.len();
        match key.code {
            KeyCode::Char('q') => app.quit = true,
            KeyCode::Char('d') => return Some(Command::Scan),
            KeyCode::Char('m') => return Some(Command::Mdns),
            KeyCode::Char('l') => return Some(Command::Lds),
            KeyCode::Char('g') if !app.server_monitor => {
                if app.active_group.is_some() {
                    app.active_group = None;
                    app.group_panel = true;
                } else if app.groups.is_empty() {
                    app.input = Some(InputMode::GroupName(String::new()));
                } else {
                    app.group_panel = true;
                }
            }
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
                    // 选定即收起面板，但设备列表保留（会话内可 Tab 重新打开）。
                    app.discovery_focus = false;
                    app.discovery_dismissed = true;
                    app.discovery_summary = None;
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
        KeyCode::Char('[') | KeyCode::Char(']')
            if app.server_monitor && app.server_page == ServerPage::ViewData =>
        {
            let count = app.saved_views().len();
            if count == 0 {
                app.log("No server View configured; press F2 to group points into a View");
                return None;
            }
            let current = app
                .active_view
                .as_deref()
                .and_then(|id| app.saved_views().iter().position(|view| view.id == id))
                .unwrap_or(0) as isize;
            let delta = if key.code == KeyCode::Char(']') {
                1
            } else {
                -1
            };
            let next = (current + delta).rem_euclid(count as isize) as usize;
            let (id, label) = {
                let view = &app.saved_views()[next];
                (view.id.clone(), view.display_name.clone())
            };
            if app.active_view.as_deref() == Some(id.as_str()) {
                return None;
            }
            app.active_view = Some(id);
            app.rebuild_server_view_tree();
            app.log(format!("View: {label} ({}/{})", next + 1, count));
            return Some(Command::ApplyServerViewScope);
        }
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
            // 新建分组后进入勾选模式：Space 把当前节点（或整棵子树）加入该分组。
            if let Some(index) = app.active_group {
                let selected = app.visible.get(app.selected).copied();
                match selected.and_then(|selected| app.toggle_group_subtree(selected)) {
                    Some((added, count)) => {
                        let name = app.groups[index].name.clone();
                        app.log(format!(
                            "{} {count} point(s) {} watch view '{name}'",
                            if added { "Added" } else { "Removed" },
                            if added { "to" } else { "from" }
                        ));
                    }
                    None => app.log("Selected node has no assignable points"),
                }
            } else {
                app.toggle_selected_collapse();
            }
        }
        KeyCode::Esc if app.active_group.is_some() => {
            app.active_group = None;
            app.log("Watch view selection finished; press g to apply");
        }
        KeyCode::Char('/') => {
            app.input = Some(InputMode::Filter(app.filter.clone().unwrap_or_default()));
            app.refresh_visible();
        }
        KeyCode::Char('r') => {
            if let Some(e) = app.selected_entry()
                && !matches!(e.data_type.as_str(), "Object" | "Group" | "Method")
            {
                return Some(Command::Read(e.name.clone(), e.node_id.clone()));
            }
        }
        KeyCode::Char('R') => {
            let points = app.readable_visible();
            if points.is_empty() {
                app.log("No readable points in current view");
                return None;
            }
            return Some(Command::ReadVisible(points));
        }
        KeyCode::Char('b') => {
            if !app.open_batch_panel() {
                app.log("No readable points in current view");
            }
        }
        KeyCode::Char('p') => return Some(Command::CyclePublishInterval),
        KeyCode::Char('d') => return Some(Command::Scan),
        KeyCode::Tab if !app.devices.is_empty() => {
            app.discovery_focus = true;
            app.discovery_dismissed = false;
        }
        KeyCode::Char('a') => {
            app.input = Some(InputMode::Device(String::new()));
        }
        KeyCode::Char('m') => return Some(Command::Mdns),
        KeyCode::Char('l') => return Some(Command::Lds),
        KeyCode::Char('1') if !app.server_monitor => {
            app.set_browse_mode(BrowseMode::Objects);
            return Some(Command::BrowseRoot(BrowseRoot::Standard(85)));
        }
        KeyCode::Char('2') if !app.server_monitor => {
            app.set_browse_mode(BrowseMode::Views);
            return Some(Command::BrowseRoot(BrowseRoot::Standard(87)));
        }
        KeyCode::Char('3') if !app.server_monitor => {
            app.set_browse_mode(BrowseMode::Watch);
        }
        KeyCode::Char('v') if !app.server_monitor && !app.groups.is_empty() => {
            if app.subscribe_all {
                app.log("Select a group scope (g) before grouped view");
            } else {
                app.group_view = !app.group_view;
                app.rebuild_view();
                app.log(if app.group_view {
                    "View: grouped"
                } else {
                    "View: browse tree"
                });
            }
        }
        KeyCode::Char('X') if !app.server_monitor => {
            // 清空当前监听集合，但保留连接与 Browse 树；A 恢复 All points。
            app.clear_watch();
            return Some(Command::ApplyGroups);
        }
        KeyCode::Char('A') if !app.server_monitor => {
            app.restore_all_points();
            return Some(Command::ApplyGroups);
        }
        KeyCode::Char('g') if !app.server_monitor => {
            app.set_browse_mode(BrowseMode::Watch);
            if app.active_group.is_some() {
                app.active_group = None;
                app.group_panel = true;
            } else if app.groups.is_empty() {
                app.input = Some(InputMode::GroupName(String::new()));
            } else {
                app.group_panel = true;
            }
        }
        // c: 方法节点调用；m 已被 mDNS 占用，这里用 Call 的首字母。
        KeyCode::Char('c') => {
            if !app.connected {
                app.log("Not connected");
                return None;
            }
            let entry = app.selected_entry().cloned()?;
            if entry.data_type != "Method" {
                app.log("Only method nodes can be called");
                return None;
            }
            let Some(object_id) = parent_object_id(app, &entry.name) else {
                app.log(format!(
                    "Cannot resolve parent object for method {}; re-browse the tree",
                    entry.name
                ));
                return None;
            };
            return Some(Command::PrepareCall {
                name: entry.name,
                object_id,
                method_id: entry.node_id,
            });
        }
        KeyCode::Char('i') => point_page::open_for_selected(app),
        KeyCode::Char('s') if !app.server_monitor => {
            let snapshot = app.subscription_diagnostics.clone();
            app.subscription_panel.open_panel(snapshot.as_ref());
        }
        KeyCode::Char('w') => {
            if let Some(e) = app.selected_entry() {
                if e.writable && app.connected {
                    if let Some(schema) = e.metadata.struct_schema.as_ref() {
                        // 结构点位：先选整值或某个字段，再做二次确认。
                        app.struct_write_fields = schema
                            .fields
                            .iter()
                            .map(|field| field.name.clone())
                            .collect();
                        app.struct_write_selected = 0;
                        app.struct_write_panel = true;
                    } else {
                        app.input = Some(InputMode::Write(String::new()));
                    }
                } else {
                    app.log("Selected node is read-only or disconnected");
                }
            }
        }
        // View 节点没有 DataType，和对象一样落在 "Object" 分支里，这里一并放行。
        KeyCode::Char('o') if !app.server_monitor => {
            if let Some(e) = app.selected_entry() {
                if e.data_type == "Object" {
                    return Some(Command::BrowseRoot(BrowseRoot::Node {
                        node_id: e.node_id.clone(),
                        label: e.name.clone(),
                    }));
                }
                app.log("Only objects/views can be a browse root");
            }
        }
        KeyCode::Backspace if !app.server_monitor && !app.browse_root_history.is_empty() => {
            return Some(Command::BrowseRootBack);
        }
        _ => {}
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::{Entry, PendingCall};
    use comm_opcua::client::MethodArgument;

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
                node_id: NodeRef::string(1, name),
                data_type: "Double".into(),
                writable: *writable,
                metadata: Default::default(),
            })
            .collect();
        app.browse_entries = app.entries.clone();
        app.refresh_visible();
        app
    }

    #[test]
    fn server_overview_log_scrolls_with_keys_and_clears_only_logs() {
        let mut app = App::new();
        app.server_monitor = true;
        // F1 首页日志恒聚焦，方向键直接滚动，无需先按 e。
        app.set_server_page(ServerPage::Overview);
        app.event_tab = EventPaneTab::Logs;
        for i in 0..20 {
            app.log(format!("line-{i}"));
        }

        assert!(app.event_focus);
        assert_eq!(app.log_scroll, 0);

        handle_key(&mut app, key(KeyCode::Up));
        assert_eq!(app.log_scroll, 1);
        handle_key(&mut app, key(KeyCode::PageUp));
        assert_eq!(app.log_scroll, 11);
        handle_key(&mut app, key(KeyCode::Down));
        assert_eq!(app.log_scroll, 10);
        handle_key(&mut app, key(KeyCode::End));
        assert_eq!(app.log_scroll, 0);
        handle_key(&mut app, key(KeyCode::Home));
        assert_eq!(app.log_scroll, 19);
        handle_key(&mut app, key(KeyCode::PageDown));
        assert_eq!(app.log_scroll, 9);

        handle_key(&mut app, key(KeyCode::Char('x')));
        assert_eq!(app.logs, vec!["Logs cleared".to_owned()]);
        assert_eq!(app.log_scroll, 0);
    }

    #[test]
    fn server_f1_f2_switch_pages_and_overview_log_always_focused() {
        let mut app = App::new();
        app.server_monitor = true;
        app.set_server_page(ServerPage::Overview);
        for i in 0..20 {
            app.log(format!("line-{i}"));
        }
        // Overview 首页日志恒聚焦：方向键直接滚动，无需先按 e。
        assert!(app.event_focus);
        handle_key(&mut app, key(KeyCode::Up));
        assert_eq!(app.log_scroll, 1);
        // e/Esc 在首页不退出焦点；i 等树导航键被吞掉，不会打开 Point page。
        handle_key(&mut app, key(KeyCode::Char('e')));
        assert!(app.event_focus);
        handle_key(&mut app, key(KeyCode::Esc));
        assert!(app.event_focus);
        handle_key(&mut app, key(KeyCode::Char('i')));
        assert!(!app.point_page.open);
        // F2 切到 Views 组 View 页，恢复树导航（焦点释放）。
        handle_key(&mut app, key(KeyCode::F(2)));
        assert_eq!(app.server_page, ServerPage::Views);
        assert!(!app.event_focus);
        // F2 没有日志面板：e 不再聚焦日志，方向键用于节点树而不是滚日志。
        let before_logs = app.logs.clone();
        handle_key(&mut app, key(KeyCode::Char('e')));
        assert!(!app.event_focus);
        handle_key(&mut app, key(KeyCode::Up));
        assert_eq!(app.log_scroll, 0);
        assert_eq!(app.logs, before_logs);
        // F3 切到单 View 数据页，仍然保持树导航且不把 e 当日志焦点。
        handle_key(&mut app, key(KeyCode::F(3)));
        assert_eq!(app.server_page, ServerPage::ViewData);
        assert!(!app.event_focus);
        handle_key(&mut app, key(KeyCode::Char('e')));
        assert!(!app.event_focus);
        // F1 回到首页，日志重新聚焦并停在 Logs 页签。
        handle_key(&mut app, key(KeyCode::F(1)));
        assert_eq!(app.server_page, ServerPage::Overview);
        assert!(app.event_focus);
        assert_eq!(app.event_tab, EventPaneTab::Logs);
    }

    #[test]
    fn group_creation_then_space_assignment_then_apply() {
        let mut app = app_with(&[
            ("Process", true),
            ("Process.Temperature", true),
            ("Process.SetCounter", false),
        ]);
        app.entries[0].data_type = "Object".into();
        app.entries[1].depth = 1;
        app.entries[2].depth = 1;
        app.entries[2].data_type = "Method".into();
        app.browse_entries = app.entries.clone();
        app.refresh_visible();

        handle_key(&mut app, key(KeyCode::Char('g')));
        let Some(InputMode::GroupName(mut text)) = app.input.take() else {
            panic!("g 应进入分组名输入");
        };
        text.push_str("line1");
        app.input = Some(InputMode::GroupName(text));
        handle_key(&mut app, key(KeyCode::Enter));

        assert_eq!(app.groups.len(), 1);
        assert_eq!(app.groups[0].name, "line1");
        assert_eq!(app.active_group, Some(0));
        assert!(!app.subscribe_all);

        // 选中 Process 对象，Space 把整棵子树加入分组。
        app.selected = 0;
        assert!(handle_key(&mut app, key(KeyCode::Char(' '))).is_none());
        assert_eq!(app.groups[0].points.len(), 1);
        assert!(app.groups[0].points.contains("Process.Temperature"));
        assert!(!app.groups[0].points.contains("Process.SetCounter"));

        // g 打开面板，Enter 应用分组订阅。
        handle_key(&mut app, key(KeyCode::Char('g')));
        assert!(app.group_panel);
        assert!(matches!(
            handle_key(&mut app, key(KeyCode::Enter)),
            Some(Command::ApplyGroups)
        ));
        assert!(!app.group_panel);
        // 视图切换由 Runtime 在订阅重建成功后执行，输入层不再提前改树。
        assert!(!app.group_view);
        app.show_scope_view();
        assert!(app.group_view, "订阅成功后才切到按组视图");
        assert_eq!(app.entries[0].name, "[line1]");
        assert_eq!(app.entries[1].name, "Process.Temperature");
        assert_eq!(app.entries[1].depth, 1);

        // 删除最后一个分组：回到全量范围且恢复 Browse 树。
        handle_key(&mut app, key(KeyCode::Char('g')));
        app.group_selected = 1;
        handle_key(&mut app, key(KeyCode::Char('x')));
        assert!(app.groups.is_empty());
        assert!(app.subscribe_all);
        assert!(!app.group_view);
        assert_eq!(app.entries[0].name, "Process");
        assert!(
            app.entries
                .iter()
                .all(|entry| entry.depth == 0 || entry.depth == 1)
        );
    }

    #[test]
    fn shift_r_reads_all_visible_points() {
        let mut app = app_with(&[
            ("Process", true),
            ("Process.Temperature", true),
            ("Process.SetCounter", false),
        ]);
        app.entries[0].data_type = "Object".into();
        app.entries[2].data_type = "Method".into();
        app.browse_entries = app.entries.clone();
        app.refresh_visible();

        match handle_key(&mut app, key(KeyCode::Char('R'))) {
            Some(Command::ReadVisible(points)) => {
                assert_eq!(points.len(), 1);
                assert_eq!(points[0].0, "Process.Temperature");
            }
            _ => panic!("R 应返回批量读取"),
        }

        // 视图里没有可读点位时不发请求，只记一条日志。
        app.entries.clear();
        app.browse_entries.clear();
        app.refresh_visible();
        assert!(handle_key(&mut app, key(KeyCode::Char('R'))).is_none());
    }

    #[test]
    fn batch_panel_reads_only_selected_points() {
        let mut app = app_with(&[
            ("Process", true),
            ("Process.Temperature", true),
            ("Process.Pressure", true),
        ]);
        app.entries[0].data_type = "Object".into();
        app.browse_entries = app.entries.clone();
        app.refresh_visible();

        assert!(handle_key(&mut app, key(KeyCode::Char('b'))).is_none());
        assert!(app.batch_panel);
        assert_eq!(app.batch_points.len(), 2);
        assert_eq!(app.batch_selected.len(), 2);

        // 默认选中第一项（Temperature），空格取消后只读 Pressure。
        assert!(handle_key(&mut app, key(KeyCode::Char(' '))).is_none());
        assert_eq!(app.batch_selected.len(), 1);
        match handle_key(&mut app, key(KeyCode::Enter)) {
            Some(Command::ReadVisible(points)) => {
                assert_eq!(points.len(), 1);
                assert_eq!(points[0].0, "Process.Pressure");
            }
            _ => panic!("Enter 应返回勾选点位的批量读取"),
        }
        assert!(!app.batch_panel);
    }

    #[test]
    fn batch_panel_does_not_open_without_readable_points() {
        let mut app = app_with(&[("Process", true)]);
        app.entries[0].data_type = "Object".into();
        app.browse_entries = app.entries.clone();
        app.refresh_visible();

        assert!(handle_key(&mut app, key(KeyCode::Char('b'))).is_none());
        assert!(!app.batch_panel);
    }

    #[test]
    fn p_requests_publish_interval_cycle() {
        let mut app = app_with(&[("Process.Temperature", true)]);

        assert!(matches!(
            handle_key(&mut app, key(KeyCode::Char('p'))),
            Some(Command::CyclePublishInterval)
        ));
    }

    #[test]
    fn group_panel_does_not_start_lan_scan() {
        // 面板是模态的：d 在节点树上才触发扫描，面板里按 d 不应发起网络探测。
        let mut app = App::new();
        app.group_panel = true;
        assert!(handle_key(&mut app, key(KeyCode::Char('d'))).is_none());
        assert!(!app.scan_running);
    }

    #[test]
    fn clear_and_restore_all_points_keys_request_scope_apply() {
        let mut app = app_with(&[("Temperature", true), ("Pressure", false)]);
        assert!(app.subscription_filter().is_none());

        assert!(matches!(
            handle_key(&mut app, key(KeyCode::Char('X'))),
            Some(Command::ApplyGroups)
        ));
        assert!(app.watch_empty);
        assert_eq!(app.subscription_filter(), Some(Vec::new()));
        assert_eq!(app.group_summary(), "Empty (0 pts)");
        assert_eq!(app.entries.len(), 2, "清空后仍保留 Browse 树");

        assert!(matches!(
            handle_key(&mut app, key(KeyCode::Char('A'))),
            Some(Command::ApplyGroups)
        ));
        assert!(!app.watch_empty);
        assert!(app.subscription_filter().is_none());
        assert_eq!(app.group_summary(), "All points");
    }

    #[test]
    fn number_keys_request_objects_views_and_watch() {
        let mut app = app_with(&[("Temperature", true)]);

        assert!(matches!(
            handle_key(&mut app, key(KeyCode::Char('2'))),
            Some(Command::BrowseRoot(BrowseRoot::Standard(87)))
        ));
        assert_eq!(app.browse_mode, BrowseMode::Views);

        assert!(matches!(
            handle_key(&mut app, key(KeyCode::Char('1'))),
            Some(Command::BrowseRoot(BrowseRoot::Standard(85)))
        ));
        assert_eq!(app.browse_mode, BrowseMode::Objects);

        assert!(handle_key(&mut app, key(KeyCode::Char('3'))).is_none());
        assert_eq!(app.browse_mode, BrowseMode::Watch);
        assert!(app.group_panel);
    }

    #[test]
    fn watch_panel_all_points_exits_empty() {
        let mut app = app_with(&[("Temperature", true)]);
        app.clear_watch();
        app.group_panel = true;
        app.group_selected = 0;

        assert!(handle_key(&mut app, key(KeyCode::Char(' '))).is_none());
        assert!(!app.watch_empty);
        assert!(app.subscribe_all);
        assert!(app.subscription_filter().is_none());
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

    fn struct_schema() -> comm_opcua::client::StructSchema {
        use comm_opcua::client::{StructFieldKind, StructFieldMeta, StructSchema};
        StructSchema {
            fields: vec![
                StructFieldMeta {
                    name: "Kp".into(),
                    kind: StructFieldKind::Double,
                    enum_values: Vec::new(),
                    type_id: None,
                    structure: None,
                    optional: false,
                },
                StructFieldMeta {
                    name: "Name".into(),
                    kind: StructFieldKind::String,
                    enum_values: Vec::new(),
                    type_id: None,
                    structure: None,
                    optional: false,
                },
            ],
            type_id: Some(NodeRef::string(1, "PidParam")),
            encoding_id: Some(NodeRef::string(1, "PidParam__Encoding_DefaultBinary")),
        }
    }

    fn app_with_struct_point() -> App {
        let mut app = app_with(&[("Process.Pid", true)]);
        app.entries[0].metadata.struct_schema = Some(struct_schema());
        app.browse_entries = app.entries.clone();
        app.values.insert(
            "Process.Pid".into(),
            crate::state::LiveValue::new(
                Some(r#"{"Kp":1.0,"Name":"pid-1"}"#.into()),
                comm_core::PointQuality::Good,
            ),
        );
        app
    }

    #[test]
    fn struct_point_write_opens_field_panel_and_commits_field() {
        let mut app = app_with_struct_point();
        assert!(handle_key(&mut app, key(KeyCode::Char('w'))).is_none());
        assert!(app.struct_write_panel, "结构点位按 w 应先开字段面板");
        assert_eq!(
            app.struct_write_fields,
            vec!["Kp".to_owned(), "Name".to_owned()]
        );
        assert!(app.input.is_none());
        assert_eq!(app.struct_write_selected, 0);

        // 首行是整值 JSON；下移选到 Kp。
        handle_key(&mut app, key(KeyCode::Down));
        assert_eq!(app.struct_write_selected, 1);
        handle_key(&mut app, key(KeyCode::Enter));
        assert!(!app.struct_write_panel);
        let Some(InputMode::StructField { field, text }) = app.input.clone() else {
            panic!("字段行应进入 StructField 输入");
        };
        assert_eq!(field, "Kp");
        assert_eq!(text, "1.0", "输入框应预填当前字段值");

        // 清空预填再输入 2.5。
        for _ in 0..3 {
            handle_key(&mut app, key(KeyCode::Backspace));
        }
        for c in "2.5".chars() {
            handle_key(&mut app, key(KeyCode::Char(c)));
        }
        handle_key(&mut app, key(KeyCode::Enter));
        let pending = app.pending_write.as_ref().expect("应进入二次确认");
        assert_eq!(pending.name, "Process.Pid");
        assert_eq!(pending.field.as_deref(), Some("Kp"));
        assert_eq!(pending.value, "2.5");

        // 非 y 取消。
        assert!(handle_key(&mut app, key(KeyCode::Char('x'))).is_none());
        assert!(app.pending_write.is_none());

        // 重新走一遍并用 y 提交。
        handle_key(&mut app, key(KeyCode::Char('w')));
        handle_key(&mut app, key(KeyCode::Down));
        handle_key(&mut app, key(KeyCode::Enter));
        for _ in 0..3 {
            handle_key(&mut app, key(KeyCode::Backspace));
        }
        for c in "2.5".chars() {
            handle_key(&mut app, key(KeyCode::Char(c)));
        }
        handle_key(&mut app, key(KeyCode::Enter));
        let command = handle_key(&mut app, key(KeyCode::Char('y')));
        assert!(matches!(
            command,
            Some(Command::WriteStructField(name, _, field, value))
                if name == "Process.Pid" && field == "Kp" && value == "2.5"
        ));
    }

    #[test]
    fn struct_panel_first_row_keeps_whole_value_write_and_esc_cancels() {
        let mut app = app_with_struct_point();
        handle_key(&mut app, key(KeyCode::Char('w')));
        assert!(app.struct_write_panel);
        handle_key(&mut app, key(KeyCode::Enter)); // 第 0 行：整值 JSON
        assert!(!app.struct_write_panel);
        assert!(matches!(
            app.input,
            Some(InputMode::Write(ref text)) if text.is_empty()
        ));
        for c in r#"{"Kp":3.0,"Name":"n"}"#.chars() {
            handle_key(&mut app, key(KeyCode::Char(c)));
        }
        handle_key(&mut app, key(KeyCode::Enter));
        let command = handle_key(&mut app, key(KeyCode::Char('y')));
        assert!(matches!(
            command,
            Some(Command::Write(name, _, value))
                if name == "Process.Pid" && value.contains(r#""Kp":3.0"#)
        ));

        // Esc 关闭面板，不写、不进输入。
        handle_key(&mut app, key(KeyCode::Char('w')));
        handle_key(&mut app, key(KeyCode::Down));
        handle_key(&mut app, key(KeyCode::Esc));
        assert!(!app.struct_write_panel);
        assert!(app.input.is_none());
        assert!(app.pending_write.is_none());
    }

    #[test]
    fn struct_field_input_prefills_string_and_non_struct_write_stays_whole() {
        let mut app = app_with_struct_point();
        handle_key(&mut app, key(KeyCode::Char('w')));
        handle_key(&mut app, key(KeyCode::Down));
        handle_key(&mut app, key(KeyCode::Down));
        handle_key(&mut app, key(KeyCode::Enter));
        let Some(InputMode::StructField { field, text }) = app.input.clone() else {
            panic!("字段行应进入 StructField 输入");
        };
        assert_eq!(field, "Name");
        assert_eq!(text, "pid-1", "字符串字段预填原文（不带引号）");
        handle_key(&mut app, key(KeyCode::Esc));
        assert!(app.input.is_none());

        // 非结构点位：w 仍然直接进整值输入，不开面板。
        let mut plain = app_with(&[("Temperature", true)]);
        handle_key(&mut plain, key(KeyCode::Char('w')));
        assert!(!plain.struct_write_panel);
        assert!(matches!(
            plain.input,
            Some(InputMode::Write(ref text)) if text.is_empty()
        ));
    }

    #[test]
    fn method_call_requires_parent_and_explicit_confirmation() {
        let mut app = App::new();
        app.connected = true;
        app.entries = vec![
            Entry {
                name: "Process".into(),
                depth: 0,
                node_id: NodeRef::string(1, "Process"),
                data_type: "Object".into(),
                writable: false,
                metadata: Default::default(),
            },
            Entry {
                name: "Process.SetCounter".into(),
                depth: 1,
                node_id: NodeRef::string(1, "SetCounter"),
                data_type: "Method".into(),
                writable: false,
                metadata: Default::default(),
            },
        ];
        app.browse_entries = app.entries.clone();
        app.refresh_visible();
        app.selected = 1;

        let command = handle_key(&mut app, key(KeyCode::Char('c')));
        assert!(matches!(
            command,
            Some(Command::PrepareCall { name, ref object_id, ref method_id })
                if name == "Process.SetCounter"
                    && *object_id == NodeRef::string(1, "Process")
                    && *method_id == NodeRef::string(1, "SetCounter")
        ));

        // 模拟 Runtime 读完 InputArguments 后进入参数输入阶段。
        app.pending_call = Some(PendingCall {
            name: "Process.SetCounter".into(),
            object_id: NodeRef::string(1, "Process"),
            method_id: NodeRef::string(1, "SetCounter"),
            arguments: vec![MethodArgument {
                name: "Value".into(),
                data_type: NodeRef::ns0(7),
                value_rank: -1,
            }],
            values: MethodValues::default(),
        });
        app.input = Some(InputMode::MethodArgs(String::new()));
        for c in "42".chars() {
            assert!(handle_key(&mut app, key(KeyCode::Char(c))).is_none());
        }
        assert!(handle_key(&mut app, key(KeyCode::Enter)).is_none());
        assert!(app.input.is_none());
        assert_eq!(app.pending_call.as_ref().unwrap().values.text(), "42");

        let command = handle_key(&mut app, key(KeyCode::Char('y')));
        assert!(matches!(
            command,
            Some(Command::Call { name, arguments, .. })
                if name == "Process.SetCounter" && arguments.len() == 1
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
                node_id: NodeRef::string(1, "Process"),
                data_type: "Object".into(),
                writable: false,
                metadata: Default::default(),
            },
            Entry {
                name: "Temperature".into(),
                depth: 1,
                node_id: NodeRef::string(1, "Temperature"),
                data_type: "Double".into(),
                writable: true,
                metadata: Default::default(),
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
                group: "None".into(),
                endpoint: (*endpoint).into(),
                detail: "3ms".into(),
                source: DeviceSource::Scan,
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
        assert_eq!(app.devices.len(), 2, "选定只收起面板，会话设备列表保留");
        assert!(app.discovery_dismissed, "选定后面板应收起");
        assert!(app.discovery_summary.is_none());
        assert!(app.scan_error.is_none());
    }

    #[test]
    fn m_key_requests_mdns_browse() {
        let mut app = App::new();
        assert!(matches!(
            handle_key(&mut app, key(KeyCode::Char('m'))),
            Some(Command::Mdns)
        ));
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
        // IPv6：必须输出带方括号的端点，裸地址按默认端口补齐。
        assert_eq!(
            normalize_endpoint("[2001:db8::1]:8840").as_deref(),
            Some("opc.tcp://[2001:db8::1]:8840")
        );
        assert_eq!(
            normalize_endpoint("2001:db8::1").as_deref(),
            Some("opc.tcp://[2001:db8::1]:4840")
        );
        assert_eq!(
            normalize_endpoint("[::1]").as_deref(),
            Some("opc.tcp://[::1]:4840")
        );
        assert_eq!(normalize_endpoint("[::1]:bad"), None);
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
        assert_eq!(app.devices[0].group, "Manual");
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
                node_id: NodeRef::string(1, "Process"),
                data_type: "Object".into(),
                writable: false,
                metadata: Default::default(),
            },
            Entry {
                name: "Temperature".into(),
                depth: 1,
                node_id: NodeRef::string(1, "Temperature"),
                data_type: "Double".into(),
                writable: true,
                metadata: Default::default(),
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

    #[test]
    fn o_key_uses_selected_object_as_browse_root() {
        let mut app = app_with(&[("ProcessView", false), ("Temperature", true)]);
        app.entries[0].data_type = "Object".into();
        app.browse_entries = app.entries.clone();
        app.refresh_visible();

        app.selected = 0;
        match handle_key(&mut app, key(KeyCode::Char('o'))) {
            Some(Command::BrowseRoot(BrowseRoot::Node { node_id, label })) => {
                assert_eq!(label, "ProcessView");
                assert_eq!(node_id, app.entries[0].node_id);
            }
            _ => panic!("o 应把选中对象设为浏览根"),
        }

        // 变量不能作为浏览根。
        app.selected = 1;
        assert!(handle_key(&mut app, key(KeyCode::Char('o'))).is_none());

        // 没有历史时 Backspace 不发命令；有历史时回退。
        assert!(handle_key(&mut app, key(KeyCode::Backspace)).is_none());
        app.browse_root_history.push(BrowseRoot::Standard(85));
        assert!(matches!(
            handle_key(&mut app, key(KeyCode::Backspace)),
            Some(Command::BrowseRootBack)
        ));
    }
}
