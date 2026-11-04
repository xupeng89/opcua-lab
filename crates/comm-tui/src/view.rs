use crate::state::{App, Entry, InputMode};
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

/// 连接行颜色：有外部客户端才是绿色；只有本 TUI 自己的会话（或未连接）为黄色。
/// 服务端未暴露会话数节点时退化为按连接状态显示。
fn summary_style(connected: bool, sessions: Option<usize>) -> Style {
    let color = match sessions {
        Some(count) if connected && count > 1 => Color::Green,
        Some(_) => Color::Yellow,
        None if connected => Color::Green,
        None => Color::Yellow,
    };
    Style::default().fg(color)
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

fn point_row(app: &App, entry: &Entry, now: Instant) -> Row<'static> {
    let live = app.values.get(&entry.name);
    let quality = live.map(|v| v.quality);
    let stale = live.is_some_and(|v| v.is_stale(now));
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
    let area = frame.area();
    let vertical = Layout::vertical([
        Constraint::Length(3 + peers.len() as u16),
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
        summary_style(app.connected, app.client_sessions),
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
            summary_style(peer.connected, peer.sessions),
        ));
    }

    let header = Paragraph::new(lines).block(
        Block::default()
            .borders(Borders::ALL)
            .title(" Connections "),
    );
    frame.render_widget(header, vertical[0]);
    let columns = Layout::horizontal([
        Constraint::Percentage(32),
        Constraint::Percentage(36),
        Constraint::Percentage(32),
    ])
    .split(vertical[1]);
    let list_height = usize::from(columns[0].height.saturating_sub(2));
    let (list_start, list_end) = visible_window(app.visible.len(), app.selected, list_height);
    let items: Vec<ListItem> = app.visible[list_start..list_end]
        .iter()
        .map(|&i| {
            let entry = &app.entries[i];
            ListItem::new(format!("{}{}", "  ".repeat(entry.depth), entry.name))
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
    let now = Instant::now();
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
        vertical[2],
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
        (None, None) => "↑↓/jk select | PgUp/PgDn | / filter | r read | w write | q quit".into(),
    };
    frame.render_widget(
        Paragraph::new(help).block(Block::default().borders(Borders::ALL).title(" Controls ")),
        vertical[3],
    );
}

#[cfg(test)]
mod tests {
    use super::{draw, visible_window};
    use crate::state::{App, Entry, InputMode};
    use open62541::ua;
    use ratatui::{Terminal, backend::TestBackend};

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
}
