//! Server TUI 运行时安全页：只读证书信息 + rejected 信任提升。
//!
//! 面板是叠加在现有 TUI 上的一层，不改客户端共用的按键/状态模型。
//! 信任动作一律两步：先 `t` 选择方式，再按 `y` 确认；原 rejected 文件不删除。

use comm_config::{SecurityPathUpdate, set_security_paths_full};
use comm_opcua::security::{
    CertificateInfo, RejectedCertificate, SecuritySettings, TrustMode, default_rejected_dir,
    inspect_file, list_rejected_certificates, plan_server_rotation, rotate_server_leaf,
    suggested_trust_mode, trust_certificate,
};
use crossterm::event::{KeyCode, KeyEvent};
use ratatui::{
    Frame,
    layout::{Constraint, Direction, Layout, Rect},
    style::{Color, Modifier, Style},
    text::{Line, Span},
    widgets::{Block, Borders, Clear, List, ListItem, Paragraph, Wrap},
};
use std::path::{Path, PathBuf};

#[derive(Clone)]
struct PendingTrust {
    source: PathBuf,
    mode: TrustMode,
    file_name: String,
}

pub struct SecurityPanel {
    open: bool,
    config_path: PathBuf,
    connection_id: String,
    endpoint: String,
    application_uri: String,
    security: SecuritySettings,
    current: Option<CertificateInfo>,
    rejected: Vec<RejectedCertificate>,
    selected: usize,
    status: String,
    pending: Option<PendingTrust>,
    rotation_pending: bool,
}

impl SecurityPanel {
    pub fn new(
        config_path: &Path,
        connection_id: &str,
        endpoint: &str,
        application_uri: &str,
        security: &SecuritySettings,
    ) -> Self {
        let mut panel = Self {
            open: false,
            config_path: config_path.to_path_buf(),
            connection_id: connection_id.to_owned(),
            endpoint: endpoint.to_owned(),
            application_uri: application_uri.to_owned(),
            security: security.clone(),
            current: None,
            rejected: Vec::new(),
            selected: 0,
            status: "按 S 打开安全页".into(),
            pending: None,
            rotation_pending: false,
        };
        panel.refresh();
        panel
    }

    fn refresh(&mut self) {
        self.current = self
            .security
            .certificate
            .as_deref()
            .and_then(|path| inspect_file(path).ok());
        let Some(dir) = self.security.rejected_dir.as_deref() else {
            self.rejected.clear();
            self.status = "未配置 rejected_dir，按 c 写回默认路径".into();
            return;
        };
        match list_rejected_certificates(dir) {
            Ok(entries) => {
                self.rejected = entries;
                self.selected = self.selected.min(self.rejected.len().saturating_sub(1));
                self.status = format!("已读取 {} 张被拒证书", self.rejected.len());
            }
            Err(error) => self.status = format!("读取 rejected 目录失败: {error:#}"),
        }
    }

    pub fn is_open(&self) -> bool {
        self.open
    }

    /// 返回 `true` 表示按键已被安全页消费，不再传给普通 TUI。
    pub fn handle_key(&mut self, key: KeyEvent) -> bool {
        if !self.open {
            if key.code == KeyCode::Char('S') {
                self.open = true;
                self.pending = None;
                self.refresh();
                return true;
            }
            return false;
        }

        match key.code {
            KeyCode::Esc if self.rotation_pending => {
                self.rotation_pending = false;
                self.status = "已取消证书轮换".into();
                true
            }
            KeyCode::Esc | KeyCode::Char('S') => {
                self.open = false;
                self.pending = None;
                self.rotation_pending = false;
                self.status = "安全页已关闭".into();
                true
            }
            KeyCode::Up | KeyCode::Char('k') => {
                self.selected = self.selected.saturating_sub(1);
                self.pending = None;
                self.rotation_pending = false;
                true
            }
            KeyCode::Down | KeyCode::Char('j') => {
                self.selected = (self.selected + 1).min(self.rejected.len().saturating_sub(1));
                self.pending = None;
                self.rotation_pending = false;
                true
            }
            KeyCode::Home => {
                self.selected = 0;
                self.pending = None;
                self.rotation_pending = false;
                true
            }
            KeyCode::End => {
                self.selected = self.rejected.len().saturating_sub(1);
                self.pending = None;
                self.rotation_pending = false;
                true
            }
            KeyCode::Char('r') => {
                self.pending = None;
                self.rotation_pending = false;
                self.refresh();
                true
            }
            KeyCode::Char('c') => {
                self.pending = None;
                self.rotation_pending = false;
                self.write_rejected_path();
                true
            }
            KeyCode::Char('t') | KeyCode::Enter => {
                self.rotation_pending = false;
                self.prepare_trust();
                true
            }
            KeyCode::Char('R') => {
                self.pending = None;
                self.prepare_rotation();
                true
            }
            KeyCode::Char('y') => {
                if self.rotation_pending {
                    self.confirm_rotation();
                } else {
                    self.confirm_trust();
                }
                true
            }
            KeyCode::Char('n') => {
                let cancelled_rotation = self.rotation_pending;
                self.pending = None;
                self.rotation_pending = false;
                self.status = if cancelled_rotation {
                    "已取消证书轮换".into()
                } else {
                    "已取消信任操作".into()
                };
                true
            }
            _ => false,
        }
    }

    fn write_rejected_path(&mut self) {
        let rejected = default_rejected_dir(&self.config_path);
        if let Err(error) = comm_opcua::security::ensure_dir_ready(&rejected) {
            self.status = format!("创建 rejected 目录失败: {error:#}");
            return;
        }
        match set_security_paths_full(
            &self.config_path,
            &self.connection_id,
            &SecurityPathUpdate {
                rejected_dir: Some(rejected.clone()),
                ..SecurityPathUpdate::default()
            },
        ) {
            Ok(summary) => {
                self.security.rejected_dir = Some(rejected.clone());
                let message = if summary.changed {
                    format!(
                        "已写回 rejected_dir = {}（备份 {}）；约 1 秒后配置热重载",
                        rejected.display(),
                        summary
                            .backup
                            .map(|path| path.display().to_string())
                            .unwrap_or_default()
                    )
                } else {
                    format!("rejected_dir 已是 {}", rejected.display())
                };
                self.refresh();
                self.status = message;
            }
            Err(error) => self.status = format!("写回配置失败: {error:#}"),
        }
    }

    fn prepare_trust(&mut self) {
        let Some(entry) = self.rejected.get(self.selected) else {
            self.status = "没有选中的被拒证书".into();
            return;
        };
        let Some(info) = entry.info.as_ref() else {
            self.status = format!(
                "证书无法解析，不能提升信任: {}",
                entry.error.as_deref().unwrap_or("未知错误")
            );
            return;
        };
        let Some(trust_dir) = self.security.trust_list.clone() else {
            self.status = "未配置 trust_list，不能提升信任".into();
            return;
        };
        if !trust_dir.is_dir() {
            self.status = format!("信任目录不存在: {}", trust_dir.display());
            return;
        }

        let (mode, candidate) = suggested_trust_mode(info, &self.candidate_dirs());
        let source = candidate
            .map(|(path, _)| path)
            .unwrap_or_else(|| entry.path.clone());
        self.pending = Some(PendingTrust {
            source: source.clone(),
            mode,
            file_name: entry.file_name.clone(),
        });
        self.status = format!(
            "将信任{}: {}；按 y 确认，按 n 取消（原文件保留）",
            mode.label(),
            source.display()
        );
    }

    fn confirm_trust(&mut self) {
        let Some(pending) = self.pending.take() else {
            self.status = "没有待确认的信任操作；先按 t".into();
            return;
        };
        let Some(trust_dir) = self.security.trust_list.as_deref() else {
            self.status = "未配置 trust_list".into();
            return;
        };
        match trust_certificate(&pending.source, trust_dir, pending.mode) {
            Ok(promotion) => {
                let message = format!(
                    "已信任{}: {} -> {}；rejected 原文件 {} 保留，约 1 秒后热重载",
                    pending.mode.label(),
                    pending.file_name,
                    promotion.destination.display(),
                    pending.source.display()
                );
                self.refresh();
                self.status = message;
            }
            Err(error) => self.status = format!("提升信任失败: {error:#}"),
        }
    }

    fn prepare_rotation(&mut self) {
        if !self.security.is_secure() {
            self.status = "安全策略为 None，无需轮换证书".into();
            return;
        }
        let Some(certificate) = self.security.certificate.as_deref() else {
            self.status = "未配置证书路径，不能轮换".into();
            return;
        };
        if !certificate.is_file() {
            self.status = format!("当前证书不存在: {}", certificate.display());
            return;
        }
        self.rotation_pending = true;
        self.status = "轮换叶子证书会短暂断开所有客户端会话，客户端需重新验证信任；按 y 确认，按 n 取消（旧证书/私钥会备份）".into();
    }

    fn confirm_rotation(&mut self) {
        self.rotation_pending = false;
        let result = plan_server_rotation(&self.security, &self.endpoint, &self.application_uri)
            .and_then(|plan| rotate_server_leaf(&plan));
        match result {
            Ok(outcome) => {
                let message = format!(
                    "已轮换叶子证书（{}）：新 SHA256={}；备份 {} / {}；约 1 秒后热重载，客户端会短暂断线",
                    outcome.mode.label(),
                    outcome.new_info.sha256_fingerprint,
                    outcome.certificate_backup.display(),
                    outcome.private_key_backup.display()
                );
                self.refresh();
                self.status = message;
            }
            Err(error) => self.status = format!("轮换失败: {error:#}"),
        }
    }

    fn candidate_dirs(&self) -> Vec<PathBuf> {
        let mut dirs = Vec::new();
        if let Some(trust) = &self.security.trust_list {
            dirs.push(trust.clone());
            if let Some(parent) = trust.parent() {
                dirs.push(parent.to_path_buf());
                dirs.push(parent.join("ca"));
            }
        }
        dirs
    }

    /// 叠加在普通 TUI 帧之上。
    pub fn draw(&self, frame: &mut Frame<'_>) {
        if !self.open {
            return;
        }
        let area = frame.area();
        let width = area.width.clamp(60, 120);
        let height = area.height.clamp(20, 30);
        let popup = Rect {
            x: area.x + (area.width - width) / 2,
            y: area.y + (area.height - height) / 2,
            width,
            height,
        };
        frame.render_widget(Clear, popup);
        frame.render_widget(
            Block::default()
                .borders(Borders::ALL)
                .title(format!(" 安全页 · {} ", self.connection_id)),
            popup,
        );

        let inner = Rect {
            x: popup.x + 1,
            y: popup.y + 1,
            width: popup.width.saturating_sub(2),
            height: popup.height.saturating_sub(2),
        };
        let chunks = Layout::default()
            .direction(Direction::Vertical)
            .constraints([
                Constraint::Length(5),
                Constraint::Min(4),
                Constraint::Length(6),
                Constraint::Length(3),
            ])
            .split(inner);

        let certificate = self
            .security
            .certificate
            .as_ref()
            .map(|path| path.display().to_string())
            .unwrap_or_else(|| "<未配置>".into());
        let trust = self
            .security
            .trust_list
            .as_ref()
            .map(|path| path.display().to_string())
            .unwrap_or_else(|| "<未配置>".into());
        let rejected_dir = self
            .security
            .rejected_dir
            .as_ref()
            .map(|path| path.display().to_string())
            .unwrap_or_else(|| "<未配置>".into());
        let certificate_summary = self
            .current
            .as_ref()
            .map(|info| {
                format!(
                    "CN={} 签发={} 自签名={} 指纹={}",
                    info.subject_common_name.as_deref().unwrap_or("<无>"),
                    info.issuer_common_name.as_deref().unwrap_or("<无>"),
                    info.self_signed,
                    info.sha256_fingerprint.chars().take(16).collect::<String>()
                )
            })
            .unwrap_or_else(|| "当前证书无法解析".into());
        let header = Paragraph::new(vec![
            Line::from(format!(
                "策略={:?} 模式={:?}",
                self.security.policy, self.security.mode
            )),
            Line::from(format!("证书: {certificate}")),
            Line::from(certificate_summary),
            Line::from(format!(
                "信任目录: {trust} | rejected: {rejected_dir} ({})",
                self.rejected.len()
            )),
        ])
        .wrap(Wrap { trim: false });
        frame.render_widget(header, chunks[0]);

        let items = self
            .rejected
            .iter()
            .enumerate()
            .map(|(index, entry)| {
                let selected = index == self.selected;
                let style = if selected {
                    Style::default()
                        .fg(Color::Yellow)
                        .add_modifier(Modifier::REVERSED)
                } else {
                    Style::default()
                };
                let issuer = entry
                    .info
                    .as_ref()
                    .and_then(|info| info.issuer_common_name.as_deref())
                    .unwrap_or("?");
                let fingerprint: String = entry
                    .info
                    .as_ref()
                    .map(|info| info.sha256_fingerprint.chars().take(12).collect())
                    .unwrap_or_else(|| "------------".into());
                ListItem::new(Line::from(Span::styled(
                    format!(
                        "{:>2}. {:<20} 签发={:<16} {}",
                        index + 1,
                        entry.display_name(),
                        issuer,
                        fingerprint
                    ),
                    style,
                )))
            })
            .collect::<Vec<_>>();
        let list = if items.is_empty() {
            List::new(vec![ListItem::new("rejected 目录为空：暂无被拒客户端证书")])
        } else {
            List::new(items)
        };
        frame.render_widget(list, chunks[1]);

        let detail = self
            .rejected
            .get(self.selected)
            .map(|entry| {
                if let Some(info) = &entry.info {
                    vec![
                        Line::from(format!("文件: {}", entry.file_name)),
                        Line::from(format!(
                            "CN={} 签发={} 自签名={}",
                            info.subject_common_name.as_deref().unwrap_or("<无>"),
                            info.issuer_common_name.as_deref().unwrap_or("<无>"),
                            info.self_signed
                        )),
                        Line::from(format!(
                            "有效期(unix)={}..{} SHA256={}",
                            info.not_before_unix, info.not_after_unix, info.sha256_fingerprint
                        )),
                    ]
                } else {
                    vec![
                        Line::from(format!("文件: {}", entry.file_name)),
                        Line::from(format!(
                            "无法解析: {}",
                            entry.error.as_deref().unwrap_or("?")
                        )),
                    ]
                }
            })
            .unwrap_or_else(|| vec![Line::from("选择一张被拒证书查看详情")]);
        frame.render_widget(
            Paragraph::new(detail)
                .wrap(Wrap { trim: false })
                .block(Block::default().borders(Borders::TOP).title(" 选中证书 ")),
            chunks[2],
        );

        let footer = vec![
            Line::from(self.status.as_str()),
            Line::from(
                "↑/↓ 选择 | t 信任方式 → y 确认 | R 轮换叶子 → y 确认 | n 取消 | r 刷新 | c 写回 rejected_dir | S/Esc 关闭",
            ),
        ];
        frame.render_widget(Paragraph::new(footer).wrap(Wrap { trim: false }), chunks[3]);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crossterm::event::{KeyEvent, KeyModifiers};

    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    fn panel() -> SecurityPanel {
        SecurityPanel::new(
            Path::new("config/server.toml"),
            "server-a",
            "opc.tcp://127.0.0.1:4840",
            "urn:test:server",
            &SecuritySettings::default(),
        )
    }

    #[test]
    fn security_key_toggles_panel_and_consumes_keys_only_when_open() {
        let mut panel = panel();
        assert!(!panel.open);
        assert!(panel.handle_key(key(KeyCode::Char('S'))));
        assert!(panel.open);
        assert!(panel.handle_key(key(KeyCode::Esc)));
        assert!(!panel.open);
        assert!(!panel.handle_key(key(KeyCode::Char('r'))));
    }

    #[test]
    fn rotation_is_refused_for_insecure_profile() {
        let mut panel = panel();
        panel.handle_key(key(KeyCode::Char('S')));
        assert!(panel.handle_key(key(KeyCode::Char('R'))));
        assert!(!panel.rotation_pending);
        assert!(panel.status.contains("无需轮换"));
    }

    #[test]
    fn trust_requires_selection_and_confirmation() {
        let mut panel = panel();
        panel.handle_key(key(KeyCode::Char('S')));
        assert!(panel.handle_key(key(KeyCode::Char('t'))));
        assert!(panel.pending.is_none());
        assert!(panel.status.contains("没有选中的"));
        assert!(panel.handle_key(key(KeyCode::Char('y'))));
        assert!(panel.status.contains("没有待确认"));
    }
}
