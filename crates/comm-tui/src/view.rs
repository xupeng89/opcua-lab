use crate::state::App;
use comm_core::PointQuality;
use ratatui::{
    prelude::*,
    widgets::{Block, Borders, Cell, List, ListItem, ListState, Paragraph, Row, Table, Wrap},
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
    let items: Vec<ListItem> = app
        .entries
        .iter()
        .map(|entry| ListItem::new(format!("{}{}", "  ".repeat(entry.depth), entry.name)))
        .collect();
    let mut state = ListState::default();
    if !app.entries.is_empty() {
        state.select(Some(app.selected));
    }
    frame.render_stateful_widget(
        List::new(items)
            .block(Block::default().borders(Borders::ALL).title(" Nodes "))
            .highlight_style(Style::default().fg(Color::Black).bg(Color::Cyan)),
        columns[0],
        &mut state,
    );
    let now = Instant::now();
    let rows: Vec<Row> = app
        .entries
        .iter()
        .filter(|e| e.data_type != "Object")
        .map(|e| {
            let live = app.values.get(&e.name);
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
                Cell::new(e.name.clone()),
                Cell::new(e.data_type.clone()),
                quality_cell,
                value_cell,
                Cell::new(if e.writable { "RW" } else { "R" }),
            ])
        })
        .collect();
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
    .block(
        Block::default()
            .borders(Borders::ALL)
            .title(" Live values "),
    )
    .column_spacing(1);
    frame.render_widget(table, columns[1]);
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
    let help = match &app.input {
        Some(value) => format!("Write value: {value}█   [Enter] confirm [Esc] cancel"),
        None => "↑↓/jk select | PgUp/PgDn | r read | w write | q quit".into(),
    };
    frame.render_widget(
        Paragraph::new(help).block(Block::default().borders(Borders::ALL).title(" Controls ")),
        vertical[3],
    );
}
