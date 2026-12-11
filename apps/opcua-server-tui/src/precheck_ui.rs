//! Server TUI 启动前安全预检页。
//!
//! 预检发现致命问题时停在终端页上，用户按 `i` 调用与 CLI 相同的初始化服务，
//! 初始化成功后写回 `server.toml` 并重新加载配置。这里从不自动生成证书：
//! 没按 `i` 就不会有任何写盘动作。

use anyhow::{Context, Result};
use comm_config::{
    AppConfig, ConnectionConfig, OpcuaConnections, OpcuaRole, SecurityConfig, SecurityPathUpdate,
    load_config, set_security_paths_full,
};
use comm_opcua::security::{
    ServerSecurityPrecheck, create_local_ca, default_rejected_dir, ensure_dir_ready,
    initialize_server_certificates,
};
use comm_tui::terminal::TerminalGuard;
use crossterm::event::{self, Event, KeyCode, KeyEventKind};
use ratatui::{
    Frame,
    style::{Color, Style},
    text::{Line, Span},
    widgets::{Block, Borders, Clear, Paragraph, Wrap},
};
use std::path::{Path, PathBuf};

pub enum PrecheckAction {
    Continue,
    Quit,
}

/// 阻塞式预检页；返回 `Continue` 表示可以继续拉起 Server 子进程。
pub fn run_precheck(
    terminal: &mut TerminalGuard,
    config_path: &Path,
    connection_id: &str,
    config: &mut AppConfig,
) -> Result<PrecheckAction> {
    let mut status: Option<String> = None;
    loop {
        let opcua = config
            .enabled_opcua_by_id(OpcuaRole::Server, connection_id)
            .with_context(|| format!("未找到 OPC UA Server 连接: {connection_id}"))?;
        let report = ServerSecurityPrecheck::new(connection_id, opcua);
        if !report.has_fatal() {
            return Ok(PrecheckAction::Continue);
        }

        terminal.draw(|frame| draw_precheck(frame, &report, status.as_deref()))?;
        let key = next_key()?;
        match key {
            KeyCode::Char('i') | KeyCode::Char('I') => {
                status = Some(
                    match initialize_security(config_path, connection_id, config) {
                        Ok(lines) => lines.join("\n"),
                        Err(error) => format!("初始化失败: {error:#}"),
                    },
                );
                // 写回后重新加载：下一轮预检必须看磁盘上的最新配置。
                match load_config(config_path) {
                    Ok(updated) => *config = updated,
                    Err(error) => {
                        status = Some(format!(
                            "{}\n重新加载配置失败: {error:#}",
                            status.unwrap_or_default()
                        ));
                    }
                }
            }
            KeyCode::Char('c') | KeyCode::Char('C') => {
                status = Some(match initialize_local_ca(config_path) {
                    Ok(lines) => lines.join("\n"),
                    Err(error) => format!("创建本地 CA 失败: {error:#}"),
                });
            }
            KeyCode::Char('q') | KeyCode::Esc => return Ok(PrecheckAction::Quit),
            // 允许带着问题继续：日志会保留全部预检结果，Server 子进程自己也会报错。
            KeyCode::Enter => return Ok(PrecheckAction::Continue),
            _ => {}
        }
    }
}

fn next_key() -> Result<KeyCode> {
    loop {
        match event::read()? {
            Event::Key(key) if key.kind == KeyEventKind::Press => return Ok(key.code),
            _ => {}
        }
    }
}

/// 创建本地根 CA 并分发到默认信任目录；已存在时拒绝覆盖。
fn initialize_local_ca(config_path: &Path) -> Result<Vec<String>> {
    let pki = config_path
        .parent()
        .unwrap_or_else(|| Path::new("."))
        .join("pki");
    let ca = create_local_ca(&pki, "DTSP Local CA", "DTSP", "CN", 3650)?;
    let mut lines = vec![
        format!("已创建本地根 CA: {}", ca.certificate_path.display()),
        format!(
            "CN={} SHA256={}",
            ca.info.subject_common_name.as_deref().unwrap_or("<无>"),
            ca.info.sha256_fingerprint
        ),
    ];
    for trust in [pki.join("trust-server"), pki.join("trust-client")] {
        std::fs::create_dir_all(&trust)
            .with_context(|| format!("创建信任目录失败: {}", trust.display()))?;
        let destination = trust.join("ca.der");
        if destination.exists() {
            lines.push(format!(
                "信任目录已有 CA，未覆盖: {}",
                destination.display()
            ));
        } else {
            std::fs::copy(&ca.certificate_path, &destination)
                .with_context(|| format!("复制 CA 到信任目录失败: {}", destination.display()))?;
            lines.push(format!("已信任本地 CA: {}", destination.display()));
        }
    }
    lines.push("再按 i 初始化，叶子证书会自动用该 CA 签发".into());
    Ok(lines)
}

fn draw_precheck(frame: &mut Frame<'_>, report: &ServerSecurityPrecheck, status: Option<&str>) {
    let area = frame.area();
    let width = area.width.clamp(40, 100);
    let height = area.height.clamp(12, 22);
    let x = area.x + (area.width - width) / 2;
    let y = area.y + (area.height - height) / 2;
    let popup = ratatui::layout::Rect {
        x,
        y,
        width,
        height,
    };
    frame.render_widget(Clear, popup);

    let mut lines = vec![
        Line::from(vec![
            Span::styled("连接 ", Style::default().fg(Color::Cyan)),
            Span::raw(&report.connection_id),
            Span::raw(format!("  {}  {}", report.policy, report.endpoint)),
        ]),
        Line::from(""),
    ];
    for line in report.lines() {
        let color = if line.starts_with("[错误]") {
            Color::Red
        } else {
            Color::Yellow
        };
        lines.push(Line::from(Span::styled(line, Style::default().fg(color))));
    }
    if let Some(status) = status {
        lines.push(Line::from(""));
        for line in status.lines() {
            lines.push(Line::from(Span::styled(
                line,
                Style::default().fg(Color::Green),
            )));
        }
    }

    let widget = Paragraph::new(lines)
        .block(
            Block::default()
                .borders(Borders::ALL)
                .title(" 安全预检：证书/信任目录未就绪 "),
        )
        .wrap(Wrap { trim: false });
    frame.render_widget(widget, popup);

    let footer = Line::from(vec![
        Span::styled("c", Style::default().fg(Color::Yellow)),
        Span::raw(" 建 CA  "),
        Span::styled("i", Style::default().fg(Color::Yellow)),
        Span::raw(" 初始化  "),
        Span::styled("Enter", Style::default().fg(Color::Yellow)),
        Span::raw(" 仍要继续  "),
        Span::styled("q", Style::default().fg(Color::Yellow)),
        Span::raw(" 退出"),
    ]);
    let footer = Paragraph::new(footer).block(Block::default().borders(Borders::BOTTOM));
    let footer_area = ratatui::layout::Rect {
        x: popup.x + 1,
        y: popup.y + popup.height.saturating_sub(2),
        width: popup.width.saturating_sub(2),
        height: 1,
    };
    frame.render_widget(footer, footer_area);
}

/// 执行初始化：补齐安全路径 → 生成证书/信任目录 → 写回配置。
fn initialize_security(
    config_path: &Path,
    connection_id: &str,
    config: &AppConfig,
) -> Result<Vec<String>> {
    let opcua = config
        .enabled_opcua_by_id(OpcuaRole::Server, connection_id)
        .with_context(|| format!("未找到 OPC UA Server 连接: {connection_id}"))?;
    let pki = config_path
        .parent()
        .unwrap_or_else(|| Path::new("."))
        .join("pki");
    let existing = opcua.security.as_ref();

    let certificate = existing
        .and_then(|security| security.certificate.as_deref())
        .map(PathBuf::from)
        .unwrap_or_else(|| pki.join(format!("{connection_id}.der")));
    let private_key = existing
        .and_then(|security| security.private_key.as_deref())
        .map(PathBuf::from)
        .unwrap_or_else(|| pki.join(format!("{connection_id}.key")));
    let trust_list = existing
        .and_then(|security| security.trust_list.as_deref())
        .map(PathBuf::from)
        .unwrap_or_else(|| pki.join("trust-server"));
    let rejected_dir = default_rejected_dir(config_path);
    ensure_dir_ready(&rejected_dir)
        .with_context(|| format!("创建 rejected 目录失败: {}", rejected_dir.display()))?;

    // 先在内存里补齐路径，证书生成成功后才写回磁盘；失败时原配置保持不变。
    let mut staged = config.clone();
    for connection in &mut staged.connections {
        if let ConnectionConfig::Opcua { id, opcua, .. } = connection
            && id == connection_id
        {
            let security = opcua.security.get_or_insert_with(SecurityConfig::default);
            if security.certificate.is_none() {
                security.certificate = Some(certificate.to_string_lossy().into_owned());
            }
            if security.private_key.is_none() {
                security.private_key = Some(private_key.to_string_lossy().into_owned());
            }
            if security.trust_list.is_none() {
                security.trust_list = Some(trust_list.to_string_lossy().into_owned());
            }
        }
    }
    let connections = OpcuaConnections::from_config(&staged, OpcuaRole::Server);
    let outcomes = initialize_server_certificates(&connections, false)?;

    let mut lines = Vec::new();
    for outcome in outcomes {
        if outcome.created {
            lines.push(format!(
                "已生成 {} 的证书: {}",
                outcome.connection_id,
                outcome.certificate_path.display()
            ));
        } else {
            lines.push(format!("{} 的证书已存在，未覆盖", outcome.connection_id));
        }
        let summary = set_security_paths_full(
            config_path,
            &outcome.connection_id,
            &SecurityPathUpdate {
                certificate: Some(outcome.certificate_path),
                private_key: Some(outcome.private_key_path),
                trust_list: outcome.trust_list,
                rejected_dir: Some(rejected_dir.clone()),
                ..SecurityPathUpdate::default()
            },
        )?;
        if let Some(backup) = summary.backup {
            lines.push(format!("配置已写回（备份 {}）", backup.display()));
        }
    }
    lines.push("请把客户端 CA 放入 trust_list 后再连接；私钥不会被打印".into());
    Ok(lines)
}
