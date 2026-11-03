use crate::state::App;
use ratatui::{
    prelude::*,
    widgets::{Block, Borders, List, ListItem, ListState, Paragraph, Row, Table, Wrap},
};
pub fn draw(frame: &mut Frame, app: &App, endpoint: &str, role: &str) {
    let area = frame.area();
    let vertical = Layout::vertical([
        Constraint::Length(3),
        Constraint::Min(8),
        Constraint::Length(8),
        Constraint::Length(3),
    ])
    .split(area);
    let header = Paragraph::new(format!("{}  |  {}  |  {}", role, endpoint, app.status))
        .block(Block::default().borders(Borders::ALL).title(" Connection "))
        .style(Style::default().fg(if app.connected {
            Color::Green
        } else {
            Color::Yellow
        }));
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
    let rows: Vec<Row> = app
        .entries
        .iter()
        .filter(|e| e.data_type != "Object")
        .map(|e| {
            Row::new(vec![
                e.name.clone(),
                e.data_type.clone(),
                app.values
                    .get(&e.name)
                    .cloned()
                    .unwrap_or_else(|| "--".into()),
                if e.writable { "RW".into() } else { "R".into() },
            ])
        })
        .collect();
    let table = Table::new(
        rows,
        [
            Constraint::Percentage(30),
            Constraint::Percentage(19),
            Constraint::Percentage(35),
            Constraint::Percentage(16),
        ],
    )
    .header(Row::new(["Point", "Type", "Value", "ACL"]).style(Style::default().fg(Color::Cyan)))
    .block(
        Block::default()
            .borders(Borders::ALL)
            .title(" Live values "),
    )
    .column_spacing(1);
    frame.render_widget(table, columns[1]);
    let detail = if let Some(e) = app.selected_entry() {
        format!(
            "Name: {}\nType: {}\nAccess: {}\nNode: {:?}\nValue: {}",
            e.name,
            e.data_type,
            if e.writable { "RW" } else { "R" },
            e.node_id,
            app.values.get(&e.name).map(String::as_str).unwrap_or("--")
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
