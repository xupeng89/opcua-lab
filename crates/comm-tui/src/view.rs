use crate::state::{
    App, BrowseMode, Entry, EventPaneTab, InputMode, LdsServicesSnapshot, ServerPage, ServerSummary,
};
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

    for (name, value) in &app.values {
        metrics.live += 1;
        let policy = app.freshness_for_point(name);
        match value.reported_quality(now, policy) {
            PointQuality::Good => metrics.good += 1,
            PointQuality::Uncertain => metrics.uncertain += 1,
            PointQuality::Bad => metrics.bad += 1,
        }
        if value.is_stale(now, policy) {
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
    let policy = app.freshness_for_entry(e);
    let quality = live
        .map(|v| format!("{:?}", v.reported_quality(now, policy)))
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
    let io_type = e.metadata.io_type.as_deref().unwrap_or("-");
    let engineering_unit = e.metadata.engineering_unit.as_deref().unwrap_or("-");
    let stale_after = e.metadata.stale_after_ms.map_or_else(
        || format!("{} ms (client)", app.freshness.stale_after().as_millis()),
        |ms| format!("{ms} ms (server)"),
    );
    format!(
        "Name: {}\nType: {}\nKind: {}\nIoType: {}\nUnit: {}\nStaleAfter: {}\nDescription: {}\nAccess: {}\nNamespace: {}\nNode: {:?}\nValue: {}\nQuality: {}\nUpdated: {}\nSource: {}\n[i] Point page",
        e.name,
        e.data_type,
        point_kind,
        io_type,
        engineering_unit,
        stale_after,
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
    let policy = app.freshness_for_entry(entry);
    let quality = live.map(|v| v.reported_quality(now, policy));
    let stale = live.is_some_and(|v| v.is_stale(now, policy));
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

/// 日志/事件面板：Overview 页占满主体，Points 页作为底部窄条。
/// 标题随页签/聚焦/滚动位置变化；聚焦时边框青色高亮。
/// 按显示宽度把一条日志硬折成多行（CJK 等宽字符按 2 列计，口径与 ratatui 渲染一致）。
///
/// 返回的每一行宽度都 ≤ `width`，渲染时不会因 ratatui 自动折行多占行；制表符按 4 个空格展开。
fn wrap_log_line(text: &str, width: usize) -> Vec<String> {
    let width = width.max(1);
    let mut lines = Vec::new();
    let mut current = String::new();
    let mut used = 0usize;
    for ch in text.replace('\t', "    ").chars() {
        let ch_width = Span::raw(ch.to_string()).width();
        if used + ch_width > width && !current.is_empty() {
            lines.push(std::mem::take(&mut current));
            used = 0;
        }
        current.push(ch);
        used += ch_width;
    }
    if !current.is_empty() || lines.is_empty() {
        lines.push(current);
    }
    lines
}

/// 日志面板的可见窗口：按显示宽度预折行后从最新一条向上填满 `row_height` 行。
///
/// 返回 `(entry_start, entry_end, lines)`：`[entry_start, entry_end)` 是窗口内的日志条目
/// 下标（标题 `起-止/总数` 用）；`lines` 是已折好的显示行（旧→新）。最新一条日志总在最
/// 底部，除非单条自身超过整屏，否则完整显示；只有最旧那条放不下时从头部截掉，保持底部对齐。
fn log_panel_view(app: &App, width: usize, row_height: usize) -> (usize, usize, Vec<String>) {
    let total = app.logs.len();
    if total == 0 || row_height == 0 {
        return (total, total, Vec::new());
    }
    // log_scroll 按日志条目计：0 为跟随最新，1 为向上翻一条。
    let end = total - app.log_scroll.min(total.saturating_sub(1));
    let width = width.max(1);
    let mut blocks: Vec<Vec<String>> = Vec::new();
    let mut used = 0usize;
    let mut cursor = end;
    while cursor > 0 {
        let wrapped = wrap_log_line(&app.logs[cursor - 1], width);
        let remaining = row_height - used;
        if wrapped.len() <= remaining {
            used += wrapped.len();
            blocks.push(wrapped);
            cursor -= 1;
        } else {
            // 放不下整条：若是窗口最旧一条则只显示其尾部，填满剩余高度并保持底部对齐。
            if remaining > 0 {
                blocks.push(wrapped[wrapped.len() - remaining..].to_vec());
                cursor -= 1;
            }
            break;
        }
    }
    let mut lines = Vec::with_capacity(used);
    for block in blocks.into_iter().rev() {
        lines.extend(block);
    }
    (cursor, end, lines)
}

/// 单行预览：超出 `width` 时从尾部截断并补 `…`，明确提示还有内容（完整日志看 F1）。
fn preview_line(text: &str, width: usize) -> String {
    if Line::raw(text).width() <= width {
        return text.to_owned();
    }
    if width == 0 {
        return String::new();
    }
    // 留 1 列给省略号。
    let limit = width.saturating_sub(1);
    let mut out = String::new();
    let mut used = 0usize;
    for ch in text.replace('\t', "    ").chars() {
        let ch_width = Span::raw(ch.to_string()).width();
        if used + ch_width > limit {
            break;
        }
        out.push(ch);
        used += ch_width;
    }
    out.push('…');
    out
}

fn draw_event_panel(frame: &mut Frame, app: &App, area: Rect) {
    let inner_width = usize::from(area.width.saturating_sub(2)).max(1);
    let inner_height = usize::from(area.height.saturating_sub(2)).max(1);
    // 日志按显示宽度预折行、从底部向上填满面板：避免自动折行把最新几条挤出可视区。
    let log_view = (app.event_tab == EventPaneTab::Logs)
        .then(|| log_panel_view(app, inner_width, inner_height));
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
            match (&log_view, app.log_scroll > 0 && !app.logs.is_empty()) {
                (Some((start, end, _)), true) => {
                    format!(" {base} {}-{}/{} ", start + 1, end, app.logs.len())
                }
                _ => format!(" {base} "),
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
        EventPaneTab::Events => event_panel_lines(app, inner_height),
        EventPaneTab::Logs => log_view
            .map(|(_, _, lines)| lines.into_iter().map(Line::raw).collect())
            .unwrap_or_default(),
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
        area,
    );
}

/// 内置 LDS 状态块：和 Configuration 并排放在右侧，显示当前登记的服务数量与名称。
/// 标题保留 `LDS services · opc.tcp://127.0.0.1:<port>`；只在配置文件启用
/// `lds_server.enabled = true` 时由 draw_server_overview 调用。
fn draw_lds_services_panel(
    frame: &mut Frame,
    app: &App,
    area: Rect,
    snapshot: &LdsServicesSnapshot,
) {
    let endpoint = app.lds_server_endpoint.as_deref().unwrap_or("-");
    let title = format!(" LDS services · {endpoint} ");
    let body: Vec<Line> = if let Some(error) = &snapshot.error {
        vec![Line::styled(
            format!("query failed: {error}"),
            Style::default().fg(Color::Red),
        )]
    } else if snapshot.services.is_empty() && !snapshot.loaded {
        vec![Line::styled(
            "querying ...",
            Style::default().fg(Color::Yellow),
        )]
    } else {
        let mut lines = vec![Line::styled(
            format!("{} service(s)", snapshot.services.len()),
            Style::default().fg(Color::White),
        )];
        // 边框占 2 行，首行是数量，剩余高度放服务名（细灰字，不额外占布局高度）。
        let name_cap = area.height.saturating_sub(3) as usize;
        lines.extend(snapshot.services.iter().take(name_cap).map(|service| {
            Line::styled(
                format!("· {}", service.name),
                Style::default().fg(Color::DarkGray),
            )
        }));
        lines
    };
    frame.render_widget(
        Paragraph::new(body)
            .wrap(Wrap { trim: true })
            .block(Block::default().borders(Borders::ALL).title(title)),
        area,
    );
}

/// 只读配置摘要：启动快照（profile/路径/数据源/安全策略），运行期不可编辑。
fn draw_readonly_config(frame: &mut Frame, app: &App, area: Rect, rows: u16) {
    let mut config_body: Vec<Line> = if app.server_config.is_empty() {
        vec![Line::styled(
            "no config summary (host did not inject one)",
            Style::default().fg(Color::DarkGray),
        )]
    } else {
        app.server_config
            .iter()
            .map(|(label, value)| {
                Line::from(vec![
                    Span::styled(format!("{label:<12}"), Style::default().fg(Color::Cyan)),
                    Span::styled(value.clone(), Style::default().fg(Color::White)),
                ])
            })
            .collect()
    };
    config_body.truncate(rows as usize);
    frame.render_widget(
        Paragraph::new(config_body).block(
            Block::default()
                .borders(Borders::ALL)
                .title(" Configuration (read-only) "),
        ),
        area,
    );
}

/// Server TUI 首页（F1 Overview）：连接/运行摘要 + 只读配置摘要（启用内置 LDS 时
/// 右侧并排显示 LDS services 数量块）+ 实例列表，日志/事件占满剩余高度。
/// 点位浏览移到 F2 Points 页，首页不放节点树。
fn draw_server_overview(
    frame: &mut Frame,
    app: &App,
    endpoint: &str,
    now: Instant,
    peers: &[ServerSummary],
    compact: bool,
) {
    let area = frame.area();
    let header_height = server_header_height(app, compact);
    // LDS 块只在配置文件启用内置 LDS 时出现；未启用时配置摘要独占整行。
    let lds_snapshot = app.lds_server_endpoint.as_ref().map(|_| {
        app.lds_services
            .lock()
            .map(|snapshot| snapshot.clone())
            .unwrap_or_default()
    });
    // 配置摘要行数有限；小屏裁剪到 4 行，宽屏最多 10 行；空间不够时优先保住日志面板。
    let config_lines = app.server_config.len().max(1);
    let config_cap = if compact { 4 } else { 10 };
    // 实例表：仅有多实例（peer）时显示。单实例时顶部摘要已展示当前实例的
    // 连接状态、Sessions 与端点，首行完全重复，隐藏面板把高度留给日志。
    let show_instances = !peers.is_empty();
    let instances_height = if show_instances {
        ((peers.len() + 4) as u16).clamp(5, if compact { 6 } else { 10 })
    } else {
        0
    };
    // 固定区域（头、配置/实例、Controls）+ 日志 4 行之外的剩余高度给配置摘要。
    let fixed_height = header_height + instances_height + 3;
    let config_rows = (config_lines as u16).min(config_cap).min(
        area.height
            .saturating_sub(fixed_height + 4)
            .saturating_sub(2)
            .max(2),
    );
    let config_height = 2 + config_rows;
    let vertical = Layout::vertical([
        Constraint::Length(header_height),
        Constraint::Length(config_height),
        Constraint::Length(instances_height),
        Constraint::Min(4),
        Constraint::Length(3),
    ])
    .split(area);

    let header = Paragraph::new(server_header_lines(app, endpoint, now, compact)).block(
        Block::default()
            .borders(Borders::ALL)
            .title(" Server · Overview [F1] "),
    );
    frame.render_widget(header, vertical[0]);

    if let Some(snapshot) = &lds_snapshot {
        // 右侧固定一小块（够放下标题），其余宽度留给 Configuration。
        let columns =
            Layout::horizontal([Constraint::Min(24), Constraint::Length(42)]).split(vertical[1]);
        draw_readonly_config(frame, app, columns[0], config_rows);
        draw_lds_services_panel(frame, app, columns[1], snapshot);
    } else {
        draw_readonly_config(frame, app, vertical[1], config_rows);
    }

    if show_instances {
        frame.render_widget(server_instances_table(app, peers), vertical[2]);
    }
    draw_event_panel(frame, app, vertical[3]);

    let help = "F1-3 switch · ↑↓/jk scroll · Tab log/events · x clear · S security · q quit";
    frame.render_widget(
        Paragraph::new(help)
            .block(Block::default().borders(Borders::ALL).title(" Controls "))
            .wrap(Wrap { trim: true }),
        vertical[4],
    );
}

/// Server TUI F2：组服务端 View。左侧完整 Objects 节点树勾选对象/点位，中间是 View
/// 草稿列表，右侧显示当前草稿的成员与保存状态；`s` 写回 points.toml（需重启服务端生效）。
fn draw_server_views_page(
    frame: &mut Frame,
    app: &App,
    endpoint: &str,
    now: Instant,
    compact: bool,
) {
    let area = frame.area();
    let header_height = server_header_height(app, compact);
    let vertical = Layout::vertical([
        Constraint::Length(header_height),
        Constraint::Min(8),
        Constraint::Length(1),
        Constraint::Length(4),
    ])
    .split(area);

    let header = Paragraph::new(server_header_lines(app, endpoint, now, compact)).block(
        Block::default()
            .borders(Borders::ALL)
            .title(" Server · Views [F2] "),
    );
    frame.render_widget(header, vertical[0]);

    let columns = Layout::horizontal([
        Constraint::Percentage(42),
        Constraint::Percentage(26),
        Constraint::Percentage(32),
    ])
    .split(vertical[1]);

    // 左列：完整 Objects 树，Space 勾选当前草稿 View 成员。
    let draft_nodes = app
        .draft_view()
        .map(|view| view.nodes.as_slice())
        .unwrap_or(&[]);
    let list_height = usize::from(columns[0].height.saturating_sub(2));
    let (list_start, list_end) = visible_window(app.visible.len(), app.selected, list_height);
    let items: Vec<ListItem> = if app.entries.is_empty() {
        vec![ListItem::new("Connect to server to load address space")]
    } else {
        app.visible[list_start..list_end]
            .iter()
            .map(|&index| {
                let entry = &app.entries[index];
                let marker = if app.filter_text().is_none() && entry.data_type == "Object" {
                    if app.collapsed.contains(&index) {
                        "▸ "
                    } else {
                        "▾ "
                    }
                } else {
                    ""
                };
                let membership = match entry.node_id.as_string_id() {
                    Some(id) if entry.data_type != "Method" => {
                        if draft_nodes.iter().any(|node| node.as_str() == id) {
                            "[x] "
                        } else {
                            "[ ] "
                        }
                    }
                    _ => "    ",
                };
                ListItem::new(format!(
                    "{}{}{}{}",
                    "  ".repeat(entry.depth),
                    marker,
                    membership,
                    entry.name
                ))
            })
            .collect()
    };
    let mut nodes_state = ListState::default();
    if !app.entries.is_empty()
        && list_end > list_start
        && app.selected >= list_start
        && app.selected < list_end
    {
        nodes_state.select(Some(app.selected - list_start));
    }
    let nodes_title = match app.filter_text() {
        Some(_) => format!(" Nodes {}/{} ", app.visible.len(), app.entries.len()),
        None => " Nodes · Objects ".into(),
    };
    frame.render_stateful_widget(
        List::new(items)
            .block(Block::default().borders(Borders::ALL).title(nodes_title))
            .highlight_style(Style::default().fg(Color::Black).bg(Color::Cyan)),
        columns[0],
        &mut nodes_state,
    );

    // 中列：View 草稿列表。
    let views_height = usize::from(columns[1].height.saturating_sub(2));
    let (view_start, view_end) = visible_window(
        app.view_editor.views.len(),
        app.view_editor.selected,
        views_height,
    );
    let view_items: Vec<ListItem> = if app.view_editor.views.is_empty() {
        vec![ListItem::new("No server View\npress n to create")]
    } else {
        app.view_editor.views[view_start..view_end]
            .iter()
            .enumerate()
            .map(|(offset, view)| {
                let index = view_start + offset;
                let marker = if index == app.view_editor.selected {
                    "▶ "
                } else {
                    "  "
                };
                ListItem::new(format!(
                    "{marker}{}  [{} node(s)]",
                    view.display_name,
                    view.nodes.len()
                ))
            })
            .collect()
    };
    let mut views_state = ListState::default();
    if !app.view_editor.views.is_empty()
        && view_end > view_start
        && app.view_editor.selected >= view_start
        && app.view_editor.selected < view_end
    {
        views_state.select(Some(app.view_editor.selected - view_start));
    }
    let dirty = app.views_dirty();
    let views_title = if app.view_editor.views.is_empty() {
        " Views · empty ".into()
    } else {
        format!(
            " Views {}/{} · {}{} ",
            app.view_editor.selected + 1,
            app.view_editor.views.len(),
            if dirty { "UNSAVED" } else { "saved" },
            if dirty { " *" } else { "" }
        )
    };
    frame.render_stateful_widget(
        List::new(view_items)
            .block(Block::default().borders(Borders::ALL).title(views_title))
            .highlight_style(Style::default().fg(Color::Black).bg(Color::Cyan)),
        columns[1],
        &mut views_state,
    );

    // 右列：当前 View 草稿详情 / 成员列表 / 保存错误。
    let mut details: Vec<Line> = Vec::new();
    if let Some(view) = app.draft_view() {
        details.push(Line::from(vec![
            Span::styled("ID: ", Style::default().fg(Color::Cyan).bold()),
            Span::raw(view.id.clone()),
        ]));
        details.push(Line::from(vec![
            Span::styled("Display: ", Style::default().fg(Color::Cyan).bold()),
            Span::raw(view.display_name.clone()),
        ]));
        details.push(Line::from(vec![
            Span::styled("Description: ", Style::default().fg(Color::Cyan).bold()),
            Span::raw(
                view.description
                    .as_deref()
                    .filter(|text| !text.trim().is_empty())
                    .unwrap_or("(none)")
                    .to_owned(),
            ),
        ]));
        if dirty {
            details.push(Line::styled(
                "Status: UNSAVED  (s save · r reload)",
                Style::default().fg(Color::Yellow),
            ));
        } else {
            details.push(Line::styled(
                "Status: saved",
                Style::default().fg(Color::Green),
            ));
        }
        if let Some(notice) = &app.view_editor.message {
            let style = if notice.error {
                Style::default().fg(Color::Red)
            } else {
                Style::default().fg(Color::Green)
            };
            details.push(Line::styled(notice.text.clone(), style));
        }
        details.push(Line::raw(""));
        details.push(Line::styled(
            format!("Nodes ({})", view.nodes.len()),
            Style::default().fg(Color::Cyan).bold(),
        ));
        if view.nodes.is_empty() {
            details.push(Line::styled(
                "  (empty; Space on Object/Point in Nodes)",
                Style::default().fg(Color::DarkGray),
            ));
        } else {
            for node in &view.nodes {
                details.push(Line::raw(format!("  • {node}")));
            }
        }
    } else {
        details.push(Line::styled(
            "No server View draft yet.",
            Style::default().fg(Color::Yellow),
        ));
        details.push(Line::raw(""));
        details.push(Line::raw("Press n to create a View."));
        details.push(Line::raw(
            "Select Object/Point in Nodes and press Space to add/remove.",
        ));
        details.push(Line::raw(
            "Press s to write points.toml (restart the server to apply views).",
        ));
    }
    frame.render_widget(
        Paragraph::new(details)
            .block(
                Block::default()
                    .borders(Borders::ALL)
                    .title(" View details "),
            )
            .wrap(Wrap { trim: false }),
        columns[2],
    );

    // 最近一行日志，与 F3 保持一致的截断方式。
    let last = app
        .logs
        .last()
        .map(String::as_str)
        .unwrap_or("(no log yet)");
    let prefix = " Last: ";
    let preview_width = usize::from(area.width).saturating_sub(prefix.len());
    frame.render_widget(
        Paragraph::new(format!("{prefix}{}", preview_line(last, preview_width)))
            .style(Style::default().fg(Color::DarkGray)),
        vertical[2],
    );

    let help = match &app.input {
        Some(InputMode::ViewName(text)) => {
            format!("New server View: {text}█   [Enter] create [Esc] cancel")
        }
        Some(InputMode::Filter(text)) => format!(
            "Filter: {text}█   [Enter] apply [Esc] clear   ({}/{} nodes)",
            app.visible.len(),
            app.entries.len()
        ),
        _ => "Nav ↑↓/jk · Enter fold · / filter · Space add/remove node · [ ] switch View · F1 overview · F3 data\nAct n new · x delete · s save points.toml · r reload · q quit".into(),
    };
    frame.render_widget(
        Paragraph::new(help)
            .block(Block::default().borders(Borders::ALL).title(" Controls "))
            .wrap(Wrap { trim: true }),
        vertical[3],
    );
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
    // Server TUI 首页（F1 Overview）走独立布局：连接摘要 + 只读配置 + 实例 + 大幅日志；
    // F2 Views 是组服务端 View 页面；F3 ViewData 才展示节点树/实时值/详情。
    // Client TUI 恒走下面的通用布局。
    if app.server_monitor && app.server_page == ServerPage::Overview {
        draw_server_overview(frame, app, endpoint, now, &peers, compact);
        if app.batch_panel {
            draw_batch_panel(frame, app);
        }
        if app.struct_write_panel {
            draw_struct_write_panel(frame, app);
        }
        if app.point_page.open {
            crate::point_page::draw(frame, app);
        }
        return;
    }
    if app.server_monitor && app.server_page == ServerPage::Views {
        draw_server_views_page(frame, app, endpoint, now, compact);
        return;
    }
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
    let controls_height = if app.server_monitor { 4 } else { 3 };
    // 分组面板：面板焦点时显示分组列表；勾选模式下常驻显示当前分组与操作提示。
    let group_height: u16 = if app.group_panel {
        (app.groups.len() as u16 + 3).clamp(6, 12)
    } else if app.active_group.is_some() {
        3
    } else {
        0
    };
    // 走到这里时 Server TUI 必为 F3 ViewData 页（Overview/F2 Views 已在前面分流）。
    // ViewData 页不再画底部日志面板：完整日志在 F1 首页查看，这里只在 Controls 上方
    // 留一行「最近日志」显示最后一条反馈，把高度让给 Nodes / Live values / Point details。
    let server_points = app.server_monitor;
    // Client TUI 保持原有 Events 面板行为：未聚焦且有未读/丢弃时上方加一行提示。
    let event_hint =
        !server_points && !app.event_focus && (app.unread_events > 0 || app.events_dropped > 0);
    let mut constraints = vec![
        Constraint::Length(header_height),
        Constraint::Length(discovery_height),
        Constraint::Min(8),
        Constraint::Length(group_height),
    ];
    if server_points {
        constraints.push(Constraint::Length(1));
    } else {
        if event_hint {
            constraints.push(Constraint::Length(1));
        }
        constraints.push(Constraint::Length(8));
    }
    constraints.push(Constraint::Length(controls_height));
    let vertical = Layout::vertical(constraints).split(area);
    let event_index = 4 + usize::from(event_hint);
    let controls_index = if server_points { 5 } else { event_index + 1 };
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
            " Server · View Data [F3] "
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
    let nodes_title = if app.server_monitor {
        let label = app
            .active_server_view()
            .map(|view| format!("View '{}'", view.display_name))
            .unwrap_or_else(|| "All points (no View)".into());
        match app.filter_text() {
            Some(_) => format!(
                " Nodes {}/{} · {label} ",
                app.visible.len(),
                app.entries.len()
            ),
            None => format!(" Nodes · {label} "),
        }
    } else {
        match app.filter_text() {
            Some(_) => format!(
                " Nodes {}/{} · {} ",
                app.visible.len(),
                app.entries.len(),
                app.browse_root.label()
            ),
            None => format!(" Nodes · {} ", app.browse_root.label()),
        }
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
    // 实例列表已移到 F1 Overview 首页；Points 页右列整列留给点位详情。
    let detail_area = columns[2];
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
    if server_points {
        // 最近日志：最后一条缓冲文本（超宽时截断并补 `…`，不悄悄丢字）+ 未读/丢弃事件尾注。
        let last = app
            .logs
            .last()
            .map(String::as_str)
            .unwrap_or("(no log yet)");
        let prefix = " Last: ";
        let suffix = if app.unread_events > 0 || app.events_dropped > 0 {
            let dropped = if app.events_dropped > 0 {
                format!(" · {} dropped", app.events_dropped)
            } else {
                String::new()
            };
            format!("   |   Events: {} unread{dropped} (F1)", app.unread_events)
        } else {
            String::new()
        };
        let row_width = usize::from(area.width);
        let preview_width = row_width
            .saturating_sub(Line::raw(prefix).width() + Line::raw(suffix.as_str()).width());
        let text = format!("{prefix}{}{suffix}", preview_line(last, preview_width));
        let style = if suffix.is_empty() {
            Style::default().fg(Color::DarkGray)
        } else {
            Style::default().fg(Color::Yellow)
        };
        frame.render_widget(Paragraph::new(text).style(style), vertical[4]);
    } else {
        draw_event_panel(frame, app, vertical[event_index]);
    }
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
        (_, _, Some(InputMode::ViewName(text))) => {
            format!("New server View: {text}█   [Enter] create [Esc] cancel")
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
                "↑↓/jk select | Enter fold | i point | c call | o root | Bksp back | 1/2/3 browse | g views | v view | S save | s subs | X clear | A all | e events | Tab discovery | d scan | m mDNS | l LDS | a add | / filter | q quit"
                    .into()
            } else if app.server_monitor {
                "Nav ↑↓/jk · Enter fold · [ ] View · / filter · F1/F2/F3 pages\nAct r read · R visible · b batch · w write · c call · i point · q quit"
                    .into()
            } else {
                "↑↓/jk select | Enter fold | i point | c call | o root | Bksp back | 1/2/3 browse | g views | v view | s subs | X clear | A all | e events | Tab discovery | d scan | m mDNS | l LDS | a add | / filter | q quit"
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
    if app.subscription_panel.open {
        crate::subscription_view::draw_panel(frame, app);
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
        cpu_sparkline, draw, format_bytes, format_uptime, live_point_indices, log_panel_view,
        metrics, point_detail, preview_line, process_line, server_header_height,
        server_header_lines, server_metrics_line, summary_style, visible_window, wrap_log_line,
    };
    use crate::state::{
        App, Entry, InputMode, LdsServiceSummary, LdsServicesSnapshot, LiveValue, STALE_AFTER,
        ServerPage, ServerSummary,
    };
    use comm_core::PointQuality;
    use comm_opcua::client::NodeRef;
    use comm_opcua::client::ServerMetrics;
    use ratatui::{Terminal, backend::TestBackend, style::Color};
    use std::time::Instant;

    #[test]
    fn live_values_follow_group_scope_and_skip_group_headers() {
        let mut app = App::new();
        let entry = |name: &str, data_type: &str| Entry {
            name: name.into(),
            depth: 0,
            node_id: NodeRef::string(1, name),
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
            node_id: NodeRef::string(1, "Mode"),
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
                node_id: NodeRef::string(1, name),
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
                node_id: NodeRef::string(1, &format!("Point{i}")),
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
        // Server TUI ViewData 页：Controls 两行，首行不得折行挤掉第二行的 "Act q quit"。
        let mut server = App::new();
        server.server_monitor = true;
        server.set_server_page(ServerPage::ViewData);
        let mut terminal = Terminal::new(TestBackend::new(80, 24)).unwrap();
        terminal
            .draw(|frame| draw(frame, &server, "opc.tcp://127.0.0.1:0", "SERVER"))
            .unwrap();
        let compact: String = buffer_text(&terminal).split_whitespace().collect();
        assert!(compact.contains("F1/F2/F3pages"), "{compact}");
        assert!(compact.contains("Actrread"), "{compact}");
        assert!(compact.contains("qquit"), "{compact}");

        // Server TUI Overview 首页：Controls 单行，80 列内不换行截断。
        let mut overview = App::new();
        overview.server_monitor = true;
        overview.set_server_page(ServerPage::Overview);
        terminal
            .draw(|frame| draw(frame, &overview, "opc.tcp://127.0.0.1:0", "SERVER"))
            .unwrap();
        let compact: String = buffer_text(&terminal).split_whitespace().collect();
        assert!(compact.contains("F1-3switch"), "{compact}");
        assert!(compact.contains("Ssecurity"), "{compact}");
        assert!(compact.contains("qquit"), "{compact}");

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
    fn server_overview_page_renders_config_instances_and_big_log() {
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
        app.server_config = vec![
            ("Source".into(), "simulation".into()),
            ("Security".into(), "None (no encryption)".into()),
        ];
        app.logs.push("[server] session audit".into());
        app.peer_servers.lock().unwrap().push(ServerSummary {
            id: "opcua-secondary".into(),
            endpoint: "opc.tcp://127.0.0.1:8841".into(),
            connected: true,
            sessions: Some(1),
            status: "Connected".into(),
        });
        // 首页：F1 Overview，日志恒聚焦。
        app.set_server_page(ServerPage::Overview);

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

        assert!(compact.contains("Overview[F1]"), "首页页指示: {compact}");
        assert!(compact.contains("Configuration(read-only)"), "{compact}");
        assert!(
            compact.contains("simulation"),
            "配置摘要应展示数据源: {compact}"
        );
        assert!(compact.contains("Serverinstances"), "{compact}");
        assert!(compact.contains("opcua-secondary"), "{compact}");
        assert!(
            compact.contains("Serverlog[focus]"),
            "首页日志恒聚焦: {compact}"
        );
        assert!(compact.contains("Uptime00:42"), "{compact}");
        assert!(compact.contains("F1-3switch"), "首页快捷键提示: {compact}");
        // 首页不放节点树/实时值表（那些在 F2 Points 页）。
        assert!(
            !compact.contains("Livevalues"),
            "首页不应有实时值表: {compact}"
        );
        assert!(
            !compact.contains("Pointdetails"),
            "首页不应有点位详情: {compact}"
        );
        assert!(
            !compact.contains("LDSservices"),
            "未启用内置 LDS 时首页不应出现 LDS 面板: {compact}"
        );
    }

    #[test]
    fn server_overview_single_instance_hides_redundant_instances_panel() {
        let mut app = App::new();
        app.server_monitor = true;
        app.server_id = Some("opcua-main".into());
        app.connected = true;
        app.client_sessions = Some(1);
        app.server_metrics = Some(ServerMetrics {
            uptime_seconds: 42,
            points: 12,
            simulation_updates: 0,
            external_writes: 0,
            write_rejects: 0,
            method_calls: 0,
            method_rejects: 0,
            event_triggers: 0,
        });
        app.server_config = vec![("Source".into(), "simulation".into())];
        app.set_server_page(ServerPage::Overview);

        let mut terminal = Terminal::new(TestBackend::new(120, 40)).unwrap();
        terminal
            .draw(|frame| draw(frame, &app, "opc.tcp://127.0.0.1:8850", "SERVER"))
            .unwrap();
        let compact: String = buffer_text(&terminal).split_whitespace().collect();

        assert!(
            compact.contains("opcua-main"),
            "顶部摘要应有实例名: {compact}"
        );
        assert!(
            !compact.contains("Serverinstances"),
            "单实例时不应显示与顶部摘要重复的实例面板: {compact}"
        );
        assert!(compact.contains("Serverlog[focus]"), "{compact}");
    }

    #[test]
    fn server_overview_shows_lds_services_when_builtin_lds_enabled() {
        let mut app = App::new();
        app.server_monitor = true;
        app.server_id = Some("opcua-main".into());
        app.connected = true;
        app.set_server_page(ServerPage::Overview);
        app.server_config = vec![
            ("Profile".into(), "no_security".into()),
            ("Connection".into(), "opcua-main".into()),
            ("Config".into(), "config/server-no-security.toml".into()),
            ("Points".into(), "config/points.toml".into()),
            ("Source".into(), "simulation".into()),
            (
                "LDS".into(),
                "built-in · opc.tcp://127.0.0.1:4840 · TTL 3600s".into(),
            ),
        ];
        app.lds_server_endpoint = Some("opc.tcp://127.0.0.1:4840".into());
        *app.lds_services.lock().unwrap() = LdsServicesSnapshot {
            services: vec![
                LdsServiceSummary {
                    name: "urn:dtsp:opcua:lds".into(),
                    application_type: "DiscoveryServer".into(),
                    server_uri: "urn:dtsp:opcua:lds".into(),
                    discovery_urls: vec!["opc.tcp://192.168.1.10:4840".into()],
                },
                LdsServiceSummary {
                    name: "opcua-main".into(),
                    application_type: "Server".into(),
                    server_uri: "urn:dtsp:opcua:server".into(),
                    discovery_urls: vec!["opc.tcp://192.168.1.10:8850".into()],
                },
            ],
            error: None,
            loaded: true,
        };
        app.log("Built-in LDS enabled");

        let mut terminal = Terminal::new(TestBackend::new(120, 40)).unwrap();
        terminal
            .draw(|frame| {
                draw(
                    frame,
                    &app,
                    "opc.tcp://127.0.0.1:8850",
                    "OPC UA SERVER MONITOR [opcua-main]",
                )
            })
            .unwrap();
        let raw = buffer_text(&terminal);
        let compact: String = raw.split_whitespace().collect();

        assert!(
            compact.contains("LDSservices"),
            "应显示 LDS 服务面板: {compact}"
        );
        assert!(compact.contains("opc.tcp://127.0.0.1:4840"), "{compact}");
        assert!(compact.contains("2service(s)"), "{compact}");
        assert!(compact.contains("·opcua-main"), "{compact}");
        assert!(compact.contains("·urn:dtsp:opcua:lds"), "{compact}");
        // 只显示数量和名称，不再展开 Type/Endpoint 明细。
        assert!(!compact.contains("DiscoveryServer"), "{compact}");
        assert!(
            !compact.contains("opc.tcp://192.168.1.10:8850"),
            "{compact}"
        );
        // LDS 块与 Configuration (read-only) 并排在同一行，右侧一小块。
        let title_row = raw
            .lines()
            .find(|line| line.contains("LDS services"))
            .expect("应渲染 LDS services 标题");
        assert!(
            title_row.contains("Configuration (read-only)"),
            "LDS services 应与 Configuration 并排: {title_row}"
        );
        assert!(title_row.find("Configuration").unwrap() < title_row.find("LDS services").unwrap());
        // LDS 面板不能挤掉首页的日志和控制条。
        assert!(compact.contains("Serverlog[focus]"), "{compact}");
        assert!(compact.contains("F1-3switch"), "{compact}");

        // 小屏 compact 仍保留右侧 LDS 数量块。
        let mut small = Terminal::new(TestBackend::new(100, 24)).unwrap();
        small
            .draw(|frame| draw(frame, &app, "opc.tcp://127.0.0.1:8850", "SERVER"))
            .unwrap();
        let compact_small: String = buffer_text(&small).split_whitespace().collect();
        assert!(compact_small.contains("LDSservices"), "{compact_small}");
        assert!(compact_small.contains("2service(s)"), "{compact_small}");

        // 30 行临界高度 + 完整配置摘要：配置区自动收缩，LDS 面板和日志面板都要保留。
        app.server_config = (0..9)
            .map(|index| (format!("Key{index}"), format!("value{index}")))
            .collect();
        let mut mid = Terminal::new(TestBackend::new(100, 30)).unwrap();
        mid.draw(|frame| draw(frame, &app, "opc.tcp://127.0.0.1:8850", "SERVER"))
            .unwrap();
        let mid_text: String = buffer_text(&mid).split_whitespace().collect();
        assert!(mid_text.contains("LDSservices"), "{mid_text}");
        assert!(mid_text.contains("Serverlog[focus]"), "{mid_text}");
        assert!(mid_text.contains("F1-3switch"), "{mid_text}");
    }

    #[test]
    fn server_overview_lds_panel_reports_query_state() {
        let mut app = App::new();
        app.server_monitor = true;
        app.set_server_page(ServerPage::Overview);
        app.lds_server_endpoint = Some("opc.tcp://127.0.0.1:4840".into());
        // 模拟真实配置摘要高度，保证右侧状态块有足够行展示错误文本。
        app.server_config = (0..4)
            .map(|index| (format!("Key{index}"), format!("value{index}")))
            .collect();

        let mut terminal = Terminal::new(TestBackend::new(120, 40)).unwrap();
        terminal
            .draw(|frame| draw(frame, &app, "opc.tcp://127.0.0.1:8850", "SERVER"))
            .unwrap();
        let pending: String = buffer_text(&terminal).split_whitespace().collect();
        assert!(pending.contains("querying..."), "{pending}");

        *app.lds_services.lock().unwrap() = LdsServicesSnapshot {
            error: Some("连接 LDS SecureChannel 失败: BadConnectionRefused".into()),
            ..Default::default()
        };
        terminal
            .draw(|frame| draw(frame, &app, "opc.tcp://127.0.0.1:8850", "SERVER"))
            .unwrap();
        let failed: String = buffer_text(&terminal).split_whitespace().collect();
        assert!(failed.contains("queryfailed:"), "{failed}");
        assert!(failed.contains("BadConnectionRefused"), "{failed}");
    }

    #[test]
    fn server_points_page_renders_tree_values_without_instances() {
        let mut app = App::new();
        app.server_monitor = true;
        app.server_id = Some("opcua-main".into());
        app.connected = true;
        app.entries = vec![Entry {
            name: "Process.Temperature".into(),
            depth: 0,
            node_id: NodeRef::string(1, "Temperature"),
            data_type: "Double".into(),
            writable: true,
            metadata: Default::default(),
        }];
        app.browse_entries = app.entries.clone();
        app.refresh_visible();
        app.peer_servers.lock().unwrap().push(ServerSummary {
            id: "opcua-secondary".into(),
            endpoint: "opc.tcp://127.0.0.1:8841".into(),
            connected: true,
            sessions: Some(1),
            status: "Connected".into(),
        });
        app.set_server_page(ServerPage::ViewData);
        app.log("write ok: Process.Temperature");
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

        let mut terminal = Terminal::new(TestBackend::new(120, 40)).unwrap();
        terminal
            .draw(|frame| draw(frame, &app, "opc.tcp://127.0.0.1:8840", "SERVER"))
            .unwrap();
        let compact: String = buffer_text(&terminal).split_whitespace().collect();

        assert!(
            compact.contains("ViewData[F3]"),
            "ViewData 页指示: {compact}"
        );
        assert!(
            compact.contains("Nodes"),
            "ViewData 页应有节点树: {compact}"
        );
        assert!(
            compact.contains("Livevalues"),
            "ViewData 页应有实时值表: {compact}"
        );
        assert!(
            compact.contains("Pointdetails"),
            "ViewData 页应有点位详情: {compact}"
        );
        assert!(
            compact.contains("F1/F2/F3pages"),
            "ViewData 页应提示完整日志在首页: {compact}"
        );
        // 实例列表已移到首页，次页右列整列给详情。
        assert!(
            !compact.contains("Serverinstances"),
            "次页不应有实例表: {compact}"
        );
        // 次页不再有底部日志面板，只有一行最近日志（带最近一条反馈 + 未读事件提示）。
        assert!(
            !compact.contains("Serverlog"),
            "次页不应有日志面板: {compact}"
        );
        assert!(
            compact.contains("Last:writeok:Process.Temperature"),
            "次页应显示最近一条日志: {compact}"
        );
        assert!(
            compact.contains("1unread"),
            "次页应在最近日志行提示未读事件: {compact}"
        );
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

    #[test]
    fn wrap_log_line_counts_wide_chars_as_two_columns() {
        use ratatui::text::Line;
        for (text, width) in [("中文abc", 4usize), ("abcdef", 4), ("a中b文c", 5)] {
            let wrapped = wrap_log_line(text, width);
            assert!(
                wrapped
                    .iter()
                    .all(|line| Line::raw(line.as_str()).width() <= width)
            );
            assert_eq!(wrapped.concat(), text, "折行不能丢字");
        }
        assert_eq!(wrap_log_line("中文abc", 4), vec!["中文", "abc"]);
        // 制表符展开为空格，不产生不可见宽度的占位。
        assert_eq!(wrap_log_line("a\tb", 8), vec!["a    b"]);
    }

    #[test]
    fn log_panel_view_wraps_from_bottom_keeping_newest_lines_complete() {
        let mut app = App::new();
        app.logs.push("old-0".into());
        app.logs
            .push("a very long log line that wraps into three rows at width 20?".into());
        app.logs.push("newest short".into());

        // 内宽 20、4 行：最新一条完整显示，前面放不下的旧条目整体不占位（或只余最旧一条）。
        let (start, end, lines) = log_panel_view(&app, 20, 4);
        assert_eq!(end, 3);
        assert!(lines.len() <= 4, "{lines:?}");
        assert!(lines.last().unwrap().contains("newest short"), "{lines:?}");
        assert!(
            lines.concat().replace(' ', "").contains("newestshort"),
            "{lines:?}"
        );
        assert!(start <= 2);
        // 每条渲染行都不超过内宽，Paragraph 不会再自动折行把底部挤出面板。
        for line in &lines {
            assert!(
                ratatui::text::Line::raw(line.as_str()).width() <= 20,
                "超宽: {line}"
            );
        }

        // 单条日志超过整屏高度时，从底部对齐展示它的尾部。
        let mut huge = App::new();
        huge.logs.push("0123456789012345".into());
        let (start, end, lines) = log_panel_view(&huge, 8, 1);
        assert_eq!((start, end), (0, 1));
        assert_eq!(lines, vec!["89012345"]);
    }

    #[test]
    fn preview_line_truncates_with_explicit_ellipsis() {
        use ratatui::text::Line;
        assert_eq!(preview_line("short", 10), "short");
        assert_eq!(preview_line("abcdef", 4), "abc…");
        assert!(Line::raw(preview_line("中文中文中文", 6)).width() <= 6);
        assert_eq!(preview_line("abc", 0), "");
    }

    #[test]
    fn overview_keeps_newest_log_text_visible_at_80x24() {
        let mut app = App::new();
        app.server_monitor = true;
        app.set_server_page(ServerPage::Overview);
        // 模拟启动日志：长行折行后如果按条数开窗，最新几行会被挤出面板。
        app.log("old log line that is long enough to wrap in an eighty column terminal window");
        app.log("[server] [Source] 数据源: Simulation");
        app.log("Point page: i inspects/edits /Users/xupeng/Documents/rustWorkspace/opcua-lab/config/points.toml (marked * fields write back)");
        app.log("Monitoring Server connection opcua-main (opc.tcp://127.0.0.1:8840); --server <id> selects another");
        app.log("Server process started; OPC UA monitor uses a local client connection");

        let mut terminal = Terminal::new(TestBackend::new(80, 24)).unwrap();
        terminal
            .draw(|frame| draw(frame, &app, "opc.tcp://127.0.0.1:8840", "SERVER"))
            .unwrap();
        let compact: String = buffer_text(&terminal).split_whitespace().collect();
        assert!(
            compact.contains("localclientconnection"),
            "最新一条日志必须完整可见: {compact}"
        );
        assert!(
            compact.contains("id>selectsanother"),
            "折行后的最新日志尾部不能丢: {compact}"
        );
        assert!(
            compact.contains("*fieldswriteback)"),
            "长日志折行后应保留尾部文本: {compact}"
        );
    }

    #[test]
    fn server_f2_views_page_renders_membership_and_save_state() {
        let mut app = App::new();
        app.server_monitor = true;
        app.set_server_page(ServerPage::Views);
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
                name: "Process.Temperature".into(),
                depth: 1,
                node_id: NodeRef::string(1, "Temperature"),
                data_type: "Double".into(),
                writable: true,
                metadata: Default::default(),
            },
            Entry {
                name: "Process.Pressure".into(),
                depth: 1,
                node_id: NodeRef::string(1, "Pressure"),
                data_type: "Double".into(),
                writable: false,
                metadata: Default::default(),
            },
        ];
        app.objects_entries = app.entries.clone();
        app.refresh_visible();
        app.view_editor.views = vec![comm_points::ViewConfig {
            id: "DataAccess".into(),
            namespace: None,
            browse_name: None,
            display_name: "Data Access".into(),
            description: Some("常用点位".into()),
            nodes: vec!["Temperature".into()],
        }];

        let mut terminal = Terminal::new(TestBackend::new(120, 40)).unwrap();
        terminal
            .draw(|frame| draw(frame, &app, "opc.tcp://127.0.0.1:8840", "SERVER"))
            .unwrap();
        let compact: String = buffer_text(&terminal).split_whitespace().collect();
        assert!(compact.contains("Server·Views[F2]"), "{compact}");
        assert!(compact.contains("Views1/1·UNSAVED*"), "{compact}");
        assert!(compact.contains("[x]Process.Temperature"), "{compact}");
        assert!(compact.contains("[]Process.Pressure"), "{compact}");
        assert!(compact.contains("Viewdetails"), "{compact}");
        assert!(compact.contains("常用点位"), "{compact}");
        assert!(compact.contains("ssave"), "{compact}");
    }

    #[test]
    fn server_f3_view_data_page_shows_only_active_view_tree() {
        let config: comm_points::PointsConfig = toml::from_str(
            r#"[[objects]]
id = "Process"
browse_name = "Process"
display_name = "Process"

[[points]]
id = "Temperature"
parent = "Process"
browse_name = "Temperature"
display_name = "Temperature"
data_type = "double"
initial_value = 25.0
access = "read_write"

[[points]]
id = "Pressure"
parent = "Process"
browse_name = "Pressure"
display_name = "Pressure"
data_type = "double"
initial_value = 1.2
access = "read_only"

[[views]]
id = "DataAccess"
display_name = "Data Access"
nodes = ["Temperature"]
"#,
        )
        .unwrap();
        let mut app = App::new();
        app.server_monitor = true;
        app.points_config = Some(crate::point_page::PointsConfigSnapshot {
            path: std::path::PathBuf::from("points.toml"),
            config,
            modified: None,
        });
        app.objects_entries = vec![
            Entry {
                name: "Process".into(),
                depth: 0,
                node_id: NodeRef::string(1, "Process"),
                data_type: "Object".into(),
                writable: false,
                metadata: Default::default(),
            },
            Entry {
                name: "Process.Temperature".into(),
                depth: 1,
                node_id: NodeRef::string(1, "Temperature"),
                data_type: "Double".into(),
                writable: true,
                metadata: Default::default(),
            },
            Entry {
                name: "Process.Pressure".into(),
                depth: 1,
                node_id: NodeRef::string(1, "Pressure"),
                data_type: "Double".into(),
                writable: false,
                metadata: Default::default(),
            },
        ];
        app.point_names = [
            (
                NodeRef::string(1, "Temperature"),
                "Process.Temperature".to_owned(),
            ),
            (
                NodeRef::string(1, "Pressure"),
                "Process.Pressure".to_owned(),
            ),
        ]
        .into_iter()
        .collect();
        app.active_view = Some("DataAccess".into());
        app.set_server_page(ServerPage::ViewData);
        app.prepare_server_data_page();
        assert_eq!(
            app.entries
                .iter()
                .map(|entry| entry.name.as_str())
                .collect::<Vec<_>>(),
            vec!["Process.Temperature"]
        );

        let mut terminal = Terminal::new(TestBackend::new(120, 40)).unwrap();
        terminal
            .draw(|frame| draw(frame, &app, "opc.tcp://127.0.0.1:8840", "SERVER"))
            .unwrap();
        let compact: String = buffer_text(&terminal).split_whitespace().collect();
        assert!(compact.contains("Server·ViewData[F3]"), "{compact}");
        assert!(compact.contains("View'DataAccess'"), "{compact}");
        assert!(compact.contains("Process.Temperature"), "{compact}");
        assert!(!compact.contains("Process.Pressure"), "{compact}");
        assert!(
            compact.contains("[]View"),
            "控件应提示 [ ] 切换 View: {compact}"
        );
    }
}
