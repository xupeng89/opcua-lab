use crate::state::{App, Entry, InputMode, ServerMetrics};
use comm_core::PointQuality;
use ratatui::{
    prelude::*,
    widgets::{
        Block, Borders, Cell, List, ListItem, ListState, Paragraph, Row, Table, TableState, Wrap,
    },
};
use std::time::Instant;

fn quality_label(quality: PointQuality) -> &'static str {
    match quality {
        PointQuality::Good => "G",
        PointQuality::Uncertain => "U",
        PointQuality::Bad => "B",
    }
}

fn quality_style(quality: PointQuality) -> Style {
    Style::default().fg(match quality {
        PointQuality::Good => Color::Green,
        PointQuality::Uncertain => Color::Yellow,
        PointQuality::Bad => Color::Red,
    })
}

/// Server TUI 的绿色表示存在外部客户端；Client TUI 只按自身连接状态着色。
/// 会话数未知（外部 Server 未暴露计数）时退化为按连接状态显示。
fn summary_style(connected: bool, sessions: Option<usize>, server_monitor: bool) -> Style {
    let has_external = sessions.is_none_or(|count| count > 1);
    let healthy = connected && (!server_monitor || has_external);
    Style::default().fg(if healthy { Color::Green } else { Color::Yellow })
}

/// 会话数不含本 TUI 自身的连接；`None` 表示服务端未暴露计数。
fn other_sessions(sessions: Option<usize>) -> String {
    sessions
        .map(|count| format!("  |  Sessions: {} (other clients)", count.saturating_sub(1)))
        .unwrap_or_default()
}

/// 只渲染选中项附近的一屏，避免 10k 节点时每帧构造全部行。
fn visible_window(total: usize, selected: usize, height: usize) -> (usize, usize) {
    if total == 0 || height == 0 {
        return (0, 0);
    }

    let start = selected
        .saturating_sub(height / 2)
        .min(total.saturating_sub(height));
    (start, (start + height).min(total))
}

/// 客户端可观测的汇总指标；不包含服务端内部状态（CPU、队列等）。
struct Metrics {
    points: usize,
    live: usize,
    good: usize,
    uncertain: usize,
    bad: usize,
    stale: usize,
    last_update: Option<Instant>,
}

fn metrics(app: &App, now: Instant) -> Metrics {
    let mut metrics = Metrics {
        points: app
            .entries
            .iter()
            .filter(|entry| entry.data_type != "Object")
            .count(),
        live: 0,
        good: 0,
        uncertain: 0,
        bad: 0,
        stale: 0,
        last_update: None,
    };

    for value in app.values.values() {
        metrics.live += 1;
        match value.reported_quality(now, app.freshness) {
            PointQuality::Good => metrics.good += 1,
            PointQuality::Uncertain => metrics.uncertain += 1,
            PointQuality::Bad => metrics.bad += 1,
        }
        if value.is_stale(now, app.freshness) {
            metrics.stale += 1;
        }
        if metrics
            .last_update
            .is_none_or(|last| value.updated_at > last)
        {
            metrics.last_update = Some(value.updated_at);
        }
    }

    metrics
}

fn metrics_line(app: &App, now: Instant) -> String {
    let metrics = metrics(app, now);
    let last_update = metrics
        .last_update
        .map(|updated| format!("{:.1}s ago", now.duration_since(updated).as_secs_f32()))
        .unwrap_or_else(|| "-".into());
    format!(
        "Metrics  |  Points {}  Live {}  |  G {} U {} B {}  |  Stale {}  |  Last update {}  |  Reconnects {}{}",
        metrics.points,
        metrics.live,
        metrics.good,
        metrics.uncertain,
        metrics.bad,
        metrics.stale,
        last_update,
        app.attempt.saturating_sub(1),
        subscription_line(app),
    )
}

/// 订阅侧统计。服务端队列的丢弃量客户端不可见，这里只报本端真实收到的通知。
fn subscription_line(app: &App) -> String {
    let Some(snapshot) = app.subscription else {
        return String::new();
    };
    let last = snapshot
        .last_notification
        .and_then(|time| std::time::SystemTime::now().duration_since(time).ok())
        .map(|elapsed| format!("{:.1}s ago", elapsed.as_secs_f32()))
        .unwrap_or_else(|| "-".into());

    format!(
        "  |  Sub {}  Notif {}  Bad {}  Pub {}ms  Last notif {}",
        snapshot.monitored_items,
        snapshot.notifications,
        snapshot.bad_notifications,
        snapshot.publishing_interval.as_millis(),
        last,
    )
}

fn server_metrics_line(metrics: &ServerMetrics) -> String {
    format!(
        "Server  |  Uptime {}s  |  Points {}  |  Sim updates {}  |  Writes {}  |  Rejects {}",
        metrics.uptime_seconds,
        metrics.points,
        metrics.simulation_updates,
        metrics.external_writes,
        metrics.write_rejects
    )
}

fn point_row(app: &App, entry: &Entry, now: Instant) -> Row<'static> {
    let live = app.values.get(&entry.name);
    let quality = live.map(|v| v.reported_quality(now, app.freshness));
    let stale = live.is_some_and(|v| v.is_stale(now, app.freshness));
    let value = live
        .and_then(|v| v.value.clone())
        .unwrap_or_else(|| "--".into());
    let value = if stale {
        format!("{value} (stale)")
    } else {
        value
    };
    let mut value_cell = Cell::new(value);
    if stale {
        value_cell = value_cell.style(Style::default().fg(Color::DarkGray));
    }
    let quality_cell = match quality {
        Some(quality) => Cell::new(quality_label(quality)).style(quality_style(quality)),
        None => Cell::new("-").style(Style::default().fg(Color::DarkGray)),
    };
    Row::new(vec![
        Cell::new(entry.name.clone()),
        Cell::new(entry.data_type.clone()),
        quality_cell,
        value_cell,
        Cell::new(if entry.writable { "RW" } else { "R" }),
    ])
}
pub fn draw(frame: &mut Frame, app: &App, endpoint: &str, role: &str) {
    let peers = app
        .peer_servers
        .lock()
        .map(|peers| peers.clone())
        .unwrap_or_default();
    let now = Instant::now();
    let area = frame.area();
    // 发现面板只在扫描中/有结果/有错误时出现：空闲时高度 0，不占常驻空间。
    let discovery_servers = app
        .scan_report
        .as_ref()
        .map(|report| report.servers.len().min(6))
        .unwrap_or(0);
    let discovery_height: u16 = if app.scan_in_progress || app.scan_error.is_some() {
        // 边框 2 + 单行状态/错误。
        3
    } else if app.scan_report.is_some() {
        // 边框 2 + 摘要 1 + 服务器行 + 未发现时的兜底提示行。
        3 + discovery_servers as u16 + u16::from(discovery_servers == 0)
    } else {
        0
    };
    let header_height = 4 + peers.len() as u16 + u16::from(app.server_metrics.is_some());
    let vertical = Layout::vertical([
        Constraint::Length(header_height),
        Constraint::Length(discovery_height),
        Constraint::Min(8),
        Constraint::Length(8),
        Constraint::Length(3),
    ])
    .split(area);
    let mut lines = vec![Line::styled(
        format!(
            "{}  |  {}  |  {}{}",
            role,
            endpoint,
            app.status,
            other_sessions(app.client_sessions)
        ),
        summary_style(app.connected, app.client_sessions, app.server_monitor),
    )];

    // 同进程其他 Server 的汇总；选中实例的实时状态仍显示在首行。
    for peer in &peers {
        lines.push(Line::styled(
            format!(
                "{}  |  {}  |  {}{}",
                peer.id,
                peer.endpoint,
                peer.status,
                other_sessions(peer.sessions)
            ),
            summary_style(peer.connected, peer.sessions, true),
        ));
    }

    lines.push(Line::styled(
        metrics_line(app, now),
        Style::default().fg(Color::DarkGray),
    ));
    if let Some(metrics) = &app.server_metrics {
        lines.push(Line::styled(
            server_metrics_line(metrics),
            Style::default().fg(Color::DarkGray),
        ));
    }

    let header = Paragraph::new(lines).block(
        Block::default()
            .borders(Borders::ALL)
            .title(" Connections "),
    );
    frame.render_widget(header, vertical[0]);

    // 发现面板：独立边框，扫描中/有结果/有错误时才出现（d 触发）。
    if discovery_height > 0 {
        let border = Style::default().fg(if app.discovery_focus {
            Color::Cyan
        } else {
            Color::DarkGray
        });
        let title = if app.discovery_focus {
            " Discovery  ↑/↓ 选 · Enter 连 · Esc 返回 "
        } else {
            " Discovery  Tab 进入列表 "
        };
        let mut lines = Vec::new();
        if app.scan_in_progress {
            lines.push(Line::styled(
                "扫描中 ...",
                Style::default().fg(Color::Yellow),
            ));
        } else if let Some(error) = &app.scan_error {
            lines.push(Line::styled(
                format!("扫描失败: {error}"),
                Style::default().fg(Color::Red),
            ));
        } else if let Some(report) = &app.scan_report {
            lines.push(Line::styled(
                report.summary(),
                Style::default().fg(Color::DarkGray),
            ));
            for (index, server) in report.servers.iter().take(6).enumerate() {
                let selected = app.discovery_focus && index == app.discovery_selected;
                let marker = if selected { "▶ " } else { "  " };
                let style = if selected {
                    Style::default().fg(Color::Black).bg(Color::Cyan)
                } else {
                    Style::default().fg(Color::DarkGray)
                };
                lines.push(Line::styled(format!("{marker}{}", server.summary()), style));
            }
            if discovery_servers == 0 {
                lines.push(Line::styled(
                    "  未发现服务器：检查网段/端口，或目标的 4840/8840 未监听",
                    Style::default().fg(Color::DarkGray),
                ));
            }
        }
        frame.render_widget(
            Paragraph::new(lines).block(
                Block::default()
                    .borders(Borders::ALL)
                    .border_style(border)
                    .title(title),
            ),
            vertical[1],
        );
    }

    let columns = Layout::horizontal([
        Constraint::Percentage(32),
        Constraint::Percentage(36),
        Constraint::Percentage(32),
    ])
    .split(vertical[2]);
    let list_height = usize::from(columns[0].height.saturating_sub(2));
    let (list_start, list_end) = visible_window(app.visible.len(), app.selected, list_height);
    let items: Vec<ListItem> = app.visible[list_start..list_end]
        .iter()
        .map(|&i| {
            let entry = &app.entries[i];
            // 过滤时折叠不生效，对象节点也不显示折叠标记。
            let marker = if app.filter_text().is_none() && entry.data_type == "Object" {
                if app.collapsed.contains(&i) {
                    "▸ "
                } else {
                    "▾ "
                }
            } else {
                ""
            };
            ListItem::new(format!(
                "{}{}{}",
                "  ".repeat(entry.depth),
                marker,
                entry.name
            ))
        })
        .collect();
    let mut state = ListState::default();
    if list_end > list_start {
        state.select(Some(app.selected - list_start));
    }
    let nodes_title = match app.filter_text() {
        Some(_) => format!(" Nodes {}/{} ", app.visible.len(), app.entries.len()),
        None => " Nodes ".into(),
    };
    frame.render_stateful_widget(
        List::new(items)
            .block(Block::default().borders(Borders::ALL).title(nodes_title))
            .highlight_style(Style::default().fg(Color::Black).bg(Color::Cyan)),
        columns[0],
        &mut state,
    );
    let points: Vec<usize> = app
        .visible
        .iter()
        .copied()
        .filter(|&i| app.entries[i].data_type != "Object")
        .collect();
    // 选中项在右表中的行号；选中对象节点时按它在可见列表中的位置定位。
    let row_pos = match app.visible.get(app.selected).copied() {
        Some(focus) => points
            .iter()
            .position(|&i| i == focus)
            .unwrap_or_else(|| points.partition_point(|&i| i < focus)),
        None => 0,
    };
    let table_height = usize::from(columns[1].height.saturating_sub(3));
    let (row_start, row_end) = visible_window(points.len(), row_pos, table_height);
    let rows: Vec<Row> = points[row_start..row_end]
        .iter()
        .map(|&i| point_row(app, &app.entries[i], now))
        .collect();
    let selected_row = (row_pos >= row_start && row_pos < row_end).then_some(row_pos - row_start);
    let mut table_state = TableState::new().with_selected(selected_row);
    let values_title = match app.filter_text() {
        Some(_) => format!(" Live values {}/{} ", points.len(), app.visible.len()),
        None => " Live values ".into(),
    };
    let table = Table::new(
        rows,
        [
            Constraint::Percentage(27),
            Constraint::Percentage(16),
            Constraint::Percentage(7),
            Constraint::Percentage(34),
            Constraint::Percentage(16),
        ],
    )
    .header(
        Row::new(["Point", "Type", "Q", "Value", "ACL"]).style(Style::default().fg(Color::Cyan)),
    )
    .block(Block::default().borders(Borders::ALL).title(values_title))
    .column_spacing(1)
    .row_highlight_style(Style::default().fg(Color::Black).bg(Color::Cyan));
    frame.render_stateful_widget(table, columns[1], &mut table_state);
    let detail = if let Some(e) = app.selected_entry() {
        let live = app.values.get(&e.name);
        let value = live
            .and_then(|v| v.value.clone())
            .unwrap_or_else(|| "--".into());
        let quality = live
            .map(|v| format!("{:?}", v.quality))
            .unwrap_or_else(|| "-".into());
        let updated = live
            .map(|v| format!("{:.1}s ago", now.duration_since(v.updated_at).as_secs_f32()))
            .unwrap_or_else(|| "-".into());
        format!(
            "Name: {}\nType: {}\nAccess: {}\nNode: {:?}\nValue: {}\nQuality: {}\nUpdated: {}",
            e.name,
            e.data_type,
            if e.writable { "RW" } else { "R" },
            e.node_id,
            value,
            quality,
            updated,
        )
    } else {
        "No node selected".into()
    };
    frame.render_widget(
        Paragraph::new(detail)
            .block(Block::default().borders(Borders::ALL).title(" Details "))
            .wrap(Wrap { trim: false }),
        columns[2],
    );
    let log = app
        .logs
        .iter()
        .rev()
        .take(6)
        .rev()
        .cloned()
        .collect::<Vec<_>>()
        .join("\n");
    frame.render_widget(
        Paragraph::new(log)
            .block(Block::default().borders(Borders::ALL).title(" Events "))
            .wrap(Wrap { trim: false }),
        vertical[3],
    );
    let help = match (&app.pending_write, &app.input) {
        (Some(pending), _) => format!(
            "Confirm write {} = {}?   [y] commit / other key cancel",
            pending.name, pending.value
        ),
        (None, Some(InputMode::Filter(text))) => format!(
            "Filter: {text}█   [Enter] apply [Esc] clear   ({}/{} nodes)",
            app.visible.len(),
            app.entries.len()
        ),
        (None, Some(InputMode::Write(text))) => {
            format!("Write value: {text}█   [Enter] next [Esc] cancel")
        }
        (None, None) => {
            if app.discovery_focus {
                "↑↓/jk 选服务器 | Enter 连接 | Esc/Tab 回节点树 | d 重新扫描 | q quit".into()
            } else {
                "↑↓/jk select | Enter fold | Tab 发现列表 | d 扫描局域网 | / filter | r read | w write | q quit".into()
            }
        }
    };
    frame.render_widget(
        Paragraph::new(help).block(Block::default().borders(Borders::ALL).title(" Controls ")),
        vertical[4],
    );
}

#[cfg(test)]
mod tests {
    use super::{draw, metrics, server_metrics_line, summary_style, visible_window};
    use crate::state::{App, Entry, InputMode, LiveValue, STALE_AFTER, ServerMetrics};
    use comm_core::PointQuality;
    use open62541::ua;
    use ratatui::{Terminal, backend::TestBackend, style::Color};
    use std::time::Instant;

    #[test]
    fn connection_color_separates_client_and_server_monitor_semantics() {
        // Client TUI：连接成功即绿色，自身会话数不影响颜色。
        assert_eq!(summary_style(true, Some(1), false).fg, Some(Color::Green));
        assert_eq!(summary_style(false, Some(1), false).fg, Some(Color::Yellow));

        // Server TUI：只有外部客户端（会话数 > 1）才是绿色。
        assert_eq!(summary_style(true, Some(1), true).fg, Some(Color::Yellow));
        assert_eq!(summary_style(true, Some(2), true).fg, Some(Color::Green));
        assert_eq!(summary_style(false, Some(2), true).fg, Some(Color::Yellow));
        // 外部 Server 不暴露会话数时按连接状态显示。
        assert_eq!(summary_style(true, None, true).fg, Some(Color::Green));
    }

    #[test]
    fn metrics_counts_quality_staleness_and_last_update() {
        let mut app = App::new();
        app.entries = ["A", "B", "C", "Objects"]
            .into_iter()
            .map(|name| Entry {
                name: name.into(),
                depth: 0,
                node_id: ua::NodeId::string(1, name),
                data_type: if name == "Objects" {
                    "Object"
                } else {
                    "Double"
                }
                .into(),
                writable: true,
            })
            .collect();

        let now = Instant::now();
        app.values.insert(
            "A".into(),
            LiveValue::new(Some("1".into()), PointQuality::Good),
        );
        app.values.insert(
            "B".into(),
            LiveValue::new(Some("2".into()), PointQuality::Uncertain),
        );
        let mut stale = LiveValue::new(None, PointQuality::Bad);
        stale.updated_at = now - STALE_AFTER - std::time::Duration::from_secs(1);
        app.values.insert("C".into(), stale);

        let metrics = metrics(&app, now);
        assert_eq!(metrics.points, 3);
        assert_eq!(metrics.live, 3);
        assert_eq!(metrics.good, 1);
        assert_eq!(metrics.uncertain, 1);
        assert_eq!(metrics.bad, 1);
        assert_eq!(metrics.stale, 1);
        assert!(metrics.last_update.is_some_and(|last| last > now));
    }

    #[test]
    fn server_metrics_line_exposes_internal_counters() {
        let metrics = ServerMetrics {
            uptime_seconds: 42,
            points: 12,
            simulation_updates: 345,
            external_writes: 7,
            write_rejects: 2,
        };
        let line = server_metrics_line(&metrics);

        assert!(line.contains("Uptime 42s"));
        assert!(line.contains("Points 12"));
        assert!(line.contains("Sim updates 345"));
        assert!(line.contains("Writes 7"));
        assert!(line.contains("Rejects 2"));
    }

    #[test]
    fn window_keeps_selection_visible_and_clamps_to_bounds() {
        assert_eq!(visible_window(10, 0, 4), (0, 4));
        assert_eq!(visible_window(10, 5, 4), (3, 7));
        assert_eq!(visible_window(10, 9, 4), (6, 10));
        assert_eq!(visible_window(2, 1, 4), (0, 2));
        assert_eq!(visible_window(0, 0, 4), (0, 0));
    }

    /// 10k 点位 + 选中最后一行 + 过滤无匹配时绘制不应越界或 panic。
    #[test]
    fn draws_many_entries_without_panicking() {
        let mut app = App::new();
        app.connected = true;
        app.entries = (0..10_000)
            .map(|i| Entry {
                name: format!("Point{i}"),
                depth: 0,
                node_id: ua::NodeId::string(1, &format!("Point{i}")),
                data_type: "Double".into(),
                writable: true,
            })
            .collect();
        app.refresh_visible();
        app.selected = app.visible.len() - 1;

        let mut terminal = Terminal::new(TestBackend::new(80, 24)).unwrap();
        terminal
            .draw(|frame| draw(frame, &app, "opc.tcp://127.0.0.1:0", "CLIENT"))
            .unwrap();

        app.input = Some(InputMode::Filter("no-match".into()));
        app.refresh_visible();
        terminal
            .draw(|frame| draw(frame, &app, "opc.tcp://127.0.0.1:0", "CLIENT"))
            .unwrap();
    }

    fn buffer_text(terminal: &Terminal<TestBackend>) -> String {
        let buffer = terminal.backend().buffer();
        let mut text = String::new();
        for y in 0..buffer.area.height {
            for x in 0..buffer.area.width {
                if let Some(cell) = buffer.cell((x, y)) {
                    text.push_str(cell.symbol());
                }
            }
            text.push('\n');
        }
        text
    }

    #[test]
    fn discovery_panel_stays_hidden_until_scan() {
        // 空闲时发现面板高度为 0，不占常驻空间；按 d 之后才出现。
        let app = App::new();
        let mut terminal = Terminal::new(TestBackend::new(100, 30)).unwrap();
        terminal
            .draw(|frame| draw(frame, &app, "opc.tcp://127.0.0.1:0", "CLIENT"))
            .unwrap();
        let text = buffer_text(&terminal);
        assert!(!text.contains("Discovery"), "空闲时不应有发现面板: {text}");
    }

    #[test]
    fn failed_scan_reason_is_shown_in_header() {
        // 网段推导失败时必须显示原因，避免只有一行日志、头部仍写“未扫描”。
        let mut app = App::new();
        app.scan_error = Some("网段地址不是合法 IPv4: 172.17.2".into());

        let mut terminal = Terminal::new(TestBackend::new(100, 30)).unwrap();
        terminal
            .draw(|frame| draw(frame, &app, "opc.tcp://127.0.0.1:0", "CLIENT"))
            .unwrap();
        let compact: String = buffer_text(&terminal).split_whitespace().collect();
        assert!(compact.contains("扫描失败"), "失败原因应出现在发现面板");
    }

    #[test]
    fn discovery_list_renders_selection_and_key_hint() {
        use comm_opcua::client_api::{DiscoveredServer, ScanReport};
        use std::net::SocketAddr;
        use std::time::Duration;

        let mut app = App::new();
        app.scan_report = Some(ScanReport {
            cidr: "192.168.1.0/24".into(),
            ports: vec![8840],
            hosts_scanned: 254,
            elapsed: Duration::from_millis(900),
            servers: ["opc.tcp://192.168.1.10:8840", "opc.tcp://192.168.1.11:8840"]
                .into_iter()
                .map(|endpoint| DiscoveredServer {
                    endpoint: endpoint.into(),
                    address: "192.168.1.10:8840".parse::<SocketAddr>().unwrap(),
                    rtt: Duration::from_millis(3),
                    endpoints: Vec::new(),
                })
                .collect(),
        });
        app.discovery_focus = true;

        let mut terminal = Terminal::new(TestBackend::new(100, 30)).unwrap();
        terminal
            .draw(|frame| draw(frame, &app, "opc.tcp://127.0.0.1:0", "CLIENT"))
            .unwrap();
        let text = buffer_text(&terminal);

        // 宽字符占两格，去掉空白后再断言，避免受终端列宽影响。
        let compact: String = text.split_whitespace().collect();
        assert!(text.contains("Discovery"), "面板标题应可见: {text}");
        assert!(text.contains("▶"), "选中标记应可见: {text}");
        assert!(compact.contains("Enter连"), "按键提示应可见: {text}");
        assert!(compact.contains("Esc返回"), "Esc 提示应可见: {text}");
    }

}
