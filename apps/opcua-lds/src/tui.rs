//! `opcua-lds --tui`：随 LDS 进程一起运行的只读监控界面。
//!
//! 每 500ms 从进程内注册表读取一次快照，列出当前通过 `RegisterServer` /
//! `RegisterServer2` 上报且尚未过期的服务。数据直接来自注册表，不经过网络；
//! 不带 `--tui` 时 `opcua-lds` 仍保持纯日志模式。

use std::time::{Duration, Instant};

use anyhow::Result;
use comm_config::LdsServiceConfig;
use comm_opcua::{DiscoveryServer, RegisteredServerEntry};
use comm_tui::terminal::TerminalGuard;
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::{
    prelude::*,
    widgets::{Block, Borders, Cell, Paragraph, Row, Table, Wrap},
};
use tokio::sync::mpsc;
use tokio::time::MissedTickBehavior;

/// 自动刷新周期：跟上 Server 默认 30s 的注册刷新，同时保持界面近实时。
const REFRESH_INTERVAL: Duration = Duration::from_millis(500);

/// 渲染一帧所需的只读数据。
pub struct LdsTuiState<'a> {
    pub endpoint: &'a str,
    pub config: &'a LdsServiceConfig,
    pub entries: &'a [RegisteredServerEntry],
    pub now: Instant,
}

/// 进入 TUI 并阻塞运行，直到用户按 `q` / `Esc` / `Ctrl-C` 或收到停止信号。
///
/// 返回后调用方负责关闭 LDS；`TerminalGuard` 已在返回前恢复终端。
pub async fn run(server: &DiscoveryServer, config: &LdsServiceConfig) -> Result<()> {
    let mut terminal = TerminalGuard::new()?;
    let (key_tx, mut key_rx) = mpsc::unbounded_channel();
    comm_tui::input::spawn_keyboard(key_tx);
    let mut ticker = tokio::time::interval(REFRESH_INTERVAL);
    ticker.set_missed_tick_behavior(MissedTickBehavior::Skip);
    let shutdown = crate::wait_for_shutdown_signal();
    tokio::pin!(shutdown);

    loop {
        let entries = server.registered_servers().await;
        let state = LdsTuiState {
            endpoint: server.endpoint_url(),
            config,
            entries: &entries,
            now: Instant::now(),
        };
        terminal.draw(|frame| draw(frame, &state))?;

        tokio::select! {
            _ = ticker.tick() => {}
            _ = &mut shutdown => break,
            key = key_rx.recv() => match key {
                Some(key) if is_quit_key(&key) => break,
                // `r` 手动刷新与其它按键都直接进入下一轮重绘。
                Some(_) => {}
                None => break,
            },
        }
    }
    Ok(())
}

fn is_quit_key(key: &KeyEvent) -> bool {
    match key.code {
        KeyCode::Char('q') | KeyCode::Char('Q') | KeyCode::Esc => true,
        KeyCode::Char('c') => key.modifiers.contains(KeyModifiers::CONTROL),
        _ => false,
    }
}

pub fn draw(frame: &mut Frame, state: &LdsTuiState<'_>) {
    let [header_area, body_area, footer_area] = Layout::vertical([
        Constraint::Length(4),
        Constraint::Min(3),
        Constraint::Length(1),
    ])
    .areas(frame.area());

    draw_header(frame, state, header_area);
    draw_table(frame, state, body_area);
    frame.render_widget(
        Paragraph::new(" q / Esc / Ctrl-C 退出   r 刷新   每 0.5s 自动刷新")
            .style(Style::default().fg(Color::DarkGray)),
        footer_area,
    );
}

fn draw_header(frame: &mut Frame, state: &LdsTuiState<'_>, area: Rect) {
    let registry = &state.config.registry;
    let ttl = if registry.ttl_secs == 0 {
        "不限（不自动清理）".to_owned()
    } else {
        format!("{}s", registry.ttl_secs)
    };
    let count_style = if state.entries.is_empty() {
        Style::default().fg(Color::Yellow)
    } else {
        Style::default().fg(Color::Green)
    };
    let label_style = Style::default().fg(Color::Cyan);
    let lines = vec![
        Line::from(vec![
            Span::styled("端点  ", label_style),
            Span::raw(state.endpoint),
        ]),
        Line::from(vec![
            Span::styled("已注册  ", label_style),
            Span::styled(
                format!("{} / {}", state.entries.len(), registry.max_servers.max(1)),
                count_style,
            ),
            Span::styled("    TTL  ", label_style),
            Span::raw(ttl),
            Span::styled("    清理周期  ", label_style),
            Span::raw(format!("{}s", registry.cleanup_interval_secs.max(1))),
        ]),
    ];
    let block = Block::default()
        .borders(Borders::ALL)
        .title(format!(
            " OPC UA LDS · {} ",
            state.config.application.name.trim()
        ))
        .title_style(Style::default().fg(Color::Cyan).bold());
    frame.render_widget(Paragraph::new(lines).block(block), area);
}

fn draw_table(frame: &mut Frame, state: &LdsTuiState<'_>, area: Rect) {
    let block = Block::default()
        .borders(Borders::ALL)
        .title(format!(" 已注册服务 · {} 台 ", state.entries.len()))
        .title_style(Style::default().fg(Color::Cyan).bold());
    if state.entries.is_empty() {
        let empty = Paragraph::new(vec![
            Line::raw(""),
            Line::styled("暂无已注册服务", Style::default().fg(Color::Yellow)).centered(),
            Line::raw(""),
            Line::styled(
                "业务 Server 配置 discovery.lds.enabled = true 后会通过 RegisterServer 自动上报（每 30s 刷新）",
                Style::default().fg(Color::DarkGray),
            )
            .centered(),
        ])
        .block(block)
        .wrap(Wrap { trim: true });
        frame.render_widget(empty, area);
        return;
    }

    let rows = state.entries.iter().map(|entry| {
        let age = state.now.saturating_duration_since(entry.last_seen);
        Row::new(vec![
            Cell::from(entry.record_id.to_string()),
            Cell::from(entry.server_name.clone()),
            Cell::from(entry.server_type),
            Cell::from(entry.server_uri.clone()),
            Cell::from(entry.discovery_urls.join(", ")),
            Cell::from(format_age(age)),
        ])
    });
    let table = Table::new(
        rows,
        [
            Constraint::Length(4),
            Constraint::Percentage(20),
            Constraint::Length(15),
            Constraint::Percentage(28),
            Constraint::Percentage(27),
            Constraint::Length(10),
        ],
    )
    .header(
        Row::new([
            "#",
            "名称",
            "类型",
            "Server URI",
            "Discovery URL",
            "最近刷新",
        ])
        .style(Style::default().fg(Color::Cyan).bold()),
    )
    .block(block)
    .column_spacing(1);
    frame.render_widget(table, area);
}

fn format_age(age: Duration) -> String {
    let secs = age.as_secs();
    if secs < 60 {
        format!("{secs}s 前")
    } else if secs < 3600 {
        format!("{}m{}s 前", secs / 60, secs % 60)
    } else {
        format!("{}h{}m 前", secs / 3600, (secs % 3600) / 60)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::{Terminal, backend::TestBackend};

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

    /// TestBackend 的宽字符尾格是空格，去掉全部空白后再做包含断言。
    fn compact(terminal: &Terminal<TestBackend>) -> String {
        buffer_text(terminal)
            .chars()
            .filter(|ch| !ch.is_whitespace())
            .collect()
    }

    fn sample_entry() -> RegisteredServerEntry {
        RegisteredServerEntry {
            record_id: 3,
            server_uri: "urn:opcua-lab:demo".to_owned(),
            product_uri: "urn:opcua-lab:demo".to_owned(),
            server_name: "Demo Server".to_owned(),
            server_type: "Server",
            discovery_urls: vec!["opc.tcp://127.0.0.1:4841".to_owned()],
            last_seen: Instant::now() - Duration::from_secs(12),
        }
    }

    #[test]
    fn format_age_covers_seconds_minutes_and_hours() {
        assert_eq!(format_age(Duration::from_secs(0)), "0s 前");
        assert_eq!(format_age(Duration::from_secs(59)), "59s 前");
        assert_eq!(format_age(Duration::from_secs(61)), "1m1s 前");
        assert_eq!(format_age(Duration::from_secs(3601)), "1h0m 前");
    }

    #[test]
    fn draw_lists_registered_servers() {
        let config = LdsServiceConfig::default();
        let entries = vec![sample_entry()];
        let state = LdsTuiState {
            endpoint: "opc.tcp://0.0.0.0:4840/UADiscovery",
            config: &config,
            entries: &entries,
            now: Instant::now(),
        };
        let mut terminal = Terminal::new(TestBackend::new(140, 20)).unwrap();
        terminal
            .draw(|frame| draw(frame, &state))
            .expect("绘制 LDS TUI");
        let text = compact(&terminal);
        assert!(text.contains("OPCUALDS"), "{text}");
        assert!(text.contains("已注册服务"), "{text}");
        assert!(text.contains("DemoServer"), "{text}");
        assert!(text.contains("urn:opcua-lab:demo"), "{text}");
        assert!(text.contains("opc.tcp://127.0.0.1:4841"), "{text}");
        assert!(text.contains("12s前"), "{text}");
    }

    #[test]
    fn draw_shows_empty_hint_without_registrations() {
        let config = LdsServiceConfig::default();
        let state = LdsTuiState {
            endpoint: "opc.tcp://0.0.0.0:4840/UADiscovery",
            config: &config,
            entries: &[],
            now: Instant::now(),
        };
        let mut terminal = Terminal::new(TestBackend::new(120, 20)).unwrap();
        terminal
            .draw(|frame| draw(frame, &state))
            .expect("绘制 LDS TUI 空态");
        let text = compact(&terminal);
        assert!(text.contains("暂无已注册服务"), "{text}");
        assert!(text.contains("RegisterServer"), "{text}");
    }

    #[test]
    fn quit_keys_cover_q_esc_and_ctrl_c() {
        let key = |code, modifiers| KeyEvent::new(code, modifiers);
        assert!(is_quit_key(&key(KeyCode::Char('q'), KeyModifiers::NONE)));
        assert!(is_quit_key(&key(KeyCode::Esc, KeyModifiers::NONE)));
        assert!(is_quit_key(&key(KeyCode::Char('c'), KeyModifiers::CONTROL)));
        assert!(!is_quit_key(&key(KeyCode::Char('r'), KeyModifiers::NONE)));
        assert!(!is_quit_key(&key(KeyCode::Char('c'), KeyModifiers::NONE)));
    }
}
