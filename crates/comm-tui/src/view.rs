use crate::state::{App, BrowseMode, Entry, EventPaneTab, InputMode, ServerSummary};
use comm_core::PointQuality;
use comm_opcua::client::ServerMetrics;
use ratatui::{
    prelude::*,
    widgets::{
        Block, Borders, Cell, Clear, List, ListItem, ListState, Paragraph, Row, Table, TableState,
        Wrap,
    },
};
use std::time::Instant;

/// Live values 面板的行：可见点位（排除 Object/Group 容器），
/// 且分组订阅范围生效时只显示范围内的点位——切到全量 Browse 树（`v`）时
/// 未订阅的点位不出现在实时值表里。
fn live_point_indices(app: &App) -> Vec<usize> {
    let scope = app.subscription_filter();
    let scope: Option<std::collections::HashSet<String>> =
        scope.map(|points| points.into_iter().collect());
    app.visible
        .iter()
        .copied()
        .filter(|&i| {
            let entry = &app.entries[i];
            if matches!(entry.data_type.as_str(), "Object" | "Group") {
                return false;
            }
            match &scope {
                Some(points) => points.contains(app.point_name(entry)),
                None => true,
            }
        })
        .collect()
}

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

/// Server TUI 的绿色表示**确认**存在外部客户端；Client TUI 只按自身连接状态着色。
/// 会话数未知（尚未读到 / 外部 Server 未暴露计数）时保持黄色，不能凭空判成“有客户端”。
fn summary_style(connected: bool, sessions: Option<usize>, server_monitor: bool) -> Style {
    let has_external = sessions.is_some_and(|count| count > 1);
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
pub(crate) fn visible_window(total: usize, selected: usize, height: usize) -> (usize, usize) {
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
            .filter(|entry| !matches!(entry.data_type.as_str(), "Object" | "Group" | "Method"))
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
    ) + &format!("  |  Scope {}", app.group_summary())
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

/// 顶部一行的 CPU 迷你曲线；历史为空时不显示。
const SPARK_BARS: [char; 8] = ['▁', '▂', '▃', '▄', '▅', '▆', '▇', '█'];

fn cpu_sparkline(history: &std::collections::VecDeque<f32>) -> String {
    history
        .iter()
        .map(|percent| {
            let idx = ((percent.clamp(0.0, 100.0) / 100.0) * 7.0).round() as usize;
            SPARK_BARS[idx.min(SPARK_BARS.len() - 1)]
        })
        .collect()
}

fn format_bytes(bytes: u64) -> String {
    const MIB: f64 = 1024.0 * 1024.0;
    const GIB: f64 = 1024.0 * MIB;
    let bytes = bytes as f64;
    if bytes >= GIB {
        format!("{:.1}G", bytes / GIB)
    } else {
        format!("{:.0}M", bytes / MIB)
    }
}

fn process_line(app: &App) -> Option<String> {
    let cpu = app.process_cpu?;
    let rss = app
        .process_rss
        .map(format_bytes)
        .unwrap_or_else(|| "-".into());
    Some(format!(
        "Process  |  CPU {cpu:.1}%  {}  |  RSS {rss}",
        cpu_sparkline(&app.process_cpu_history)
    ))
}

fn server_metrics_line(metrics: &ServerMetrics) -> String {
    format!(
        "Server  |  Uptime {}s  |  Points {}  |  Sim updates {}  |  Writes {}  |  Rejects {}  |  Methods {}  |  Method rejects {}  |  Events {}",
        metrics.uptime_seconds,
        metrics.points,
        metrics.simulation_updates,
        metrics.external_writes,
        metrics.write_rejects,
        metrics.method_calls,
        metrics.method_rejects,
        metrics.event_triggers
    )
}

fn format_uptime(seconds: u64) -> String {
    let hours = seconds / 3600;
    let minutes = (seconds % 3600) / 60;
    let secs = seconds % 60;
    if hours > 0 {
        format!("{hours:02}:{minutes:02}:{secs:02}")
    } else {
        format!("{minutes:02}:{secs:02}")
    }
}

/// Server TUI 顶部概览：身份、连接状态、质量与服务端内部计数。
fn server_header_lines(
    app: &App,
    endpoint: &str,
    now: Instant,
    compact: bool,
) -> Vec<Line<'static>> {
    let metrics = metrics(app, now);
    let id = app.server_id.as_deref().unwrap_or("server");
    let sessions = app
        .client_sessions
        .map(|count| count.saturating_sub(1).to_string())
        .unwrap_or_else(|| "-".into());
    let last_update = metrics
        .last_update
        .map(|updated| format!("{:.1}s ago", now.duration_since(updated).as_secs_f32()))
        .unwrap_or_else(|| "-".into());

    let mut lines = vec![
        Line::from(vec![
            Span::styled("⬢ ", Style::default().fg(Color::Cyan).bold()),
            Span::styled("OPC UA SERVER", Style::default().fg(Color::Cyan).bold()),
            Span::styled(format!("  {id}"), Style::default().fg(Color::White).bold()),
            Span::styled(
                format!("  {endpoint}"),
                Style::default().fg(Color::DarkGray),
            ),
        ]),
        Line::from(vec![
            Span::styled(
                if app.connected { "● " } else { "○ " },
                summary_style(app.connected, app.client_sessions, true).bold(),
            ),
            Span::styled(
                app.status.clone(),
                summary_style(app.connected, app.client_sessions, true),
            ),
            Span::styled(
                format!(
                    "  |  Sessions {sessions}  |  Points {}  |  Browse {}",
                    metrics.points,
                    app.browse_mode.label()
                ),
                Style::default().fg(Color::DarkGray),
            ),
        ]),
        Line::from(vec![
            Span::styled(
                format!("Good {}", metrics.good),
                Style::default().fg(Color::Green),
            ),
            Span::raw("  "),
            Span::styled(
                format!("Uncertain {}", metrics.uncertain),
                Style::default().fg(Color::Yellow),
            ),
            Span::raw("  "),
            Span::styled(
                format!("Bad {}", metrics.bad),
                Style::default().fg(Color::Red),
            ),
            Span::styled(
                format!("  |  Stale {}  |  Last update {last_update}", metrics.stale),
                Style::default().fg(Color::DarkGray),
            ),
        ]),
    ];

    if !compact {
        if let Some(server) = &app.server_metrics {
            lines.push(Line::styled(
                format!(
                    "Uptime {}  |  Sim updates {}  |  Writes {}  |  Rejects {}",
                    format_uptime(server.uptime_seconds),
                    server.simulation_updates,
                    server.external_writes,
                    server.write_rejects
                ),
                Style::default().fg(Color::DarkGray),
            ));
        }
        if let Some(line) = process_line(app) {
            lines.push(Line::styled(line, Style::default().fg(Color::DarkGray)));
        }
    }
    lines
}

fn server_header_height(app: &App, compact: bool) -> u16 {
    let mut lines = 3_u16;
    if !compact {
        lines += u16::from(app.server_metrics.is_some());
        lines += u16::from(app.process_cpu.is_some());
    }
    lines + 2
}

fn server_state_cell(connected: bool, status: &str) -> Cell<'static> {
    let (label, color) = if connected {
        ("● on", Color::Green)
    } else if status.starts_with("Connecting") || status.starts_with("Recovering") {
        ("◐", Color::Yellow)
    } else {
        ("○ off", Color::Red)
    };
    Cell::from(Span::styled(label, Style::default().fg(color)))
}

/// Server TUI 的实例列表：首行是当前监控实例，后面是其他启用的 Server。
fn server_instances_table(app: &App, peers: &[ServerSummary]) -> Table<'static> {
    let sessions = |count: Option<usize>| {
        count
            .map(|count| count.saturating_sub(1).to_string())
            .unwrap_or_else(|| "-".into())
    };
    let selected_id = app.server_id.as_deref().unwrap_or("selected");
    let mut rows = vec![
        Row::new(vec![
            Cell::from(format!("▶ {selected_id}")),
            server_state_cell(app.connected, &app.status),
            Cell::from(sessions(app.client_sessions)),
        ])
        .style(Style::default().fg(Color::Cyan).bold()),
    ];
    for peer in peers {
        rows.push(Row::new(vec![
            Cell::from(format!(" {}", peer.id)),
            server_state_cell(peer.connected, &peer.status),
            Cell::from(sessions(peer.sessions)),
        ]));
    }

    Table::new(
        rows,
        [
            Constraint::Percentage(65),
            Constraint::Percentage(15),
            Constraint::Percentage(20),
        ],
    )
    .header(Row::new(["Server", "St", "Cli"]).style(Style::default().fg(Color::Cyan)))
    .block(
        Block::default()
            .borders(Borders::ALL)
            .title(" Server instances "),
    )
    .column_spacing(1)
}

fn point_detail(app: &App, now: Instant) -> String {
    let Some(e) = app.selected_entry() else {
        return "No node selected".into();
    };
    let live = app.values.get(app.point_name(e));
    let raw_value = live
        .and_then(|v| v.value.clone())
        .unwrap_or_else(|| "--".into());
    let value = e.metadata.format_value(&raw_value);
    let quality = live
        .map(|v| format!("{:?}", v.quality))
        .unwrap_or_else(|| "-".into());
    let updated = live
        .map(|v| format!("{:.1}s ago", now.duration_since(v.updated_at).as_secs_f32()))
        .unwrap_or_else(|| "-".into());
    // 源时间相对本地时钟的滞后，能直接看出数据在链路上停了多久。
    let source = live
        .and_then(|v| v.source_time)
        .map(
            |time| match std::time::SystemTime::now().duration_since(time) {
                Ok(elapsed) => format!("{:.1}s ago", elapsed.as_secs_f32()),
                Err(_) => "clock skew".into(),
            },
        )
        .unwrap_or_else(|| "-".into());
    let description = e.metadata.description.as_deref().unwrap_or("-");
    let point_kind = e.metadata.point_kind.as_deref().unwrap_or("-");
    let engineering_unit = e.metadata.engineering_unit.as_deref().unwrap_or("-");
    format!(
        "Name: {}\nType: {}\nKind: {}\nUnit: {}\nDescription: {}\nAccess: {}\nNamespace: {}\nNode: {:?}\nValue: {}\nQuality: {}\nUpdated: {}\nSource: {}\n[i] Point page",
        e.name,
        e.data_type,
        point_kind,
        engineering_unit,
        description,
        if e.writable { "RW" } else { "R" },
        e.metadata.namespace_index,
        e.node_id,
        value,
        quality,
        updated,
        source,
    )
}

fn point_row(app: &App, entry: &Entry, now: Instant) -> Row<'static> {
    let live = app.values.get(app.point_name(entry));
    let quality = live.map(|v| v.reported_quality(now, app.freshness));
    let stale = live.is_some_and(|v| v.is_stale(now, app.freshness));
    let raw_value = live
        .and_then(|v| v.value.clone())
        .unwrap_or_else(|| "--".into());
    let value = entry.metadata.format_value(&raw_value);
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
/// 发现面板的一行：分组标题或设备行。
struct DeviceRow {
    header: bool,
    text: String,
    /// 设备行指向 `App::devices` 的下标；标题行为 None。
    device: Option<usize>,
}

/// 发现面板当前要渲染的窗口：设备按分组排序后，只看选中项附近的一屏。
struct DeviceWindow {
    rows: Vec<DeviceRow>,
    /// 1-based 可视设备区间，仅用于页脚。
    start: usize,
    end: usize,
    total: usize,
    /// 分配窗口行的上限（不含分组标题，标题额外占行）。
    capped: bool,
}

/// 按分组排好设备，再按选中项取一屏。
///
/// 窗口以「设备数」为预算（DISCOVERY_ROWS 台），分组标题额外占行；
/// 因此多分组滚动时高度会略有浮动，但选中项始终居中/贴边。
fn build_device_rows(app: &App) -> DeviceWindow {
    use std::collections::HashMap;

    const DISCOVERY_ROWS: usize = 10;

    if app.devices.is_empty() {
        return DeviceWindow {
            rows: Vec::new(),
            start: 0,
            end: 0,
            total: 0,
            capped: false,
        };
    }

    let mut counts: HashMap<&str, usize> = HashMap::new();
    for device in &app.devices {
        *counts.entry(device.group.as_str()).or_default() += 1;
    }

    let mut order: Vec<usize> = (0..app.devices.len()).collect();
    order.sort_by(|left, right| {
        app.devices[*left]
            .group
            .cmp(&app.devices[*right].group)
            .then(left.cmp(right))
    });

    let selected_pos = order
        .iter()
        .position(|index| *index == app.discovery_selected)
        .unwrap_or(0);
    let (start, end) = visible_window(order.len(), selected_pos, DISCOVERY_ROWS);

    let mut rows = Vec::with_capacity(end - start + counts.len());
    let mut current: Option<&str> = None;
    for index in &order[start..end] {
        let device = &app.devices[*index];
        if current != Some(device.group.as_str()) {
            rows.push(DeviceRow {
                header: true,
                text: format!(
                    "{} ({})",
                    device.group,
                    counts.get(device.group.as_str()).copied().unwrap_or(1)
                ),
                device: None,
            });
            current = Some(device.group.as_str());
        }

        let text = if device.detail.is_empty() {
            device.endpoint.clone()
        } else {
            format!("{}  {}", device.endpoint, device.detail)
        };
        rows.push(DeviceRow {
            header: false,
            text,
            device: Some(*index),
        });
    }

    DeviceWindow {
        rows,
        start: start + 1,
        end,
        total: order.len(),
        capped: order.len() > end - start,
    }
}

pub fn draw(frame: &mut Frame, app: &App, endpoint: &str, role: &str) {
    let peers = app
        .peer_servers
        .lock()
        .map(|peers| peers.clone())
        .unwrap_or_default();
    let now = Instant::now();
    let area = frame.area();
    let compact = area.height < 30;
    // 发现面板只在扫描中/有设备/有错误时出现：空闲时高度 0，不占常驻空间。
    // 设备行按分组排好，最多展示 DISCOVERY_ROWS 行，多出来的用 ↑/↓ 滚动。
    let device_view = build_device_rows(app);
    let window_rows = device_view.rows.len();
    let discovery_visible = !app.discovery_dismissed
        && (app.discovery_running()
            || app.scan_error.is_some()
            || app.discovery_summary.is_some()
            || !app.devices.is_empty());
    // 两种发现任务可并行：状态行数按实际在跑的任务/错误数算。
    let mut status_lines: Vec<Line> = Vec::new();
    if app.scan_running {
        status_lines.push(Line::styled(
            "Scanning LAN ...",
            Style::default().fg(Color::Yellow),
        ));
    }
    if app.mdns_running {
        status_lines.push(Line::styled(
            "Browsing mDNS ...",
            Style::default().fg(Color::Yellow),
        ));
    }
    if app.lds_running {
        status_lines.push(Line::styled(
            "Querying LDS ...",
            Style::default().fg(Color::Yellow),
        ));
    }
    if let Some(error) = &app.scan_error {
        status_lines.push(Line::styled(
            format!("Discovery failed: {error}"),
            Style::default().fg(Color::Red),
        ));
    }
    let discovery_height: u16 = if !status_lines.is_empty() {
        // 边框 2 + 状态/错误行。
        2 + status_lines.len() as u16
    } else if discovery_visible {
        // 边框 2 + 摘要 1 + 设备窗口 + 页脚 1；没有设备时窗口 0 行、只有提示行。
        4 + window_rows as u16
    } else {
        0
    };
    let header_height = if app.server_monitor {
        server_header_height(app, compact)
    } else {
        5 + u16::from(app.tabs_line.is_some())
            + peers.len() as u16
            + u16::from(app.server_metrics.is_some())
            + u16::from(app.process_cpu.is_some())
    };
    let event_height = if app.server_monitor && compact { 5 } else { 8 };
    let controls_height = if app.server_monitor { 4 } else { 3 };
    // 分组面板：面板焦点时显示分组列表；勾选模式下常驻显示当前分组与操作提示。
    let group_height: u16 = if app.group_panel {
        (app.groups.len() as u16 + 3).clamp(6, 12)
    } else if app.active_group.is_some() {
        3
    } else {
        0
    };
    // 未聚焦且有未读/丢弃时，在 Events 面板上方加一条非侵入提示；
    // 聚焦后提示行收起，把高度让给事件列表。
    let event_hint = !app.event_focus && (app.unread_events > 0 || app.events_dropped > 0);
    let mut constraints = vec![
        Constraint::Length(header_height),
        Constraint::Length(discovery_height),
        Constraint::Min(8),
        Constraint::Length(group_height),
    ];
    if event_hint {
        constraints.push(Constraint::Length(1));
    }
    constraints.push(Constraint::Length(event_height));
    constraints.push(Constraint::Length(controls_height));
    let vertical = Layout::vertical(constraints).split(area);
    let event_index = 4 + usize::from(event_hint);
    let controls_index = event_index + 1;
    let lines = if app.server_monitor {
        server_header_lines(app, endpoint, now, compact)
    } else {
        let mut lines = Vec::new();
        if let Some(tabs) = &app.tabs_line {
            lines.push(Line::styled(
                tabs.clone(),
                Style::default().fg(Color::Cyan).bold(),
            ));
        }
        lines.push(browse_mode_line(app.browse_mode));
        lines.push(Line::styled(
            format!(
                "{}  |  {}  |  {}{}",
                role,
                endpoint,
                app.status,
                other_sessions(app.client_sessions)
            ),
            summary_style(app.connected, app.client_sessions, app.server_monitor),
        ));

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
        if let Some(line) = process_line(app) {
            lines.push(Line::styled(line, Style::default().fg(Color::DarkGray)));
        }
        lines
    };

    let header = Paragraph::new(lines).block(Block::default().borders(Borders::ALL).title(
        if app.server_monitor {
            " Server overview "
        } else if app.tabs_line.is_some() {
            " Servers "
        } else {
            " Connections "
        },
    ));
    frame.render_widget(header, vertical[0]);

    // 发现面板：独立边框，扫描中/有结果/有错误时才出现（d 触发）。
    if discovery_height > 0 {
        let border = Style::default().fg(if app.discovery_focus {
            Color::Cyan
        } else {
            Color::DarkGray
        });
        // 标题只留名字；键位统一放到底部 Controls，避免面板重复提示。
        let title = " Discovery ";
        let mut lines: Vec<Line> = Vec::new();
        if !status_lines.is_empty() {
            // 任务在跑或有错误：只显示状态，等结束再切回摘要/设备列表。
            lines.append(&mut status_lines);
        } else {
            // 摘要行：有扫描结果就用它，否则说明列表来自项目文件。
            let summary = app
                .discovery_summary
                .clone()
                .unwrap_or_else(|| "saved servers (restored from project)".into());
            lines.push(Line::styled(summary, Style::default().fg(Color::DarkGray)));

            if device_view.total == 0 {
                lines.push(Line::styled(
                    "  no server found: check CIDR/ports, or press a to add host:port",
                    Style::default().fg(Color::DarkGray),
                ));
            } else {
                for row in &device_view.rows {
                    if row.header {
                        lines.push(Line::styled(
                            format!("▾ {}", row.text),
                            Style::default().fg(Color::Cyan),
                        ));
                        continue;
                    }
                    let selected =
                        app.discovery_focus && row.device == Some(app.discovery_selected);
                    let marker = if selected { "▶ " } else { "    " };
                    let style = if selected {
                        Style::default().fg(Color::Black).bg(Color::Cyan)
                    } else {
                        Style::default().fg(Color::DarkGray)
                    };
                    lines.push(Line::styled(format!("{marker}{}", row.text), style));
                }

                let footer = if device_view.capped {
                    format!(
                        "  {}-{} / {} total · ↑/↓ scroll",
                        device_view.start, device_view.end, device_view.total
                    )
                } else {
                    format!("  {} devices", device_view.total)
                };
                lines.push(Line::styled(footer, Style::default().fg(Color::DarkGray)));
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

    let columns = if app.server_monitor {
        Layout::horizontal([
            Constraint::Percentage(28),
            Constraint::Percentage(34),
            Constraint::Percentage(38),
        ])
        .split(vertical[2])
    } else {
        Layout::horizontal([
            Constraint::Percentage(32),
            Constraint::Percentage(36),
            Constraint::Percentage(32),
        ])
        .split(vertical[2])
    };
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
        Some(_) => format!(
            " Nodes {}/{} · {} ",
            app.visible.len(),
            app.entries.len(),
            app.browse_root.label()
        ),
        None => format!(" Nodes · {} ", app.browse_root.label()),
    };
    frame.render_stateful_widget(
        List::new(items)
            .block(Block::default().borders(Borders::ALL).title(nodes_title))
            .highlight_style(Style::default().fg(Color::Black).bg(Color::Cyan)),
        columns[0],
        &mut state,
    );
    let points = live_point_indices(app);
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
    let detail = point_detail(app, now);
    let detail_area = if app.server_monitor && columns[2].height >= 6 {
        let desired = (peers.len() as u16 + 4).clamp(5, 9);
        let max = columns[2].height.saturating_sub(3);
        let instances_height = desired.min(max).max(3);
        let right = Layout::vertical([Constraint::Length(instances_height), Constraint::Min(3)])
            .split(columns[2]);
        frame.render_widget(server_instances_table(app, &peers), right[0]);
        right[1]
    } else {
        columns[2]
    };
    frame.render_widget(
        Paragraph::new(detail)
            .block(
                Block::default()
                    .borders(Borders::ALL)
                    .title(" Point details "),
            )
            .wrap(Wrap { trim: false }),
        detail_area,
    );
    if event_hint {
        let dropped = if app.events_dropped > 0 {
            format!(" | {} dropped", app.events_dropped)
        } else {
            String::new()
        };
        frame.render_widget(
            Paragraph::new(format!(
                "Events: {} unread{}  |  press e to open",
                app.unread_events, dropped
            ))
            .style(Style::default().fg(Color::Yellow)),
            vertical[4],
        );
    }
    if group_height > 0 {
        // 面板内容区按行滚动，选中项尽量居中，避免分组多时选中行被裁掉。
        let inner_rows = group_height.saturating_sub(2) as usize;
        let (group_start, group_end) =
            visible_window(app.groups.len() + 1, app.group_selected, inner_rows);
        let title = if app.group_panel {
            format!(
                " Watch Views {}/{} ",
                app.group_selected + 1,
                app.groups.len() + 1
            )
        } else {
            " Watch Views ".into()
        };
        frame.render_widget(
            Paragraph::new(group_panel_lines(app, group_start, group_end))
                .block(Block::default().borders(Borders::ALL).title(title)),
            vertical[3],
        );
    }
    let event_rows = usize::from(vertical[event_index].height.saturating_sub(2)).max(1);
    let event_title = match (app.event_tab, app.event_focus) {
        (EventPaneTab::Events, true) if app.server_monitor => " UA events [focus] ".to_owned(),
        (EventPaneTab::Events, true) => " Events [focus] ".to_owned(),
        (EventPaneTab::Logs, focus) => {
            let base = match (focus, app.server_monitor) {
                (true, true) => "Server log [focus]",
                (true, false) => "Logs [focus]",
                (false, true) => "Server log",
                (false, false) => "Logs",
            };
            if app.log_scroll > 0 && !app.logs.is_empty() {
                let (start, end) = app.log_window(event_rows);
                format!(" {base} {}-{}/{} ", start + 1, end, app.logs.len())
            } else {
                format!(" {base} ")
            }
        }
        (EventPaneTab::Events, false) => {
            let mut title = " Events ".to_owned();
            if app.unread_events > 0 {
                title = format!(" Events ({} unread) ", app.unread_events);
            }
            if app.events_dropped > 0 {
                title.push_str(&format!("{} dropped ", app.events_dropped));
            }
            title
        }
    };
    let event_style = if app.event_focus {
        Style::default().fg(Color::Cyan)
    } else {
        Style::default()
    };
    let event_body = match app.event_tab {
        EventPaneTab::Events => event_panel_lines(app, event_rows),
        EventPaneTab::Logs => {
            let (start, end) = app.log_window(event_rows);
            app.logs[start..end]
                .iter()
                .map(|line| Line::raw(line.clone()))
                .collect()
        }
    };
    frame.render_widget(
        Paragraph::new(event_body)
            .block(
                Block::default()
                    .borders(Borders::ALL)
                    .border_style(event_style)
                    .title(event_title),
            )
            .wrap(Wrap { trim: false }),
        vertical[event_index],
    );
    let help = match (&app.pending_write, &app.pending_call, &app.input) {
        (Some(pending), _, _) => match &pending.field {
            Some(field) => format!(
                "Confirm write {}.{field} = {}?   [y] commit / other key cancel",
                pending.name, pending.value
            ),
            None => format!(
                "Confirm write {} = {}?   [y] commit / other key cancel",
                pending.name, pending.value
            ),
        },
        (None, Some(pending), None) => format!(
            "Confirm method {}?   [y] call / other key cancel",
            pending.name
        ),
        (_, _, Some(InputMode::MethodArgs(text))) => format!(
            "Method args: {text}█   [Enter] next [Esc] cancel"
        ),
        (_, _, Some(InputMode::Filter(text))) => format!(
            "Filter: {text}█   [Enter] apply [Esc] clear   ({}/{} nodes)",
            app.visible.len(),
            app.entries.len()
        ),
        (_, _, Some(InputMode::Write(text))) => {
            format!("Write value: {text}█   [Enter] next [Esc] cancel")
        }
        (_, _, Some(InputMode::StructField { field, text })) => {
            format!("Write field {field}: {text}█   [Enter] next [Esc] cancel")
        }
        (_, _, Some(InputMode::Device(text))) => {
            format!("Add device: {text}█   [Enter] add host:port [Esc] cancel")
        }
        (_, _, Some(InputMode::GroupName(text))) => {
            format!("New watch view: {text}█   [Enter] create [Esc] cancel")
        }
        (None, None, None) if app.event_focus => {
            if app.server_monitor {
                "↑↓/jk/PgUp/PgDn/Home/End scroll · Tab log/events · x clear · Esc close\nAct q quit".into()
            } else {
                "↑↓/jk/PgUp/PgDn/Home/End · Tab events/logs · x clear · Esc close · q quit".into()
            }
        }
        (None, None, None) if app.struct_write_panel => {
            "↑↓/jk select | Enter edit | Esc close".into()
        }
        (None, None, None) if app.batch_panel => {
            "↑↓/jk select | Space toggle | a all | n none | Enter read selected | b/Esc close"
                .into()
        }
        (None, None, None) if app.group_panel => {
            "↑↓/jk select | Space toggle | Enter apply | n new view | x delete | X clear | A all | g/Esc close | q quit"
                .into()
        }
        (None, None, None) if app.active_group.is_some() => {
            "Space add/remove selected subtree | ↑↓ navigate | g apply watch views | X clear | A all | Esc finish".into()
        }
        (None, None, None) => {
            if app.discovery_focus {
                "↑↓/jk select | Enter connect | Esc/Tab back to tree | d scan | m mDNS | l LDS | a add device | q quit"
                    .into()
            } else if app.group_view {
                "Watch view | v browse tree | g watch views | ↑↓/jk select | Enter fold | i point | Tab discovery | q quit"
                    .into()
            } else if app.tabs_line.is_some() {
                "↑↓/jk select | Enter fold | i point | c call | o root | Bksp back | 1/2/3 browse | g views | v view | S save | X clear | A all | e events | Tab discovery | d scan | m mDNS | l LDS | a add | / filter | q quit"
                    .into()
            } else if app.server_monitor {
                "Nav ↑↓/jk · Enter fold · / filter · 1/2/3 browse · e log · Tab disc\nAct r read · w write · i point · c call · X clear · A all · q quit"
                    .into()
            } else {
                "↑↓/jk select | Enter fold | i point | c call | o root | Bksp back | 1/2/3 browse | g views | v view | X clear | A all | e events | Tab discovery | d scan | m mDNS | l LDS | a add | / filter | q quit"
                    .into()
            }
        }
    };
    let controls =
        Paragraph::new(help).block(Block::default().borders(Borders::ALL).title(" Controls "));
    let controls = if app.server_monitor {
        controls.wrap(Wrap { trim: true })
    } else {
        controls
    };
    frame.render_widget(controls, vertical[controls_index]);

    if app.batch_panel {
        draw_batch_panel(frame, app);
    }
    if app.struct_write_panel {
        draw_struct_write_panel(frame, app);
    }
    if app.point_page.open {
        crate::point_page::draw(frame, app);
    }
}

/// 结构点位写入的字段选择面板：首行整值 JSON，之后各字段 + 当前值。
fn draw_struct_write_panel(frame: &mut Frame, app: &App) {
    let area = frame.area();
    let width = area.width.saturating_mul(3) / 4;
    let width = width.max(40).min(area.width);
    let rows = app.struct_write_fields.len() + 1;
    let height = (rows as u16 + 2)
        .max(6)
        .min(area.height.saturating_mul(4) / 5);
    let popup = Rect::new(
        area.x + (area.width - width) / 2,
        area.y + (area.height - height) / 2,
        width,
        height,
    );
    frame.render_widget(Clear, popup);

    let point = app.selected_entry().map(|entry| entry.name.clone());
    let list_height = usize::from(popup.height.saturating_sub(2));
    let (start, end) = visible_window(rows, app.struct_write_selected, list_height);
    let items: Vec<ListItem> = (start..end)
        .map(|index| {
            if index == 0 {
                return ListItem::new("* whole value (JSON)");
            }
            let field = &app.struct_write_fields[index - 1];
            let current = point
                .as_deref()
                .and_then(|name| app.values.get(name))
                .and_then(|live| live.value.as_deref())
                .and_then(|value| comm_opcua::client::struct_field_display_from_json(value, field))
                .unwrap_or_else(|| "-".into());
            ListItem::new(format!("{field} = {current}"))
        })
        .collect();
    let mut state = ListState::default();
    if end > start {
        state.select(Some(app.struct_write_selected - start));
    }
    let title = point
        .map(|name| format!(" Write struct · {name} "))
        .unwrap_or_else(|| " Write struct ".into());
    frame.render_stateful_widget(
        List::new(items)
            .block(
                Block::default()
                    .borders(Borders::ALL)
                    .border_style(Style::default().fg(Color::Cyan))
                    .title(title),
            )
            .highlight_style(Style::default().fg(Color::Black).bg(Color::Cyan)),
        popup,
        &mut state,
    );
}

/// 批量读取面板：覆盖式弹窗，列出打开面板时的可读点位与勾选状态。
fn draw_batch_panel(frame: &mut Frame, app: &App) {
    let area = frame.area();
    let width = area.width.saturating_mul(3) / 4;
    let width = width.max(40).min(area.width);
    let height = (app.batch_points.len() as u16 + 2)
        .max(6)
        .min(area.height.saturating_mul(4) / 5);
    let popup = Rect::new(
        area.x + (area.width - width) / 2,
        area.y + (area.height - height) / 2,
        width,
        height,
    );
    frame.render_widget(Clear, popup);

    let list_height = usize::from(popup.height.saturating_sub(2));
    let (start, end) = visible_window(app.batch_points.len(), app.batch_cursor, list_height);
    let items: Vec<ListItem> = app.batch_points[start..end]
        .iter()
        .enumerate()
        .map(|(offset, (name, _))| {
            let index = start + offset;
            let mark = if app.batch_selected.contains(&index) {
                "[x]"
            } else {
                "[ ]"
            };
            ListItem::new(format!("{mark} {name}"))
        })
        .collect();
    let mut state = ListState::default();
    if end > start {
        state.select(Some(app.batch_cursor - start));
    }
    let title = format!(
        " Batch read · {}/{} selected ",
        app.batch_selected.len(),
        app.batch_points.len()
    );
    frame.render_stateful_widget(
        List::new(items)
            .block(
                Block::default()
                    .borders(Borders::ALL)
                    .border_style(Style::default().fg(Color::Cyan))
                    .title(title),
            )
            .highlight_style(Style::default().fg(Color::Black).bg(Color::Cyan)),
        popup,
        &mut state,
    );
}

/// 事件严重度着色：>=700 红、>=500 黄，其余默认。
fn event_severity_style(severity: u16) -> Style {
    if severity >= 700 {
        Style::default().fg(Color::Red)
    } else if severity >= 500 {
        Style::default().fg(Color::Yellow)
    } else {
        Style::default()
    }
}

/// Events 页签内容：最新事件在最上面，选中项高亮。
fn event_panel_lines(app: &App, rows: usize) -> Vec<Line<'static>> {
    if app.events.is_empty() {
        return vec![Line::styled(
            "No UA events yet; waiting for an EventNotifier source",
            Style::default().fg(Color::DarkGray),
        )];
    }
    let total = app.events.len();
    let selected = app.event_selected.min(total - 1);
    let start = selected
        .saturating_sub(rows / 2)
        .min(total.saturating_sub(rows));
    let now = Instant::now();
    app.events
        .iter()
        .rev()
        .skip(start)
        .take(rows)
        .enumerate()
        .map(|(offset, item)| {
            let index = start + offset;
            let age = now.duration_since(item.received_at).as_secs_f32();
            let text = format!("{:>5.1}s  {}", age, item.notification.summary());
            if index == selected {
                Line::styled(text, Style::default().fg(Color::Black).bg(Color::Cyan))
            } else {
                Line::styled(text, event_severity_style(item.notification.severity))
            }
        })
        .collect()
}

fn browse_mode_line(active: BrowseMode) -> Line<'static> {
    let mut spans = vec![Span::styled(
        "Browse  ",
        Style::default().fg(Color::DarkGray),
    )];
    for (index, mode) in [BrowseMode::Objects, BrowseMode::Views, BrowseMode::Watch]
        .into_iter()
        .enumerate()
    {
        let style = if mode == active {
            Style::default().fg(Color::Cyan).bold()
        } else {
            Style::default().fg(Color::DarkGray)
        };
        spans.push(Span::styled(
            format!("{} {}", index + 1, mode.label()),
            style,
        ));
        spans.push(Span::raw("  "));
    }
    Line::from(spans)
}

/// 监听视图面板：首行固定为 `All points`，其后是会话内命名 Watch View。
fn group_panel_lines(app: &App, start: usize, end: usize) -> Vec<Line<'static>> {
    let mut lines = Vec::new();
    if app.group_panel {
        let marker = |selected: bool| if selected { "▶" } else { " " };
        // 第 0 行是 All points，其余行对应 groups[index - 1]。
        for row in start..end {
            if row == 0 {
                let all_checked = if app.subscribe_all { "x" } else { " " };
                lines.push(Line::styled(
                    format!(
                        "{} [{all_checked}] All points",
                        marker(app.group_selected == 0)
                    ),
                    if app.group_selected == 0 {
                        Style::default().fg(Color::Cyan).bold()
                    } else {
                        Style::default()
                    },
                ));
                continue;
            }
            let Some(group) = app.groups.get(row - 1) else {
                continue;
            };
            let index = row - 1;
            let checked = if group.enabled { "x" } else { " " };
            let editing = if app.active_group == Some(index) {
                "  <- editing"
            } else {
                ""
            };
            let selected = app.group_selected == row;
            lines.push(Line::styled(
                format!(
                    "{} [{checked}] {} ({} pts){editing}",
                    marker(selected),
                    group.name,
                    group.points.len()
                ),
                if selected {
                    Style::default().fg(Color::Cyan).bold()
                } else {
                    Style::default()
                },
            ));
        }
    } else if let Some(group) = app.active_group.and_then(|index| app.groups.get(index)) {
        lines.push(Line::styled(
            format!(
                "Editing '{}' ({} pts): Space add/remove subtree, g to apply",
                group.name,
                group.points.len()
            ),
            Style::default().fg(Color::Yellow),
        ));
    }
    lines
}

#[cfg(test)]
mod tests {
    use super::{
        cpu_sparkline, draw, format_bytes, format_uptime, live_point_indices, metrics,
        point_detail, process_line, server_header_height, server_header_lines, server_metrics_line,
        summary_style, visible_window,
    };
    use crate::state::{
        App, Entry, EventPaneTab, InputMode, LiveValue, STALE_AFTER, ServerSummary,
    };
    use comm_core::PointQuality;
    use comm_opcua::client::ServerMetrics;
    use open62541::ua;
    use ratatui::{Terminal, backend::TestBackend, style::Color};
    use std::time::Instant;

    #[test]
    fn live_values_follow_group_scope_and_skip_group_headers() {
        let mut app = App::new();
        let entry = |name: &str, data_type: &str| Entry {
            name: name.into(),
            depth: 0,
            node_id: ua::NodeId::string(1, name),
            data_type: data_type.into(),
            writable: true,
            metadata: Default::default(),
        };
        app.browse_entries = vec![entry("Process.A", "Double"), entry("Process.B", "Double")];
        let group = app.create_group("drive").unwrap();
        app.groups[group].points.insert("Process.A".into());

        // 分组视图：组头不进 Live values，只显示组内点位。
        app.group_view = true;
        app.rebuild_view();
        let rows = live_point_indices(&app);
        assert_eq!(rows.len(), 1);
        assert_eq!(app.entries[rows[0]].name, "Process.A");

        // 切回全量 Browse 树（v）：范围仍生效，未订阅的 Process.B 不出现。
        app.group_view = false;
        app.rebuild_view();
        let rows = live_point_indices(&app);
        assert_eq!(rows.len(), 1);
        assert_eq!(app.entries[rows[0]].name, "Process.A");

        // 全量订阅：所有点位都显示。
        app.subscribe_all = true;
        let rows = live_point_indices(&app);
        assert_eq!(rows.len(), 2);
    }

    #[test]
    fn connection_color_separates_client_and_server_monitor_semantics() {
        // Client TUI：连接成功即绿色，自身会话数不影响颜色。
        assert_eq!(summary_style(true, Some(1), false).fg, Some(Color::Green));
        assert_eq!(summary_style(false, Some(1), false).fg, Some(Color::Yellow));

        // Server TUI：只有外部客户端（会话数 > 1）才是绿色。
        assert_eq!(summary_style(true, Some(1), true).fg, Some(Color::Yellow));
        assert_eq!(summary_style(true, Some(2), true).fg, Some(Color::Green));
        assert_eq!(summary_style(false, Some(2), true).fg, Some(Color::Yellow));
        // 会话数还没读到时不能当成“有外部客户端”，保持黄色。
        assert_eq!(summary_style(true, None, true).fg, Some(Color::Yellow));
    }

    #[test]
    fn enum_point_detail_shows_label() {
        let mut app = App::new();
        app.entries = vec![Entry {
            name: "Mode".into(),
            depth: 0,
            node_id: ua::NodeId::string(1, "Mode"),
            data_type: "ProcessMode".into(),
            writable: true,
            metadata: comm_opcua::client::PointMetadata {
                enum_values: Some(vec![
                    comm_opcua::client::EnumValue {
                        value: 0,
                        label: "Idle".into(),
                    },
                    comm_opcua::client::EnumValue {
                        value: 1,
                        label: "Running".into(),
                    },
                ]),
                ..Default::default()
            },
        }];
        app.visible = vec![0];
        app.values.insert(
            "Mode".into(),
            LiveValue::new(Some("1".into()), PointQuality::Good),
        );
        let detail = point_detail(&app, Instant::now());
        assert!(detail.contains("Value: Running (1)"), "{detail}");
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
                metadata: Default::default(),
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
    fn server_header_grows_with_internal_metrics_and_compact_mode() {
        let mut app = App::new();
        app.server_monitor = true;
        app.server_id = Some("opcua-main".into());
        app.connected = true;
        app.client_sessions = Some(2);
        app.server_metrics = Some(ServerMetrics {
            uptime_seconds: 3661,
            points: 12,
            simulation_updates: 345,
            external_writes: 7,
            write_rejects: 2,
            method_calls: 3,
            method_rejects: 1,
            event_triggers: 4,
        });
        app.process_cpu = Some(1.5);

        let compact = server_header_lines(&app, "opc.tcp://127.0.0.1:8840", Instant::now(), true);
        assert_eq!(compact.len(), 3);
        assert_eq!(server_header_height(&app, true), 5);

        let full = server_header_lines(&app, "opc.tcp://127.0.0.1:8840", Instant::now(), false);
        assert_eq!(full.len(), 5);
        assert_eq!(server_header_height(&app, false), 7);
        assert_eq!(format_uptime(3661), "01:01:01");
        assert_eq!(format_uptime(42), "00:42");
    }

    #[test]
    fn server_metrics_line_exposes_internal_counters() {
        let metrics = ServerMetrics {
            uptime_seconds: 42,
            points: 12,
            simulation_updates: 345,
            external_writes: 7,
            write_rejects: 2,
            method_calls: 3,
            method_rejects: 1,
            event_triggers: 4,
        };
        let line = server_metrics_line(&metrics);

        assert!(line.contains("Uptime 42s"));
        assert!(line.contains("Points 12"));
        assert!(line.contains("Sim updates 345"));
        assert!(line.contains("Writes 7"));
        assert!(line.contains("Rejects 2"));
        assert!(line.contains("Methods 3"));
        assert!(line.contains("Method rejects 1"));
        assert!(line.contains("Events 4"));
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
                metadata: Default::default(),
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
    fn group_panel_shows_scope_and_editing_group() {
        let mut app = App::new();
        let index = app.create_group("drive").expect("建组");
        app.groups[index]
            .points
            .insert("Process.Motor.Speed".into());

        let mut terminal = Terminal::new(TestBackend::new(120, 40)).unwrap();
        terminal
            .draw(|frame| draw(frame, &app, "opc.tcp://127.0.0.1:0", "CLIENT"))
            .unwrap();
        let compact: String = buffer_text(&terminal)
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ");
        assert!(
            compact.contains("Watch Views"),
            "勾选模式下应显示监听视图面板"
        );
        assert!(compact.contains("Editing 'drive'"));
        assert!(compact.contains("Scope"));

        app.group_panel = true;
        terminal
            .draw(|frame| draw(frame, &app, "opc.tcp://127.0.0.1:0", "CLIENT"))
            .unwrap();
        let compact: String = buffer_text(&terminal)
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ");
        assert!(compact.contains("[x] All points") || compact.contains("[ ] All points"));
        assert!(compact.contains("drive (1 pts)"));
    }

    #[test]
    fn browse_mode_line_marks_objects_views_watch() {
        let mut app = App::new();
        app.browse_mode = crate::state::BrowseMode::Views;
        let mut terminal = Terminal::new(TestBackend::new(140, 30)).unwrap();
        terminal
            .draw(|frame| draw(frame, &app, "opc.tcp://127.0.0.1:0", "CLIENT"))
            .unwrap();
        let compact: String = buffer_text(&terminal).split_whitespace().collect();
        assert!(compact.contains("Browse1Objects2Views3Watch"), "{compact}");
    }

    #[test]
    fn group_panel_scrolls_to_selected_row() {
        let mut app = App::new();
        for index in 0..20 {
            app.groups.push(crate::state::PointGroup {
                name: format!("group{index:02}"),
                enabled: true,
                points: Default::default(),
            });
        }
        app.group_panel = true;
        app.subscribe_all = false;
        app.group_selected = app.groups.len();

        let mut terminal = Terminal::new(TestBackend::new(140, 40)).unwrap();
        terminal
            .draw(|frame| draw(frame, &app, "opc.tcp://127.0.0.1:0", "CLIENT"))
            .unwrap();
        let compact: String = buffer_text(&terminal).split_whitespace().collect();
        assert!(compact.contains("group19"), "选中项应滚动到可见区域");
        assert!(!compact.contains("group00"), "窗口外首行不应渲染");
        assert!(compact.contains("WatchViews21/21"), "标题应显示选中位置");
    }

    #[test]
    fn focus_help_fits_80_columns_without_clipping() {
        // Server TUI：Controls 内高 2 行，首行不得折行挤掉第二行的 "Act q quit"。
        let mut server = App::new();
        server.server_monitor = true;
        server.event_tab = EventPaneTab::Logs;
        server.toggle_event_focus();
        let mut terminal = Terminal::new(TestBackend::new(80, 24)).unwrap();
        terminal
            .draw(|frame| draw(frame, &server, "opc.tcp://127.0.0.1:0", "SERVER"))
            .unwrap();
        let compact: String = buffer_text(&terminal).split_whitespace().collect();
        assert!(compact.contains("Escclose"), "{compact}");
        assert!(compact.contains("Actqquit"), "{compact}");

        // Client TUI：Controls 内高 1 行且不换行，必须整行落在 80 列内。
        let mut client = App::new();
        client.toggle_event_focus();
        terminal
            .draw(|frame| draw(frame, &client, "opc.tcp://127.0.0.1:0", "CLIENT"))
            .unwrap();
        let compact: String = buffer_text(&terminal).split_whitespace().collect();
        assert!(compact.contains("Escclose"), "{compact}");
        assert!(compact.contains("qquit"), "{compact}");
    }

    #[test]
    fn controls_mention_v_for_grouped_view() {
        let mut app = App::new();
        app.groups.push(crate::state::PointGroup {
            name: "drive".into(),
            enabled: true,
            points: Default::default(),
        });

        let mut terminal = Terminal::new(TestBackend::new(140, 30)).unwrap();
        terminal
            .draw(|frame| draw(frame, &app, "opc.tcp://127.0.0.1:0", "CLIENT"))
            .unwrap();
        let compact: String = buffer_text(&terminal).split_whitespace().collect();
        assert!(compact.contains("vview"), "普通视图 Controls 应提示 v view");

        app.group_view = true;
        terminal
            .draw(|frame| draw(frame, &app, "opc.tcp://127.0.0.1:0", "CLIENT"))
            .unwrap();
        let compact: String = buffer_text(&terminal).split_whitespace().collect();
        assert!(
            compact.contains("vbrowsetree"),
            "分组视图 Controls 应提示 v browse tree"
        );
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
        assert!(
            compact.contains("Discoveryfailed"),
            "失败原因应出现在发现面板"
        );
    }

    fn devices(endpoints: &[(&str, &str)]) -> Vec<crate::state::Device> {
        endpoints
            .iter()
            .map(|(group, endpoint)| crate::state::Device {
                group: (*group).into(),
                endpoint: (*endpoint).into(),
                detail: "3ms".into(),
                source: crate::state::DeviceSource::Mdns,
            })
            .collect()
    }

    #[test]
    fn dismissed_panel_is_hidden_even_with_devices() {
        let mut app = App::new();
        app.devices = devices(&[("None", "opc.tcp://192.168.1.10:4840")]);
        app.discovery_dismissed = true;

        let mut terminal = Terminal::new(TestBackend::new(120, 30)).unwrap();
        terminal
            .draw(|frame| draw(frame, &app, "opc.tcp://127.0.0.1:0", "CLIENT"))
            .unwrap();
        let text = buffer_text(&terminal);
        assert!(!text.contains("Discovery"), "收起后不应再占布局: {text}");

        // Tab 重新打开：dismissed 回到 false，设备仍在。
        app.discovery_dismissed = false;
        terminal
            .draw(|frame| draw(frame, &app, "opc.tcp://127.0.0.1:0", "CLIENT"))
            .unwrap();
        let reopened = buffer_text(&terminal);
        assert!(reopened.contains("Discovery"), "重新打开后面板应可见");
        assert!(reopened.contains("192.168.1.10"), "设备列表应仍在");
    }

    #[test]
    fn discovery_list_renders_selection_and_key_hint() {
        let mut app = App::new();
        app.devices = devices(&[
            ("none", "opc.tcp://192.168.1.10:8840"),
            ("none", "opc.tcp://192.168.1.11:8840"),
        ]);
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
        assert!(
            compact.replace(' ', "").contains("2devices"),
            "面板应显示总数: {text}"
        );
        // 键位提示只在底部 Controls，不在面板标题里重复。
        assert!(!text.contains("Tab 进入列表"), "标题不应带键位提示: {text}");
        assert!(
            compact.contains("Enterconnect"),
            "Controls 应给 Enter 提示: {text}"
        );
        assert!(
            compact.contains("Esc/Tabbacktotree"),
            "Controls 应给 Esc 提示: {text}"
        );
    }

    #[test]
    fn discovery_list_scrolls_when_many_servers() {
        let endpoints: Vec<(String, String)> = (1..=12)
            .map(|last| {
                (
                    "none".to_owned(),
                    format!("opc.tcp://192.168.1.{last}:8840"),
                )
            })
            .collect();
        let mut app = App::new();
        app.devices = endpoints
            .iter()
            .map(|(group, endpoint)| crate::state::Device {
                group: group.clone(),
                endpoint: endpoint.clone(),
                detail: "3ms".into(),
                source: crate::state::DeviceSource::Scan,
            })
            .collect();
        app.discovery_focus = true;
        app.discovery_selected = 11;

        let mut terminal = Terminal::new(TestBackend::new(110, 40)).unwrap();
        terminal
            .draw(|frame| draw(frame, &app, "opc.tcp://127.0.0.1:0", "CLIENT"))
            .unwrap();
        let compact: String = buffer_text(&terminal).split_whitespace().collect();

        // 最多 10 行窗口，页脚给出可视区间与总数。
        assert!(
            compact.replace(' ', "").contains("3-12/12total"),
            "应显示滚动区间: {compact}"
        );
        assert!(
            compact.contains("▶opc.tcp://192.168.1.12:8840"),
            "末项应被选中"
        );
        assert!(
            !compact.contains("192.168.1.2:8840(3ms"),
            "窗口外的项不渲染"
        );
    }

    #[test]
    fn discovery_selection_keeps_middle_extremes_when_long() {
        let build = |selected: usize| {
            let mut app = App::new();
            app.devices = (1..=20)
                .map(|last| crate::state::Device {
                    group: "none".into(),
                    endpoint: format!("opc.tcp://10.0.0.{last}:4840"),
                    detail: "2ms".into(),
                    source: crate::state::DeviceSource::Scan,
                })
                .collect();
            app.discovery_focus = true;
            app.discovery_selected = selected;
            app
        };

        let render = |app: &App| {
            let mut terminal = Terminal::new(TestBackend::new(110, 45)).unwrap();
            terminal
                .draw(|frame| draw(frame, app, "opc.tcp://127.0.0.1:0", "CLIENT"))
                .unwrap();
            buffer_text(&terminal)
                .split_whitespace()
                .collect::<String>()
        };

        // 选中中间项：窗口以选中项为中心（前后各 5 行）。
        let middle = render(&build(10));
        assert!(
            middle.replace(' ', "").contains("6-15/20total"),
            "中间选中应居中: {middle}"
        );
        assert!(middle.contains("▶opc.tcp://10.0.0.11:4840"));

        // 选中末项：窗口贴底，不出现越界。
        let last = render(&build(19));
        assert!(
            last.replace(' ', "").contains("11-20/20total"),
            "末项应贴底: {last}"
        );

        // 选中首项：窗口贴顶。
        let first = render(&build(0));
        assert!(
            first.replace(' ', "").contains("1-10/20total"),
            "首项应贴顶: {first}"
        );
    }

    #[test]
    fn device_rows_are_grouped_by_label() {
        let mut app = App::new();
        // 手动添加的设备穿插在扫描结果之后，渲染时应按分组归拢。
        app.devices = devices(&[("None", "opc.tcp://192.168.1.10:8840")]);
        app.devices.push(crate::state::Device {
            group: "Manual".into(),
            endpoint: "opc.tcp://10.0.0.7:8840".into(),
            detail: "manual add".into(),
            source: crate::state::DeviceSource::Manual,
        });
        app.devices.push(crate::state::Device {
            group: "None".into(),
            endpoint: "opc.tcp://192.168.1.11:8840".into(),
            detail: "3ms".into(),
            source: crate::state::DeviceSource::Scan,
        });
        app.devices.push(crate::state::Device {
            group: "Basic256Sha256".into(),
            endpoint: "opc.tcp://192.168.1.12:8840".into(),
            detail: "3ms".into(),
            source: crate::state::DeviceSource::Scan,
        });

        let mut terminal = Terminal::new(TestBackend::new(110, 40)).unwrap();
        terminal
            .draw(|frame| draw(frame, &app, "opc.tcp://127.0.0.1:0", "CLIENT"))
            .unwrap();
        let compact: String = buffer_text(&terminal).split_whitespace().collect();

        // 组标题带台数，组内设备按添加顺序排列；空 detail 的手动项也能看到。
        assert!(
            compact.replace(' ', "").contains("▾Basic256Sha256(1)"),
            "{compact}"
        );
        assert!(compact.replace(' ', "").contains("▾None(2)"), "{compact}");
        assert!(compact.replace(' ', "").contains("▾Manual(1)"), "{compact}");
        assert!(
            compact.replace(' ', "").contains("4devices"),
            "页脚给总数: {compact}"
        );
    }
    #[test]
    fn event_panel_renders_queued_event() {
        let mut app = App::new();
        app.push_event(comm_opcua::client::EventNotification {
            event_id: "event-1".into(),
            event_id_bytes: Vec::new(),
            event_type: "BaseEventType".into(),
            source_name: "Process".into(),
            severity: 600,
            time: None,
            receive_time: None,
            message: "Temperature over limit".into(),
            extra_fields: Vec::new(),
            raw_fields: vec!["event-1".into()],
        });
        app.toggle_event_focus();

        let mut terminal = Terminal::new(TestBackend::new(120, 30)).unwrap();
        terminal
            .draw(|frame| draw(frame, &app, "opc.tcp://127.0.0.1:0", "CLIENT"))
            .unwrap();
        let compact: String = buffer_text(&terminal).split_whitespace().collect();
        assert!(
            compact.contains("Temperatureoverlimit"),
            "事件消息应出现在 Events 面板: {compact}"
        );
        assert!(compact.contains("severity600"), "严重度应可见: {compact}");
        assert!(
            compact.contains("Events[focus]"),
            "面板标题应标记聚焦: {compact}"
        );
    }

    #[test]
    fn server_dashboard_renders_overview_instances_and_log() {
        let mut app = App::new();
        app.server_monitor = true;
        app.server_id = Some("opcua-main".into());
        app.connected = true;
        app.client_sessions = Some(1);
        app.server_metrics = Some(ServerMetrics {
            uptime_seconds: 42,
            points: 12,
            simulation_updates: 345,
            external_writes: 7,
            write_rejects: 2,
            method_calls: 3,
            method_rejects: 1,
            event_triggers: 4,
        });
        app.process_cpu = Some(1.5);
        app.process_rss = Some(64 * 1024 * 1024);
        app.event_tab = EventPaneTab::Logs;
        app.logs.push("[server] session audit".into());
        app.peer_servers.lock().unwrap().push(ServerSummary {
            id: "opcua-secondary".into(),
            endpoint: "opc.tcp://127.0.0.1:8841".into(),
            connected: true,
            sessions: Some(1),
            status: "Connected".into(),
        });

        let mut terminal = Terminal::new(TestBackend::new(120, 40)).unwrap();
        terminal
            .draw(|frame| {
                draw(
                    frame,
                    &app,
                    "opc.tcp://127.0.0.1:8840",
                    "OPC UA SERVER MONITOR [opcua-main]",
                )
            })
            .unwrap();
        let compact: String = buffer_text(&terminal).split_whitespace().collect();

        assert!(compact.contains("Serveroverview"), "{compact}");
        assert!(compact.contains("Serverinstances"), "{compact}");
        assert!(compact.contains("opcua-secondary"), "{compact}");
        assert!(compact.contains("Serverlog"), "{compact}");
        assert!(compact.contains("Uptime00:42"), "{compact}");
        assert!(compact.contains("Controls"), "{compact}");
    }

    #[test]
    fn process_line_formats_cpu_and_memory() {
        let mut app = App::new();
        app.process_cpu = Some(12.3);
        app.process_rss = Some(64 * 1024 * 1024);
        app.process_cpu_history.extend([0.0, 50.0, 100.0]);
        let line = process_line(&app).expect("有 CPU 采样时应显示进程行");
        assert!(line.contains("CPU 12.3%"), "{line}");
        assert!(line.contains("64M"), "{line}");
        assert!(line.contains('▁') && line.contains('█'), "{line}");
        assert_eq!(format_bytes(2 * 1024 * 1024 * 1024), "2.0G");
        assert_eq!(cpu_sparkline(&std::collections::VecDeque::new()), "");
    }
}
