//! Client TUI 订阅管理视图（T7.2）：过滤、选中、动作可用性与命令生成。
//!
//! 视图只消费 [`SubscriptionDiagnosticsSnapshot`] 纯数据，不直接持有任何
//! open62541 句柄或锁。动作是否可用完全由后端快照中的 `actions` 决定，
//! 这里只做展示与把点击转换成带会话世代号的 [`SubscriptionCommand`]。

use crate::state::App;
use comm_opcua::client::{
    MonitoredItemSnapshot, MonitoringModeState, SubscriptionCommand,
    SubscriptionDiagnosticsSnapshot, SubscriptionSnapshot,
};
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::{
    prelude::*,
    widgets::{Block, Borders, Clear, Paragraph, Wrap},
};

/// `(session_generation, subscription_id, monitored_item_id)`。
pub type SubscriptionItemKey = (u64, u32, u32);

/// 面板内临时操作提示；世代号变化时清空，避免旧会话提示滞留。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SubscriptionPanelNotice {
    pub text: String,
    pub is_error: bool,
}

/// 订阅管理视图状态。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SubscriptionPanelState {
    pub open: bool,
    pub path_filter: String,
    pub only_failed: bool,
    pub selected_item_key: Option<SubscriptionItemKey>,
    pub filter_editing: bool,
    pub notice: Option<SubscriptionPanelNotice>,
    /// 上一次同步的快照世代号；用于检测切换 Server/重连并清理临时提示。
    loaded_generation: Option<u64>,
}

/// 面板按键结果。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PanelKeyOutcome {
    /// 按键已被面板消费，不产生命令。
    Consumed,
    /// 生成订阅管理命令，交给运行时做世代校验并执行。
    Command(SubscriptionCommand),
}

/// 面板的一行（订阅头或监控项）。
#[derive(Debug, Clone, Copy)]
pub enum SubscriptionRow<'a> {
    Subscription {
        subscription: &'a SubscriptionSnapshot,
    },
    Item {
        subscription: &'a SubscriptionSnapshot,
        item: &'a MonitoredItemSnapshot,
    },
}

impl SubscriptionPanelState {
    /// 打开面板并立即按当前快照对齐选中项。
    pub fn open_panel(&mut self, snapshot: Option<&SubscriptionDiagnosticsSnapshot>) {
        self.open = true;
        self.filter_editing = false;
        self.sync_snapshot(snapshot);
    }

    /// 关闭面板（保留过滤条件与选中键，重开后按当前快照重新定位）。
    pub fn close_panel(&mut self) {
        self.open = false;
        self.filter_editing = false;
    }

    /// 同步最新快照：世代变化清空临时提示；按 key 重新定位选中行。
    pub fn sync_snapshot(&mut self, snapshot: Option<&SubscriptionDiagnosticsSnapshot>) {
        match snapshot {
            Some(snapshot) => {
                if self.loaded_generation != Some(snapshot.session_generation) {
                    self.loaded_generation = Some(snapshot.session_generation);
                    self.notice = None;
                }
                self.normalize_selection(Some(snapshot));
            }
            None => {
                if self.loaded_generation.take().is_some() {
                    self.notice = None;
                }
                self.selected_item_key = None;
            }
        }
    }

    /// 设置临时操作提示（运行时在命令成功/失败/被丢弃后调用）。
    pub fn set_notice(&mut self, text: impl Into<String>, is_error: bool) {
        self.notice = Some(SubscriptionPanelNotice {
            text: text.into(),
            is_error,
        });
    }

    pub fn clear_notice(&mut self) {
        self.notice = None;
    }

    /// 过滤条件或快照变化后，确保 selected_item_key 指向仍可见的监控项。
    pub fn normalize_selection(&mut self, snapshot: Option<&SubscriptionDiagnosticsSnapshot>) {
        let keys = snapshot
            .map(|snapshot| visible_item_keys(snapshot, &self.path_filter, self.only_failed))
            .unwrap_or_default();
        match self.selected_item_key {
            Some(key) if keys.contains(&key) => {}
            _ => self.selected_item_key = keys.first().copied(),
        }
    }
}

/// 路径过滤：匹配 point_path / node_id_text / namespace_uri（大小写不敏感）。
fn item_matches_path(item: &MonitoredItemSnapshot, query_lower: &str) -> bool {
    if query_lower.is_empty() {
        return true;
    }
    let hit =
        |text: Option<&str>| text.is_some_and(|text| text.to_lowercase().contains(query_lower));
    hit(item.point_path.as_deref())
        || hit(Some(item.node_id_text.as_str()))
        || hit(item.namespace_uri.as_deref())
}

/// 按当前过滤条件展开可见行（订阅头 + 命中过滤的监控项）。
pub fn visible_rows<'a>(
    snapshot: &'a SubscriptionDiagnosticsSnapshot,
    path_filter: &str,
    only_failed: bool,
) -> Vec<SubscriptionRow<'a>> {
    let query_lower = path_filter.trim().to_lowercase();
    let mut rows = Vec::new();
    for subscription in &snapshot.subscriptions {
        let subscription_failed = subscription.is_failed();
        let items: Vec<&MonitoredItemSnapshot> = subscription
            .items
            .iter()
            .filter(|item| item_matches_path(item, &query_lower))
            .filter(|item| !only_failed || item.is_faulted())
            .collect();
        let include_subscription = if only_failed {
            subscription_failed || !items.is_empty()
        } else if query_lower.is_empty() {
            true
        } else {
            !items.is_empty()
        };
        if !include_subscription {
            continue;
        }
        rows.push(SubscriptionRow::Subscription { subscription });
        rows.extend(
            items
                .into_iter()
                .map(|item| SubscriptionRow::Item { subscription, item }),
        );
    }
    rows
}

/// 可见监控项的 key 列表（不含不可选的订阅头）。
pub fn visible_item_keys(
    snapshot: &SubscriptionDiagnosticsSnapshot,
    path_filter: &str,
    only_failed: bool,
) -> Vec<SubscriptionItemKey> {
    let generation = snapshot.session_generation;
    visible_rows(snapshot, path_filter, only_failed)
        .into_iter()
        .filter_map(|row| match row {
            SubscriptionRow::Item { subscription, item } => Some((
                generation,
                subscription.subscription_id,
                item.monitored_item_id,
            )),
            SubscriptionRow::Subscription { .. } => None,
        })
        .collect()
}

/// 按 key 找回当前快照中的订阅与监控项。
pub fn find_selected_item(
    snapshot: &SubscriptionDiagnosticsSnapshot,
    key: Option<SubscriptionItemKey>,
) -> Option<(&SubscriptionSnapshot, &MonitoredItemSnapshot)> {
    let key = key?;
    let (generation, subscription_id, monitored_item_id) = key;
    if generation != snapshot.session_generation {
        return None;
    }
    let subscription = snapshot
        .subscriptions
        .iter()
        .find(|subscription| subscription.subscription_id == subscription_id)?;
    let item = subscription
        .items
        .iter()
        .find(|item| item.monitored_item_id == monitored_item_id)?;
    Some((subscription, item))
}

fn move_selection(app: &mut App, delta: isize) {
    let Some(snapshot) = app.subscription_diagnostics.as_ref() else {
        return;
    };
    let keys = visible_item_keys(
        snapshot,
        &app.subscription_panel.path_filter,
        app.subscription_panel.only_failed,
    );
    if keys.is_empty() {
        app.subscription_panel.selected_item_key = None;
        return;
    }
    let current = app
        .subscription_panel
        .selected_item_key
        .and_then(|key| keys.iter().position(|candidate| *candidate == key));
    let next = match (current, delta) {
        (Some(index), delta) => {
            let candidate = index as isize + delta;
            candidate.clamp(0, keys.len() as isize - 1) as usize
        }
        (None, delta) if delta < 0 => keys.len() - 1,
        (None, _) => 0,
    };
    app.subscription_panel.selected_item_key = Some(keys[next]);
}

fn select_edge(app: &mut App, last: bool) {
    let Some(snapshot) = app.subscription_diagnostics.as_ref() else {
        return;
    };
    let keys = visible_item_keys(
        snapshot,
        &app.subscription_panel.path_filter,
        app.subscription_panel.only_failed,
    );
    app.subscription_panel.selected_item_key = if last {
        keys.last().copied()
    } else {
        keys.first().copied()
    };
}

fn toggle_pause_command(app: &mut App) -> PanelKeyOutcome {
    let Some(snapshot) = app.subscription_diagnostics.clone() else {
        return PanelKeyOutcome::Consumed;
    };
    let Some((subscription, item)) =
        find_selected_item(&snapshot, app.subscription_panel.selected_item_key)
    else {
        app.subscription_panel
            .set_notice("No monitored item selected", false);
        return PanelKeyOutcome::Consumed;
    };
    if !item.actions.toggle_pause.enabled {
        let reason = item
            .actions
            .toggle_pause
            .disabled_reason
            .unwrap_or("action unavailable");
        app.subscription_panel
            .set_notice(format!("Pause/resume unavailable: {reason}"), false);
        return PanelKeyOutcome::Consumed;
    }
    let command = match item.monitoring_mode {
        MonitoringModeState::Disabled => SubscriptionCommand::ResumeItem {
            session_generation: snapshot.session_generation,
            subscription_id: subscription.subscription_id,
            monitored_item_id: item.monitored_item_id,
        },
        _ => SubscriptionCommand::PauseItem {
            session_generation: snapshot.session_generation,
            subscription_id: subscription.subscription_id,
            monitored_item_id: item.monitored_item_id,
        },
    };
    PanelKeyOutcome::Command(command)
}

fn remove_command(app: &mut App) -> PanelKeyOutcome {
    let Some(snapshot) = app.subscription_diagnostics.clone() else {
        return PanelKeyOutcome::Consumed;
    };
    let Some((subscription, item)) =
        find_selected_item(&snapshot, app.subscription_panel.selected_item_key)
    else {
        app.subscription_panel
            .set_notice("No monitored item selected", false);
        return PanelKeyOutcome::Consumed;
    };
    if !item.actions.remove.enabled {
        let reason = item
            .actions
            .remove
            .disabled_reason
            .unwrap_or("action unavailable");
        app.subscription_panel
            .set_notice(format!("Remove unavailable: {reason}"), false);
        return PanelKeyOutcome::Consumed;
    }
    PanelKeyOutcome::Command(SubscriptionCommand::RemoveItem {
        session_generation: snapshot.session_generation,
        subscription_id: subscription.subscription_id,
        monitored_item_id: item.monitored_item_id,
    })
}

/// 面板打开时的按键处理（输入框编辑态优先）。
pub fn handle_panel_key(app: &mut App, key: KeyEvent) -> PanelKeyOutcome {
    if app.subscription_panel.filter_editing {
        match key.code {
            KeyCode::Esc => {
                app.subscription_panel.path_filter.clear();
                app.subscription_panel.filter_editing = false;
                let snapshot = app.subscription_diagnostics.clone();
                app.subscription_panel
                    .normalize_selection(snapshot.as_ref());
            }
            KeyCode::Enter => {
                app.subscription_panel.filter_editing = false;
            }
            KeyCode::Backspace => {
                app.subscription_panel.path_filter.pop();
                let snapshot = app.subscription_diagnostics.clone();
                app.subscription_panel
                    .normalize_selection(snapshot.as_ref());
            }
            KeyCode::Char('u') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                app.subscription_panel.path_filter.clear();
                let snapshot = app.subscription_diagnostics.clone();
                app.subscription_panel
                    .normalize_selection(snapshot.as_ref());
            }
            KeyCode::Char(character) => {
                app.subscription_panel.path_filter.push(character);
                let snapshot = app.subscription_diagnostics.clone();
                app.subscription_panel
                    .normalize_selection(snapshot.as_ref());
            }
            _ => {}
        }
        return PanelKeyOutcome::Consumed;
    }

    match key.code {
        KeyCode::Esc | KeyCode::Char('s') => {
            app.subscription_panel.close_panel();
        }
        KeyCode::Up | KeyCode::Char('k') => move_selection(app, -1),
        KeyCode::Down | KeyCode::Char('j') => move_selection(app, 1),
        KeyCode::PageUp => move_selection(app, -10),
        KeyCode::PageDown => move_selection(app, 10),
        KeyCode::Home => select_edge(app, false),
        KeyCode::End => select_edge(app, true),
        KeyCode::Char('/') => {
            app.subscription_panel.filter_editing = true;
        }
        KeyCode::Char('f') => {
            app.subscription_panel.only_failed = !app.subscription_panel.only_failed;
            let snapshot = app.subscription_diagnostics.clone();
            app.subscription_panel
                .normalize_selection(snapshot.as_ref());
        }
        KeyCode::Char(' ') => return toggle_pause_command(app),
        KeyCode::Char('d' | 'x') => return remove_command(app),
        _ => {}
    }
    PanelKeyOutcome::Consumed
}

fn yes_no(value: bool) -> &'static str {
    if value { "yes" } else { "no" }
}

fn option_u32(value: Option<u32>) -> String {
    value.map_or_else(|| "-".into(), |value| value.to_string())
}

fn monitoring_mode_label(mode: MonitoringModeState) -> &'static str {
    match mode {
        MonitoringModeState::Disabled => "Disabled",
        MonitoringModeState::Sampling => "Sampling",
        MonitoringModeState::Reporting => "Reporting",
        MonitoringModeState::Unknown => "Unknown",
    }
}

fn lifecycle_label(state: comm_opcua::client::SubscriptionLifecycleState) -> &'static str {
    use comm_opcua::client::SubscriptionLifecycleState as State;
    match state {
        State::Creating => "Creating",
        State::Active => "Active",
        State::Reattaching => "Reattaching",
        State::Suspended => "Suspended",
        State::Closing => "Closing",
        State::Closed => "Closed",
        State::Failed => "Failed",
    }
}

fn action_label(availability: comm_opcua::client::ActionAvailability) -> String {
    if availability.enabled {
        "on".into()
    } else {
        format!(
            "off ({})",
            availability.disabled_reason.unwrap_or("unavailable")
        )
    }
}

fn item_line(
    subscription: &SubscriptionSnapshot,
    item: &MonitoredItemSnapshot,
    generation: u64,
    selected: bool,
    width: usize,
) -> Vec<Line<'static>> {
    let marker = if selected { "▶" } else { " " };
    let path = item
        .point_path
        .as_deref()
        .unwrap_or(item.node_id_text.as_str());
    let text = format!(
        "{marker} Item {:>4}  {}  [{}]  samp {}ms q{}  {}(0x{:08X})  notif {}  pause:{} remove:{}",
        item.monitored_item_id,
        path,
        monitoring_mode_label(item.monitoring_mode),
        item.sampling_interval_ms,
        item.queue_size,
        item.last_status_name,
        item.last_status_code,
        item.notification_count,
        action_label(item.actions.toggle_pause),
        action_label(item.actions.remove),
    );
    let style = if selected {
        Style::default().fg(Color::Black).bg(Color::Cyan)
    } else if item.is_faulted() {
        Style::default().fg(Color::Red)
    } else {
        Style::default()
    };
    let mut lines = vec![Line::styled(truncate_width(&text, width), style)];
    if selected {
        let detail = format!(
            "    key gen={} sub={} item={}  node={}  {}",
            generation,
            subscription.subscription_id,
            item.monitored_item_id,
            item.node_id_text,
            item.last_error
                .as_ref()
                .map(|error| format!("error: {}", error.message))
                .unwrap_or_else(|| "no item error".into()),
        );
        lines.push(Line::styled(
            truncate_width(&detail, width),
            Style::default().fg(Color::DarkGray),
        ));
    } else if let Some(error) = &item.last_error {
        lines.push(Line::styled(
            truncate_width(&format!("    error: {}", error.message), width),
            Style::default().fg(Color::Red),
        ));
    }
    lines
}

fn truncate_width(text: &str, width: usize) -> String {
    if width == 0 {
        return String::new();
    }
    let count = text.chars().count();
    if count <= width {
        return text.to_owned();
    }
    let mut truncated: String = text.chars().take(width.saturating_sub(1)).collect();
    truncated.push('…');
    truncated
}

/// 绘制订阅管理弹窗（覆盖层）。
pub fn draw_panel(frame: &mut Frame, app: &App) {
    let area = frame.area();
    let width = (area.width.saturating_mul(9) / 10).max(60).min(area.width);
    let height = (area.height.saturating_mul(8) / 10)
        .max(12)
        .min(area.height);
    let popup = Rect::new(
        area.x + (area.width - width) / 2,
        area.y + (area.height - height) / 2,
        width,
        height,
    );
    frame.render_widget(Clear, popup);
    let inner_width = usize::from(popup.width.saturating_sub(2));

    let Some(snapshot) = app.subscription_diagnostics.as_ref() else {
        let text = if app.connected {
            "No active subscription snapshot yet."
        } else {
            "Disconnected; no subscription snapshot."
        };
        frame.render_widget(
            Paragraph::new(text)
                .block(
                    Block::default()
                        .borders(Borders::ALL)
                        .border_style(Style::default().fg(Color::Cyan))
                        .title(" Subscriptions "),
                )
                .wrap(Wrap { trim: true }),
            popup,
        );
        return;
    };

    let state = &app.subscription_panel;
    let totals = &snapshot.totals;
    let title = format!(
        " Subscriptions · gen {} · {} sub / {} items ",
        snapshot.session_generation, totals.subscription_count, totals.monitored_item_count
    );
    let mut header: Vec<Line<'static>> = vec![
        Line::styled(
            truncate_width(
                &format!(
                    "Items {}  active {}  paused {}  faulted {}  notifications {}",
                    totals.monitored_item_count,
                    totals.active_item_count,
                    totals.paused_item_count,
                    totals.faulted_item_count,
                    totals.total_notifications
                ),
                inner_width,
            ),
            Style::default().bold(),
        ),
        Line::styled(
            truncate_width(
                &format!(
                    "Server: {}  AppUri: {}  snapshot: {}{}",
                    snapshot.server_endpoint,
                    snapshot.server_application_uri.as_deref().unwrap_or("-"),
                    snapshot.captured_at_mono_ms,
                    snapshot
                        .captured_at_wall_rfc3339
                        .as_deref()
                        .map(|wall| format!(" ms @ {wall}"))
                        .unwrap_or_default(),
                ),
                inner_width,
            ),
            Style::default().fg(Color::DarkGray),
        ),
        Line::styled(
            truncate_width(
                &format!(
                    "Capabilities: timing={} setMonitoringMode={} deleteMonitoredItems={}",
                    yes_no(snapshot.capabilities.exposes_timing_params),
                    yes_no(snapshot.capabilities.supports_set_monitoring_mode),
                    yes_no(snapshot.capabilities.supports_delete_monitored_items),
                ),
                inner_width,
            ),
            Style::default().fg(Color::DarkGray),
        ),
        Line::styled(
            truncate_width(
                &format!(
                    "Path filter: {}{}  only_failed:{}  [/] edit [f] toggle",
                    state.path_filter,
                    if state.filter_editing { "█" } else { "" },
                    if state.only_failed { "on" } else { "off" },
                ),
                inner_width,
            ),
            if state.filter_editing {
                Style::default().fg(Color::Yellow)
            } else {
                Style::default()
            },
        ),
    ];
    for error in &snapshot.session_errors {
        header.push(Line::styled(
            truncate_width(
                &format!(
                    "! session error{}: {}",
                    error
                        .code
                        .map(|code| format!(" (0x{code:08X})"))
                        .unwrap_or_default(),
                    error.message
                ),
                inner_width,
            ),
            Style::default().fg(Color::Red),
        ));
    }

    let rows = visible_rows(snapshot, &state.path_filter, state.only_failed);
    let selected_row_index = rows.iter().position(|row| match row {
        SubscriptionRow::Item { subscription, item } => {
            state.selected_item_key
                == Some((
                    snapshot.session_generation,
                    subscription.subscription_id,
                    item.monitored_item_id,
                ))
        }
        SubscriptionRow::Subscription { .. } => false,
    });

    // 每条可见行最多两行（选中项多一行明细），窗口按最坏情况留足空间。
    let inner_height = usize::from(popup.height.saturating_sub(2));
    let footer_lines = 2usize; // notice + help
    let available = inner_height
        .saturating_sub(header.len())
        .saturating_sub(footer_lines)
        .max(1);
    let row_budget_center = selected_row_index.unwrap_or(0);
    let start_row = row_budget_center.saturating_sub(available / 2);
    let mut row_lines: Vec<Line<'static>> = Vec::new();
    for (index, row) in rows.iter().enumerate().skip(start_row) {
        let candidate_lines: Vec<Line<'static>> = match row {
            SubscriptionRow::Subscription { subscription } => {
                let mut lines = vec![Line::styled(
                    truncate_width(
                        &format!(
                            "Sub {}  pub {}ms  lifetime {}  keepalive {}  {}  publishing:{}  notif {}  dropped {}  last {}",
                            subscription.subscription_id,
                            subscription.publishing_interval_ms,
                            option_u32(subscription.lifetime_count),
                            option_u32(subscription.max_keep_alive_count),
                            lifecycle_label(subscription.lifecycle_state),
                            if subscription.publishing_enabled {
                                "on"
                            } else {
                                "off"
                            },
                            subscription.notification_count,
                            subscription.dropped_notifications,
                            subscription
                                .last_notification_elapsed_ms
                                .map(|ms| format!("{ms}ms ago"))
                                .unwrap_or_else(|| "-".into()),
                        ),
                        inner_width,
                    ),
                    Style::default().fg(Color::Cyan).bold(),
                )];
                if let Some(error) = &subscription.last_error {
                    lines.push(Line::styled(
                        truncate_width(
                            &format!("  ! subscription error: {}", error.message),
                            inner_width,
                        ),
                        Style::default().fg(Color::Red),
                    ));
                }
                lines
            }
            SubscriptionRow::Item { subscription, item } => item_line(
                subscription,
                item,
                snapshot.session_generation,
                selected_row_index == Some(index),
                inner_width,
            ),
        };
        if !row_lines.is_empty() && row_lines.len() + candidate_lines.len() > available {
            break;
        }
        row_lines.extend(candidate_lines);
    }

    let mut lines = header;
    if rows.is_empty() {
        let text = if snapshot.subscriptions.is_empty() {
            "No subscriptions in current session."
        } else {
            "No monitored items match current filters."
        };
        lines.push(Line::styled(text, Style::default().fg(Color::DarkGray)));
    } else {
        lines.extend(row_lines);
    }
    let notice_line = match &state.notice {
        Some(notice) => Line::styled(
            truncate_width(&notice.text, inner_width),
            if notice.is_error {
                Style::default().fg(Color::Red)
            } else {
                Style::default().fg(Color::Yellow)
            },
        ),
        None => Line::raw(""),
    };
    lines.push(notice_line);
    let help = if state.filter_editing {
        "Filter: type text · Enter apply · Esc clear · Ctrl-U clear".to_owned()
    } else {
        "↑↓/jk select · / filter · f only failed · Space pause/resume · d remove · s/Esc close"
            .to_owned()
    };
    lines.push(Line::styled(help, Style::default().fg(Color::DarkGray)));

    frame.render_widget(
        Paragraph::new(lines).block(
            Block::default()
                .borders(Borders::ALL)
                .border_style(Style::default().fg(Color::Cyan))
                .title(title),
        ),
        popup,
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::App;
    use comm_opcua::client::{
        ActionAvailability, DiagnosticError, MonitoredItemActionAvailability,
        SubscriptionCapabilities, SubscriptionLifecycleState, SubscriptionTotals,
    };
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
    use ratatui::{Terminal, backend::TestBackend};

    fn item(
        id: u32,
        point: &str,
        mode: MonitoringModeState,
        faulted: bool,
    ) -> MonitoredItemSnapshot {
        MonitoredItemSnapshot {
            monitored_item_id: id,
            node_id_text: format!("ns=2;s={point}"),
            namespace_uri: None,
            point_path: Some(point.into()),
            sampling_interval_ms: 500,
            queue_size: 1,
            monitoring_mode: mode,
            last_status_code: if faulted { 0x8034_0000 } else { 0 },
            last_status_name: if faulted { "Bad".into() } else { "Good".into() },
            notification_count: 1,
            last_error: faulted.then(|| DiagnosticError::new(Some(0x8034_0000), "bad status")),
            actions: MonitoredItemActionAvailability {
                toggle_pause: ActionAvailability::available(),
                remove: ActionAvailability::available(),
            },
        }
    }

    fn snapshot(generation: u64) -> SubscriptionDiagnosticsSnapshot {
        SubscriptionDiagnosticsSnapshot {
            session_generation: generation,
            server_endpoint: "opc.tcp://127.0.0.1:4840".into(),
            server_application_uri: Some("urn:test".into()),
            captured_at_mono_ms: 10,
            captured_at_wall_rfc3339: Some("2026-12-22T00:00:00.000Z".into()),
            capabilities: SubscriptionCapabilities::FULL,
            totals: SubscriptionTotals::default(),
            session_errors: Vec::new(),
            subscriptions: vec![SubscriptionSnapshot {
                subscription_id: 7,
                publishing_interval_ms: 500,
                lifetime_count: Some(10),
                max_keep_alive_count: Some(5),
                publishing_enabled: true,
                lifecycle_state: SubscriptionLifecycleState::Active,
                notification_count: 2,
                dropped_notifications: 0,
                last_notification_elapsed_ms: Some(12),
                last_notification_wall_rfc3339: None,
                last_error: None,
                items: vec![
                    item(
                        1,
                        "Process.Temperature",
                        MonitoringModeState::Reporting,
                        false,
                    ),
                    item(2, "Process.Pressure", MonitoringModeState::Disabled, true),
                ],
            }],
        }
    }

    #[test]
    fn filter_and_only_failed_narrow_visible_items() {
        let snapshot = snapshot(1);
        let all = visible_item_keys(&snapshot, "", false);
        assert_eq!(all.len(), 2);
        let filtered = visible_item_keys(&snapshot, "temperature", false);
        assert_eq!(filtered, vec![(1, 7, 1)]);
        let failed = visible_item_keys(&snapshot, "", true);
        assert_eq!(failed, vec![(1, 7, 2)]);
        let none = visible_item_keys(&snapshot, "not-found", false);
        assert!(none.is_empty());
    }

    #[test]
    fn snapshot_refresh_relocates_selection_and_generation_change_clears_notice() {
        let mut state = SubscriptionPanelState::default();
        let first = snapshot(1);
        state.open_panel(Some(&first));
        assert_eq!(state.selected_item_key, Some((1, 7, 1)));
        state.set_notice("old session error", true);

        // 同一世代刷新：保留选中项（按 key 定位）。
        state.sync_snapshot(Some(&first));
        assert_eq!(state.selected_item_key, Some((1, 7, 1)));
        assert!(state.notice.is_some());

        // 世代切换：清空临时提示，选中项重新落到新世代第一个可见项。
        let mut second = snapshot(2);
        second.subscriptions[0].items.remove(0);
        state.sync_snapshot(Some(&second));
        assert!(state.notice.is_none());
        assert_eq!(state.selected_item_key, Some((2, 7, 2)));
    }

    #[test]
    fn disabled_actions_produce_no_command_and_show_reason() {
        let mut app = App::new();
        let mut snapshot = snapshot(3);
        snapshot.subscriptions[0].items[0].actions.remove =
            ActionAvailability::disabled("subscription is closed");
        app.subscription_diagnostics = Some(snapshot);
        app.subscription_panel
            .open_panel(app.subscription_diagnostics.as_ref());
        app.subscription_panel.selected_item_key = Some((3, 7, 1));
        let outcome = handle_panel_key(
            &mut app,
            KeyEvent::new(KeyCode::Char('d'), KeyModifiers::NONE),
        );
        assert_eq!(outcome, PanelKeyOutcome::Consumed);
        let notice = app.subscription_panel.notice.as_ref().expect("notice");
        assert!(notice.text.contains("subscription is closed"), "{notice:?}");
        assert!(!notice.is_error);

        // 可用的 pause 动作生成带世代号的命令；Disabled 项生成 Resume。
        let outcome = handle_panel_key(
            &mut app,
            KeyEvent::new(KeyCode::Char(' '), KeyModifiers::NONE),
        );
        assert_eq!(
            outcome,
            PanelKeyOutcome::Command(SubscriptionCommand::PauseItem {
                session_generation: 3,
                subscription_id: 7,
                monitored_item_id: 1,
            })
        );
        app.subscription_panel.selected_item_key = Some((3, 7, 2));
        let outcome = handle_panel_key(
            &mut app,
            KeyEvent::new(KeyCode::Char(' '), KeyModifiers::NONE),
        );
        assert_eq!(
            outcome,
            PanelKeyOutcome::Command(SubscriptionCommand::ResumeItem {
                session_generation: 3,
                subscription_id: 7,
                monitored_item_id: 2,
            })
        );
    }

    #[test]
    fn panel_renders_without_nested_render_panics() {
        let mut app = App::new();
        app.connected = true;
        app.subscription_diagnostics = Some(snapshot(1));
        app.subscription_panel
            .open_panel(app.subscription_diagnostics.as_ref());
        let backend = TestBackend::new(120, 36);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal
            .draw(|frame| draw_panel(frame, &app))
            .expect("panel draw");
        let buffer = terminal.backend().buffer().clone();
        let content: String = buffer.content().iter().map(|cell| cell.symbol()).collect();
        assert!(content.contains("Sub 7"), "{content}");
        assert!(content.contains("Process.Temperature"), "{content}");
    }
}
