//! Server TUI 运行时安全页：只读证书信息 + rejected 信任提升。
//!
//! 面板是叠加在现有 TUI 上的一层，不改客户端共用的按键/状态模型。
//! 信任动作一律两步：先 `t` 选择方式，再按 `y` 确认；原 rejected 文件不删除。

use comm_config::{SecurityPathUpdate, set_security_paths_full};
use comm_opcua::security::{
    CertificateInfo, CertificateSpec, RejectedCertificate, SecuritySettings, TrustMode,
    TrustedCertificate, default_rejected_dir, format_unix_utc_date, import_signed_certificate,
    inspect_file, list_rejected_certificates, list_trusted_certificates, load_local_ca,
    plan_server_rotation, rotate_server_leaf, sign_csr, suggested_trust_mode,
    trust_server_certificate,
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
    /// 等待信任的原始叶子证书（rejected 目录内）。
    certificate: PathBuf,
    /// 选中的签发 CA；找不到 CA 时等于叶子证书。
    source: PathBuf,
    mode: TrustMode,
    file_name: String,
}

#[derive(Clone)]
enum ImportMode {
    Certificate(String),
    PrivateKey { certificate: PathBuf, input: String },
    Csr(String),
}

impl ImportMode {
    fn prompt(&self) -> &'static str {
        match self {
            Self::Certificate(_) => "待导入证书路径（DER/PEM）",
            Self::PrivateKey { .. } => "对应私钥路径（DER/PEM）",
            Self::Csr(_) => "待签发 CSR 路径",
        }
    }

    fn input(&self) -> &str {
        match self {
            Self::Certificate(input) | Self::PrivateKey { input, .. } | Self::Csr(input) => input,
        }
    }

    fn input_mut(&mut self) -> &mut String {
        match self {
            Self::Certificate(input) | Self::PrivateKey { input, .. } | Self::Csr(input) => input,
        }
    }
}

#[derive(Clone)]
struct PendingImport {
    certificate: PathBuf,
    private_key: PathBuf,
}

pub struct SecurityPanel {
    open: bool,
    config_path: PathBuf,
    connection_id: String,
    endpoint: String,
    application_uri: String,
    security: SecuritySettings,
    current: Option<CertificateInfo>,
    trusts: Vec<TrustedCertificate>,
    rejected: Vec<RejectedCertificate>,
    selected: usize,
    status: String,
    pending: Option<PendingTrust>,
    rotation_pending: bool,
    import_mode: Option<ImportMode>,
    import_pending: Option<PendingImport>,
    sign_pending: Option<PathBuf>,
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
            trusts: Vec::new(),
            rejected: Vec::new(),
            selected: 0,
            status: "按 S 打开安全页".into(),
            pending: None,
            rotation_pending: false,
            import_mode: None,
            import_pending: None,
            sign_pending: None,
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
        self.trusts = self
            .security
            .trust_list
            .as_deref()
            .map(list_trusted_certificates)
            .unwrap_or_default();
        let Some(dir) = self.security.rejected_dir.as_deref() else {
            self.rejected.clear();
            self.status = "未配置 rejected_dir，按 c 写回默认路径".into();
            return;
        };
        match list_rejected_certificates(dir) {
            Ok(entries) => {
                let trusted: std::collections::HashSet<&str> = self
                    .trusts
                    .iter()
                    .filter_map(|entry| entry.info.as_ref())
                    .map(|info| info.sha256_fingerprint.as_str())
                    .collect();
                // 提升信任后 rejected 原文件按设计保留作审计；列表中不再重复展示已信任项。
                self.rejected = entries
                    .into_iter()
                    .filter(|entry| {
                        entry
                            .info
                            .as_ref()
                            .is_none_or(|info| !trusted.contains(info.sha256_fingerprint.as_str()))
                    })
                    .collect();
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

        if self.import_mode.is_some() {
            return self.handle_import_input(key);
        }

        if self.sign_pending.is_some() {
            match key.code {
                KeyCode::Char('y') | KeyCode::Char('Y') => self.confirm_sign(),
                KeyCode::Char('n') | KeyCode::Char('N') | KeyCode::Esc => {
                    self.sign_pending = None;
                    self.status = "已取消 CSR 签发".into();
                }
                _ => {}
            }
            return true;
        }

        if self.import_pending.is_some() {
            match key.code {
                KeyCode::Char('y') | KeyCode::Char('Y') => self.confirm_import(),
                KeyCode::Char('n') | KeyCode::Char('N') | KeyCode::Esc => {
                    self.import_pending = None;
                    self.status = "已取消导入".into();
                }
                _ => {}
            }
            return true;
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
                self.import_mode = None;
                self.import_pending = None;
                self.sign_pending = None;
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
            KeyCode::Char('a') => {
                self.pending = None;
                self.rotation_pending = false;
                self.start_sign();
                true
            }
            KeyCode::Char('i') => {
                self.pending = None;
                self.rotation_pending = false;
                self.start_import();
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

    fn start_sign(&mut self) {
        if !self.security.is_secure() {
            self.status = "安全策略为 None，无需签发 CSR".into();
            return;
        }
        if !self.security.certificate_groups.is_empty() {
            self.status = "服务端暂不支持多证书组；请使用单证书配置".into();
            return;
        }
        self.import_mode = Some(ImportMode::Csr(String::new()));
        self.status = "输入待签发的 CSR 路径，Enter 后按 y 用本地 CA 签发".into();
    }

    fn start_import(&mut self) {
        if !self.security.is_secure() {
            self.status = "安全策略为 None，无需导入证书".into();
            return;
        }
        if !self.security.certificate_groups.is_empty() {
            self.status = "服务端暂不支持多证书组；请使用单证书配置".into();
            return;
        }
        self.import_mode = Some(ImportMode::Certificate(String::new()));
        self.status = "输入待导入证书路径，Enter 继续，Esc 取消".into();
    }

    fn handle_import_input(&mut self, key: KeyEvent) -> bool {
        if self.import_mode.is_none() {
            return false;
        }
        match key.code {
            KeyCode::Esc => {
                self.import_mode = None;
                self.status = "已取消导入".into();
            }
            KeyCode::Enter => self.finish_import_input(),
            KeyCode::Backspace => {
                if let Some(mode) = self.import_mode.as_mut() {
                    mode.input_mut().pop();
                }
            }
            KeyCode::Char(character) => {
                if let Some(mode) = self.import_mode.as_mut() {
                    mode.input_mut().push(character);
                }
            }
            _ => {}
        }
        true
    }

    fn finish_import_input(&mut self) {
        let Some(mode) = self.import_mode.clone() else {
            return;
        };
        let input = mode.input().trim().to_owned();
        if input.is_empty() {
            self.status = "路径不能为空".into();
            return;
        }
        match mode {
            ImportMode::Certificate(_) => {
                self.import_mode = Some(ImportMode::PrivateKey {
                    certificate: PathBuf::from(input),
                    input: String::new(),
                });
                self.status = "输入对应私钥路径，Enter 校验后待确认".into();
            }
            ImportMode::PrivateKey { certificate, .. } => {
                self.import_mode = None;
                self.import_pending = Some(PendingImport {
                    certificate,
                    private_key: PathBuf::from(input),
                });
                self.status = "按 y 校验并回填证书/私钥，n 取消（会先备份旧文件）".into();
            }
            ImportMode::Csr(_) => {
                self.import_mode = None;
                self.sign_pending = Some(PathBuf::from(input));
                self.status = "按 y 用本地 CA 签发 CSR，n 取消".into();
            }
        }
    }

    fn target_paths(&self) -> (PathBuf, PathBuf) {
        let pki = self
            .config_path
            .parent()
            .map(|parent| parent.join("pki"))
            .unwrap_or_else(|| PathBuf::from("config/pki"));
        (
            self.security
                .certificate
                .clone()
                .unwrap_or_else(|| pki.join("server.der")),
            self.security
                .private_key
                .clone()
                .unwrap_or_else(|| pki.join("server.key")),
        )
    }

    fn confirm_sign(&mut self) {
        let Some(csr_path) = self.sign_pending.take() else {
            self.status = "没有待签发的 CSR".into();
            return;
        };
        let pki = self
            .config_path
            .parent()
            .map(|parent| parent.join("pki"))
            .unwrap_or_else(|| PathBuf::from("config/pki"));
        let ca = match load_local_ca(&pki) {
            Ok(Some(ca)) => ca,
            Ok(None) => {
                self.status = format!(
                    "未找到本地根 CA: {}；先执行 opcua-server --init-ca",
                    pki.join("ca").display()
                );
                return;
            }
            Err(error) => {
                self.status = format!("加载本地 CA 失败: {error:#}");
                return;
            }
        };
        let spec = match CertificateSpec::for_server(&self.endpoint, &self.application_uri) {
            Ok(spec) => spec,
            Err(error) => {
                self.status = format!("构造证书描述失败: {error:#}");
                return;
            }
        };
        let certificate = csr_path.with_extension("der");
        match sign_csr(&ca, &csr_path, &certificate, &spec, false) {
            Ok(outcome) => {
                self.status = format!(
                    "已签发 {} -> {}；SHA256={}；请求方私钥不变，按 i 回填证书",
                    csr_path.display(),
                    outcome.certificate_path.display(),
                    outcome.info.sha256_fingerprint
                );
            }
            Err(error) => self.status = format!("签发失败: {error:#}"),
        }
    }

    fn confirm_import(&mut self) {
        let Some(pending) = self.import_pending.take() else {
            self.status = "没有待确认的导入".into();
            return;
        };
        let (certificate, private_key) = self.target_paths();
        let spec = match CertificateSpec::for_server(&self.endpoint, &self.application_uri) {
            Ok(spec) => spec,
            Err(error) => {
                self.status = format!("构造证书描述失败: {error:#}");
                return;
            }
        };
        let outcome = match import_signed_certificate(
            &pending.certificate,
            &pending.private_key,
            &certificate,
            &private_key,
            &spec,
            &self.endpoint,
        ) {
            Ok(outcome) => outcome,
            Err(error) => {
                self.status = format!("导入失败: {error:#}");
                return;
            }
        };
        match set_security_paths_full(
            &self.config_path,
            &self.connection_id,
            &SecurityPathUpdate {
                certificate: Some(certificate.clone()),
                private_key: Some(private_key.clone()),
                ..SecurityPathUpdate::default()
            },
        ) {
            Ok(summary) => {
                self.security.certificate = Some(certificate.clone());
                self.security.private_key = Some(private_key.clone());
                self.refresh();
                let mut message = format!(
                    "已回填外部签发证书: {} / {}；SHA256={}",
                    certificate.display(),
                    private_key.display(),
                    outcome.info.sha256_fingerprint
                );
                if let Some(backup) = outcome.certificate_backup {
                    message.push_str(&format!("；旧证书备份 {}", backup.display()));
                }
                if let Some(backup) = outcome.private_key_backup {
                    message.push_str(&format!("；旧私钥备份 {}", backup.display()));
                }
                if summary.changed {
                    message.push_str("；server.toml 已写回");
                }
                message.push_str("；证书/私钥已替换，需重启 Server 后生效");
                self.status = message;
            }
            Err(error) => self.status = format!("写回配置失败: {error:#}"),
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
                        "已写回 rejected_dir = {}（备份 {}）；需重启 Server 后生效",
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
        if entry.info.is_none() {
            self.status = format!(
                "证书无法解析，不能提升信任: {}",
                entry.error.as_deref().unwrap_or("未知错误")
            );
            return;
        }
        let Some(trust_dir) = self.security.trust_list.clone() else {
            self.status = "未配置 trust_list，不能提升信任".into();
            return;
        };
        if !trust_dir.is_dir() {
            self.status = format!("信任目录不存在: {}", trust_dir.display());
            return;
        }

        let Ok(certificate_bytes) = std::fs::read(&entry.path) else {
            self.status = format!("读取被拒证书失败: {}", entry.path.display());
            return;
        };
        let (mode, candidate) = suggested_trust_mode(&certificate_bytes, &self.candidate_dirs());
        let source = candidate
            .map(|(path, _)| path)
            .unwrap_or_else(|| entry.path.clone());
        self.pending = Some(PendingTrust {
            certificate: entry.path.clone(),
            source: source.clone(),
            mode,
            file_name: entry.file_name.clone(),
        });
        self.status = format!(
            "将信任{}并把叶子证书写入 trust_list（服务端按叶子指纹匹配必需）: {}；按 y 确认，按 n 取消（原文件保留）",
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
        let issuer = (pending.mode == TrustMode::Issuer).then_some(pending.source.as_path());
        match trust_server_certificate(&pending.certificate, trust_dir, issuer) {
            Ok(promotion) => {
                let mut written = vec![format!(
                    "叶子证书 -> {}",
                    promotion.leaf.destination.display()
                )];
                if let Some(issuer) = &promotion.issuer {
                    written.push(format!("签发 CA -> {}", issuer.destination.display()));
                }
                let message = format!(
                    "已信任{}: {}；写入 {}；rejected 原文件 {} 保留，需重启 Server 后生效",
                    pending.mode.label(),
                    pending.file_name,
                    written.join("，"),
                    pending.certificate.display()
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
                    "已轮换叶子证书（{}）：新 SHA256={}；备份 {} / {}；需重启 Server 后生效，客户端会短暂断线",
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
                Constraint::Length(6),
                Constraint::Min(4),
                Constraint::Length(5),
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
        let trust_summary = if self.trusts.is_empty() {
            "空".to_owned()
        } else {
            let valid = self
                .trusts
                .iter()
                .filter_map(|trusted| trusted.info.as_ref())
                .collect::<Vec<_>>();
            match valid.iter().min_by_key(|info| info.not_after_unix) {
                Some(info) => format!(
                    "{} 张，最近到期 {}",
                    valid.len(),
                    format_unix_utc_date(info.not_after_unix)
                ),
                None => format!("{} 张，均无法解析", self.trusts.len()),
            }
        };
        let certificate_summary = self
            .current
            .as_ref()
            .map(|info| {
                format!(
                    "CN={} 签发={} 自签名={} 到期={} 指纹={}",
                    info.subject_common_name.as_deref().unwrap_or("<无>"),
                    info.issuer_common_name.as_deref().unwrap_or("<无>"),
                    info.self_signed,
                    format_unix_utc_date(info.not_after_unix),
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
            Line::from(self.current.as_ref().map_or_else(
                || "SAN: <无>".into(),
                |info| {
                    format!(
                        "SAN: URI={} DNS={} IP={}",
                        info.application_uris.join(","),
                        info.dns_names.join(","),
                        info.ip_addresses
                            .iter()
                            .map(ToString::to_string)
                            .collect::<Vec<_>>()
                            .join(",")
                    )
                },
            )),
            Line::from(format!(
                "信任目录: {trust}（{trust_summary}） | rejected: {rejected_dir} ({})",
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
                            "有效期={}..{} SHA256={}",
                            format_unix_utc_date(info.not_before_unix),
                            format_unix_utc_date(info.not_after_unix),
                            info.sha256_fingerprint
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

        let help = if let Some(mode) = &self.import_mode {
            format!(
                "{}: {}_ | Enter 继续 | Esc 取消",
                mode.prompt(),
                mode.input()
            )
        } else if self.import_pending.is_some() {
            "y 校验并回填外部证书 | n/Esc 取消".into()
        } else {
            "↑/↓ 选择 | a 代签 CSR | i 导入外部证书 | t 信任 → y | R 轮换 → y | n 取消 | r 刷新 | c 写回 rejected_dir | S/Esc 关闭".into()
        };
        let footer = vec![Line::from(self.status.as_str()), Line::from(help)];
        frame.render_widget(Paragraph::new(footer).wrap(Wrap { trim: false }), chunks[3]);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use comm_config::ConnectionConfig;
    use comm_opcua::security::{
        SecurityMode, SecurityPolicy, create_local_ca, generate_csr, generate_self_signed,
        issue_leaf, write_generated,
    };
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
    fn refresh_reads_trust_certificate_summary() {
        let directory = temp_dir("trust-summary");
        let trust = directory.join("trust");
        std::fs::create_dir_all(&trust).unwrap();
        let spec = CertificateSpec::for_client("urn:test:trusted");
        let generated = generate_self_signed(&spec).unwrap();
        std::fs::write(trust.join("trusted.der"), generated.certificate_der).unwrap();
        let security = SecuritySettings {
            trust_list: Some(trust),
            ..SecuritySettings::default()
        };
        let panel = SecurityPanel::new(
            Path::new("config/server.toml"),
            "server-a",
            "opc.tcp://127.0.0.1:4840",
            "urn:test:server",
            &security,
        );
        assert_eq!(panel.trusts.len(), 1);
        assert_eq!(
            panel.trusts[0]
                .info
                .as_ref()
                .unwrap()
                .subject_common_name
                .as_deref(),
            Some("trusted")
        );
        let _ = std::fs::remove_dir_all(directory);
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

    fn temp_dir(name: &str) -> PathBuf {
        use std::time::{SystemTime, UNIX_EPOCH};
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("系统时间应晚于 UNIX_EPOCH")
            .as_nanos();
        let path = std::env::temp_dir().join(format!(
            "opcua-server-tui-{name}-{}-{nanos}",
            std::process::id()
        ));
        std::fs::create_dir_all(&path).expect("创建临时目录失败");
        path
    }

    /// 复制仓库里的 8840 实例配置及其公共配置到临时目录，返回入口文件路径。
    /// 入口文件的 `extends = "server_common.toml"` 按所在目录解析，所以两份都要拷。
    fn copy_secure_config(directory: &Path) -> PathBuf {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../config");
        let config_path = directory.join("server_8840.toml");
        std::fs::copy(root.join("server_8840.toml"), &config_path).expect("复制配置失败");
        std::fs::copy(
            root.join("server_common.toml"),
            directory.join("server_common.toml"),
        )
        .expect("复制公共配置失败");
        config_path
    }

    #[test]
    fn trust_promotion_writes_leaf_and_issuer_for_server() {
        if std::process::Command::new("openssl")
            .arg("version")
            .output()
            .is_err()
        {
            return;
        }
        let directory = temp_dir("trust-both");
        let config_path = directory.join("config/server.toml");
        std::fs::create_dir_all(config_path.parent().unwrap()).unwrap();
        let pki = directory.join("config/pki");
        let ca = create_local_ca(&pki, "Panel Trust CA", "DTSP", "CN", 365).unwrap();
        let leaf = issue_leaf(&ca, &CertificateSpec::for_client("urn:test:client")).unwrap();
        let trust = pki.join("trust-server");
        let rejected = pki.join("rejected");
        std::fs::create_dir_all(&trust).unwrap();
        std::fs::create_dir_all(&rejected).unwrap();
        std::fs::write(rejected.join("client.der"), &leaf.certificate_der).unwrap();

        let security = SecuritySettings {
            trust_list: Some(trust.clone()),
            rejected_dir: Some(rejected),
            ..SecuritySettings::default()
        };
        let mut panel = SecurityPanel::new(
            &config_path,
            "server-a",
            "opc.tcp://127.0.0.1:8840",
            "urn:test:server",
            &security,
        );
        assert_eq!(panel.rejected.len(), 1);
        assert!(panel.handle_key(key(KeyCode::Char('S'))));
        assert!(panel.handle_key(key(KeyCode::Char('t'))));
        assert!(panel.status.contains("叶子证书"), "{}", panel.status);
        assert!(panel.handle_key(key(KeyCode::Char('y'))));
        assert!(panel.status.contains("需重启 Server"), "{}", panel.status);
        assert!(panel.status.contains("签发 CA"), "{}", panel.status);

        let names = std::fs::read_dir(&trust)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect::<Vec<_>>();
        assert!(
            names.iter().any(|name| name.starts_with("issuer-")),
            "{names:?}"
        );
        assert!(
            names.iter().any(|name| name.starts_with("trusted-")),
            "{names:?}"
        );
        assert!(
            comm_opcua::security::is_certificate_trusted(&leaf.certificate_der, &trust).unwrap()
        );
        let _ = std::fs::remove_dir_all(directory);
    }

    #[test]
    fn sign_csr_with_panel_ca_writes_certificate() {
        let directory = temp_dir("sign-csr");
        let config_path = copy_secure_config(&directory);
        let pki = directory.join("pki");
        create_local_ca(&pki, "Panel CA", "DTSP", "CN", 365).unwrap();
        let endpoint = "opc.tcp://127.0.0.1:8840";
        let application_uri = "urn:test:server";
        let spec = CertificateSpec::for_server(endpoint, application_uri).unwrap();
        let request = generate_csr(&spec, &pki, "server").unwrap();
        let security = SecuritySettings {
            policy: SecurityPolicy::Basic256Sha256,
            mode: SecurityMode::SignAndEncrypt,
            application_uri: application_uri.into(),
            certificate: Some(pki.join("server.der")),
            private_key: Some(pki.join("server.key")),
            ..SecuritySettings::default()
        };
        let mut panel = SecurityPanel::new(
            &config_path,
            "opcua-main",
            endpoint,
            application_uri,
            &security,
        );
        panel.sign_pending = Some(request.csr_path.clone());
        panel.confirm_sign();

        assert!(panel.status.contains("已签发"), "{}", panel.status);
        let certificate = pki.join("server.der");
        let info = inspect_file(&certificate).unwrap();
        assert_eq!(info.issuer_common_name.as_deref(), Some("Panel CA"));
        assert!(!info.self_signed);
        assert!(
            info.application_uris
                .contains(&"urn:test:server".to_owned())
        );
        let _ = std::fs::remove_dir_all(directory);
    }

    #[test]
    fn import_external_certificate_updates_paths_and_files() {
        let directory = temp_dir("import");
        let config_path = copy_secure_config(&directory);
        let endpoint = "opc.tcp://127.0.0.1:8840";
        let application_uri = "urn:test:server";
        let certificate = directory.join("server.der");
        let private_key = directory.join("server.key");
        let spec = CertificateSpec::for_server(endpoint, application_uri).unwrap();
        let old = generate_self_signed(&spec).unwrap();
        write_generated(&certificate, &private_key, &old, true).unwrap();
        let source = generate_self_signed(&spec).unwrap();
        let source_certificate = directory.join("signed.der");
        let source_key = directory.join("signed.key");
        write_generated(&source_certificate, &source_key, &source, true).unwrap();
        set_security_paths_full(
            &config_path,
            "opcua-main",
            &SecurityPathUpdate {
                certificate: Some(certificate.clone()),
                private_key: Some(private_key.clone()),
                ..SecurityPathUpdate::default()
            },
        )
        .unwrap();

        let security = SecuritySettings {
            policy: SecurityPolicy::Basic256Sha256,
            mode: SecurityMode::SignAndEncrypt,
            application_uri: application_uri.into(),
            certificate: Some(certificate.clone()),
            private_key: Some(private_key.clone()),
            ..SecuritySettings::default()
        };
        let mut panel = SecurityPanel::new(
            &config_path,
            "opcua-main",
            endpoint,
            application_uri,
            &security,
        );
        panel.import_mode = None;
        panel.import_pending = Some(PendingImport {
            certificate: source_certificate,
            private_key: source_key,
        });
        panel.confirm_import();

        assert!(panel.status.contains("已回填"), "{}", panel.status);
        assert_eq!(
            inspect_file(&certificate).unwrap().sha256_fingerprint,
            old_info(&source)
        );
        let loaded = comm_config::load_config(&config_path).unwrap();
        let ConnectionConfig::Opcua { opcua, .. } = &loaded.connections[0] else {
            panic!("应为 OPC UA 连接");
        };
        let loaded_security = opcua.security.as_ref().unwrap();
        assert_eq!(loaded_security.certificate.as_deref(), certificate.to_str());
        assert_eq!(loaded_security.private_key.as_deref(), private_key.to_str());
        let _ = std::fs::remove_dir_all(directory);
    }

    fn old_info(certificate: &comm_opcua::security::GeneratedCertificate) -> String {
        comm_opcua::security::inspect(&certificate.certificate_der)
            .unwrap()
            .sha256_fingerprint
    }
}
