//! Client TUI 安全/证书页。
//!
//! 只做与当前连接相关的最小闭环：查看本端证书、生成客户端自签名证书、导入
//! 已有证书/私钥并写回 `client.toml`、把服务端证书或签发 CA 放进信任目录。
//! 所有生成/覆盖动作都需要二次确认；私钥内容不进入界面或日志。

use anyhow::Context;
use comm_config::{SecurityPathUpdate, set_security_paths_full};
use comm_opcua::security::{
    CertificateInfo, CertificateSpec, SecuritySettings, TrustMode, count_certificate_files,
    generate_self_signed, inspect, inspect_file, trust_certificate, validate_key_pair,
    validate_time, write_generated,
};
use crossterm::event::{KeyCode, KeyEvent};
use ratatui::{
    Frame,
    layout::{Constraint, Direction, Layout, Rect},
    style::{Color, Style},
    text::Line,
    widgets::{Block, Borders, Clear, Paragraph, Wrap},
};
use std::{
    fs,
    path::{Path, PathBuf},
    process,
    time::{SystemTime, UNIX_EPOCH},
};

#[derive(Clone)]
enum PanelMode {
    Browse,
    CertificatePath(String),
    PrivateKeyPath { certificate: PathBuf, input: String },
    TrustPath(String),
}

impl PanelMode {
    fn is_browsing(&self) -> bool {
        matches!(self, Self::Browse)
    }

    fn prompt(&self) -> &'static str {
        match self {
            Self::Browse => "",
            Self::CertificatePath(_) => "证书路径（DER/PEM）",
            Self::PrivateKeyPath { .. } => "私钥路径（DER/PEM）",
            Self::TrustPath(_) => "服务端证书或 CA 路径（DER/PEM）",
        }
    }

    fn input(&self) -> &str {
        match self {
            Self::Browse => "",
            Self::CertificatePath(input)
            | Self::PrivateKeyPath { input, .. }
            | Self::TrustPath(input) => input,
        }
    }

    fn input_mut(&mut self) -> Option<&mut String> {
        match self {
            Self::Browse => None,
            Self::CertificatePath(input)
            | Self::PrivateKeyPath { input, .. }
            | Self::TrustPath(input) => Some(input),
        }
    }
}

#[derive(Clone)]
enum PendingAction {
    Generate {
        certificate: PathBuf,
        private_key: PathBuf,
        overwrite: bool,
    },
    Import {
        certificate: PathBuf,
        private_key: PathBuf,
    },
    Trust {
        source: PathBuf,
    },
}

pub struct ClientSecurityPanel {
    open: bool,
    config_path: PathBuf,
    connection_id: String,
    endpoint: String,
    application_uri: String,
    security: SecuritySettings,
    current: Option<CertificateInfo>,
    trusted_files: usize,
    status: String,
    mode: PanelMode,
    pending: Option<PendingAction>,
}

impl ClientSecurityPanel {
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
            trusted_files: 0,
            status: "按 K 打开证书页".into(),
            mode: PanelMode::Browse,
            pending: None,
        };
        panel.refresh();
        panel
    }

    #[cfg(test)]
    pub fn is_open(&self) -> bool {
        self.open
    }

    /// 证书页可能改写路径；调用方把它同步回当前标签的会话配置。
    pub fn security(&self) -> &SecuritySettings {
        &self.security
    }

    fn refresh(&mut self) {
        self.current = self
            .security
            .certificate
            .as_deref()
            .and_then(|path| inspect_file(path).ok());
        self.trusted_files = self
            .security
            .trust_list
            .as_deref()
            .map(count_certificate_files)
            .unwrap_or(0);
        self.status = format!(
            "证书{}；信任目录 {} 个文件",
            if self.current.is_some() {
                "可读"
            } else {
                "不可读/未配置"
            },
            self.trusted_files
        );
    }

    /// 返回 `true` 表示按键已被证书页消费。
    pub fn handle_key(&mut self, key: KeyEvent) -> bool {
        if !self.open {
            if key.code == KeyCode::Char('K') {
                self.open = true;
                self.mode = PanelMode::Browse;
                self.pending = None;
                self.refresh();
                return true;
            }
            return false;
        }

        if !self.mode.is_browsing() {
            return self.handle_input_key(key);
        }

        if self.pending.is_some() {
            match key.code {
                KeyCode::Char('y') | KeyCode::Char('Y') => self.confirm(),
                KeyCode::Char('n') | KeyCode::Char('N') | KeyCode::Esc => {
                    self.pending = None;
                    self.status = "已取消".into();
                }
                _ => {}
            }
            return true;
        }

        match key.code {
            KeyCode::Esc | KeyCode::Char('K') => {
                self.open = false;
                self.status = "证书页已关闭".into();
            }
            KeyCode::Char('g') => self.prepare_generate(),
            KeyCode::Char('i') => {
                self.mode = PanelMode::CertificatePath(String::new());
                self.status = "输入证书路径，Enter 继续，Esc 取消".into();
            }
            KeyCode::Char('t') => {
                self.mode = PanelMode::TrustPath(String::new());
                self.status = "输入服务端证书或 CA 路径，Enter 继续，Esc 取消".into();
            }
            KeyCode::Char('r') => self.refresh(),
            _ => {}
        }
        true
    }

    fn handle_input_key(&mut self, key: KeyEvent) -> bool {
        match key.code {
            KeyCode::Esc => {
                self.mode = PanelMode::Browse;
                self.status = "已取消输入".into();
            }
            KeyCode::Enter => self.finish_input(),
            KeyCode::Backspace => {
                if let Some(input) = self.mode.input_mut() {
                    input.pop();
                }
            }
            KeyCode::Char(character) => {
                if let Some(input) = self.mode.input_mut() {
                    input.push(character);
                }
            }
            _ => {}
        }
        true
    }

    fn finish_input(&mut self) {
        let mode = self.mode.clone();
        let input = mode.input().trim().to_owned();
        if input.is_empty() {
            self.status = "路径不能为空".into();
            return;
        }
        match mode {
            PanelMode::CertificatePath(_) => {
                self.mode = PanelMode::PrivateKeyPath {
                    certificate: PathBuf::from(input),
                    input: String::new(),
                };
                self.status = "输入私钥路径，Enter 校验并写回配置".into();
            }
            PanelMode::PrivateKeyPath { certificate, .. } => {
                self.mode = PanelMode::Browse;
                self.pending = Some(PendingAction::Import {
                    certificate,
                    private_key: PathBuf::from(input),
                });
                self.status = "按 y 确认导入并写回 client.toml，n 取消".into();
            }
            PanelMode::TrustPath(_) => {
                self.mode = PanelMode::Browse;
                self.pending = Some(PendingAction::Trust {
                    source: PathBuf::from(input),
                });
                self.status = "按 y 确认把该证书放进信任目录，n 取消".into();
            }
            PanelMode::Browse => {}
        }
    }

    fn prepare_generate(&mut self) {
        let pki = self
            .security
            .certificate
            .as_deref()
            .and_then(Path::parent)
            .map(Path::to_path_buf)
            .or_else(|| self.config_path.parent().map(|parent| parent.join("pki")))
            .unwrap_or_else(|| PathBuf::from("config/pki"));
        let certificate = self
            .security
            .certificate
            .clone()
            .unwrap_or_else(|| pki.join("client.der"));
        let private_key = self
            .security
            .private_key
            .clone()
            .unwrap_or_else(|| pki.join("client.key"));
        let overwrite = certificate.exists() || private_key.exists();
        self.pending = Some(PendingAction::Generate {
            certificate: certificate.clone(),
            private_key: private_key.clone(),
            overwrite,
        });
        self.status = if overwrite {
            format!(
                "证书/私钥已存在（{}），按 y 覆盖并写回 client.toml（会先备份），n 取消",
                certificate.display()
            )
        } else {
            format!(
                "按 y 生成自签名客户端证书 {}（Application URI={}），n 取消",
                certificate.display(),
                self.application_uri
            )
        };
    }

    fn confirm(&mut self) {
        let Some(action) = self.pending.take() else {
            self.status = "没有待确认操作".into();
            return;
        };
        let result = match action {
            PendingAction::Generate {
                certificate,
                private_key,
                overwrite,
            } => self.generate(certificate, private_key, overwrite),
            PendingAction::Import {
                certificate,
                private_key,
            } => self.import(certificate, private_key),
            PendingAction::Trust { source } => self.trust(source),
        };
        match result {
            Ok(message) => {
                self.refresh();
                self.status = message;
            }
            Err(error) => self.status = format!("操作失败: {error:#}"),
        }
    }

    fn generate(
        &mut self,
        certificate: PathBuf,
        private_key: PathBuf,
        overwrite: bool,
    ) -> anyhow::Result<String> {
        let spec = CertificateSpec::for_client(&self.application_uri);
        let generated = generate_self_signed(&spec)?;
        validate_key_pair(&generated.certificate_der, &generated.private_key)?;

        let certificate_backup = backup_existing(&certificate)?;
        let private_key_backup = backup_existing(&private_key)?;
        if let Err(error) = write_generated(&certificate, &private_key, &generated, true) {
            restore(&certificate_backup, &certificate);
            restore(&private_key_backup, &private_key);
            return Err(error).context("生成后写盘失败，已恢复原文件");
        }

        let trust_list = self.trust_list_path();
        let summary = set_security_paths_full(
            &self.config_path,
            &self.connection_id,
            &SecurityPathUpdate {
                certificate: Some(certificate.clone()),
                private_key: Some(private_key.clone()),
                trust_list: Some(trust_list.clone()),
                ..SecurityPathUpdate::default()
            },
        )?;
        self.security.certificate = Some(certificate.clone());
        self.security.private_key = Some(private_key.clone());
        self.security.trust_list = Some(trust_list);
        let info = inspect(&generated.certificate_der)?;

        let mut message = format!(
            "已生成客户端证书 {}（CN={}，覆盖={overwrite}）；SHA256={}",
            certificate.display(),
            info.subject_common_name.as_deref().unwrap_or("<无>"),
            info.sha256_fingerprint
        );
        if let Some(backup) = certificate_backup {
            message.push_str(&format!("；旧证书备份 {}", backup.display()));
        }
        if summary.changed {
            message.push_str("；client.toml 已写回；路径变化需重启当前标签/Workspace");
        }
        Ok(message)
    }

    fn import(&mut self, certificate: PathBuf, private_key: PathBuf) -> anyhow::Result<String> {
        let certificate_bytes = fs::read(&certificate)
            .map_err(|error| anyhow::anyhow!("读取证书失败 {}: {error}", certificate.display()))?;
        let private_key_bytes = fs::read(&private_key)
            .map_err(|error| anyhow::anyhow!("读取私钥失败 {}: {error}", private_key.display()))?;
        let info = inspect(&certificate_bytes)
            .map_err(|error| anyhow::anyhow!("证书解析失败: {error:#}"))?;
        validate_time(&info).map_err(|error| anyhow::anyhow!("证书不可用: {error:#}"))?;
        validate_key_pair(&certificate_bytes, &private_key_bytes)
            .map_err(|error| anyhow::anyhow!("{error:#}"))?;

        let trust_list = self.trust_list_path();
        let summary = set_security_paths_full(
            &self.config_path,
            &self.connection_id,
            &SecurityPathUpdate {
                certificate: Some(certificate.clone()),
                private_key: Some(private_key.clone()),
                trust_list: Some(trust_list.clone()),
                ..SecurityPathUpdate::default()
            },
        )?;
        self.security.certificate = Some(certificate.clone());
        self.security.private_key = Some(private_key.clone());
        self.security.trust_list = Some(trust_list);

        let mut message = format!(
            "已导入证书 {}（CN={}，SHA256={}），密钥匹配",
            certificate.display(),
            info.subject_common_name.as_deref().unwrap_or("<无>"),
            info.sha256_fingerprint
        );
        if summary.changed {
            message.push_str("；client.toml 已写回；路径变化需重启当前标签/Workspace");
        }
        Ok(message)
    }

    fn trust(&mut self, source: PathBuf) -> anyhow::Result<String> {
        let trust_dir = self.trust_list_path();
        let promotion = trust_certificate(&source, &trust_dir, TrustMode::Leaf)?;
        if self.security.trust_list.as_deref() != Some(trust_dir.as_path()) {
            set_security_paths_full(
                &self.config_path,
                &self.connection_id,
                &SecurityPathUpdate {
                    trust_list: Some(trust_dir.clone()),
                    ..SecurityPathUpdate::default()
                },
            )?;
            self.security.trust_list = Some(trust_dir);
        }
        Ok(format!(
            "已信任 {} -> {}（{}）；信任目录 {} 个文件，重连或重启当前标签后生效",
            promotion.source.display(),
            promotion.destination.display(),
            if promotion.already_trusted {
                "已存在"
            } else {
                "新导入"
            },
            count_certificate_files(
                self.security
                    .trust_list
                    .as_deref()
                    .unwrap_or_else(|| Path::new("."))
            )
        ))
    }

    fn trust_list_path(&self) -> PathBuf {
        self.security.trust_list.clone().unwrap_or_else(|| {
            self.config_path
                .parent()
                .map(|parent| parent.join("pki").join("trust-client"))
                .unwrap_or_else(|| PathBuf::from("config/pki/trust-client"))
        })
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
                .title(format!(" 客户端证书 · {} ", self.connection_id)),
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
                Constraint::Min(5),
                Constraint::Length(4),
            ])
            .split(inner);

        let certificate = self
            .security
            .certificate
            .as_ref()
            .map(|path| path.display().to_string())
            .unwrap_or_else(|| "<未配置>".into());
        let private_key = self
            .security
            .private_key
            .as_ref()
            .map(|path| path.display().to_string())
            .unwrap_or_else(|| "<未配置>".into());
        let trust = self
            .security
            .trust_list
            .as_ref()
            .map(|path| path.display().to_string())
            .unwrap_or_else(|| "<未配置>".into());
        let summary = self
            .current
            .as_ref()
            .map(|info| {
                format!(
                    "CN={} 签发={} 指纹={}",
                    info.subject_common_name.as_deref().unwrap_or("<无>"),
                    info.issuer_common_name.as_deref().unwrap_or("<无>"),
                    info.sha256_fingerprint.chars().take(16).collect::<String>()
                )
            })
            .unwrap_or_else(|| "当前证书不可读".into());
        let header = Paragraph::new(vec![
            Line::from(format!(
                "策略={:?} 模式={:?} 端点={}",
                self.security.policy, self.security.mode, self.endpoint
            )),
            Line::from(format!("Application URI: {}", self.application_uri)),
            Line::from(format!("证书: {certificate}")),
            Line::from(format!("私钥: {private_key}")),
            Line::from(summary),
            Line::from(format!(
                "信任目录: {trust}（{} 个文件）",
                self.trusted_files
            )),
        ])
        .wrap(Wrap { trim: false });
        frame.render_widget(header, chunks[0]);

        let body = Paragraph::new(self.status.as_str())
            .wrap(Wrap { trim: false })
            .block(Block::default().borders(Borders::TOP).title(" 状态 "));
        frame.render_widget(body, chunks[1]);

        let footer = if self.mode.is_browsing() {
            if self.pending.is_some() {
                vec![
                    Line::from(self.status.as_str()),
                    Line::from("y 确认 | n/Esc 取消"),
                ]
            } else {
                vec![
                    Line::from(self.status.as_str()),
                    Line::from(
                        "g 生成自签名 | i 导入证书/私钥 | t 信任服务端/CA | r 刷新 | K/Esc 关闭",
                    ),
                ]
            }
        } else {
            vec![
                Line::from(format!("{}: {}", self.mode.prompt(), self.mode.input())),
                Line::from("Enter 继续 | Esc 取消"),
            ]
        };
        frame.render_widget(
            Paragraph::new(footer)
                .wrap(Wrap { trim: false })
                .style(Style::default().fg(Color::Yellow)),
            chunks[2],
        );
    }
}

fn backup_existing(path: &Path) -> anyhow::Result<Option<PathBuf>> {
    if !path.exists() {
        return Ok(None);
    }
    let file_name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("certificate");
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_secs())
        .unwrap_or(0);
    let mut backup = path.with_file_name(format!("{file_name}.bak.{stamp}"));
    if backup.exists() {
        backup = path.with_file_name(format!("{file_name}.bak.{stamp}-{}", process::id()));
    }
    fs::copy(path, &backup)
        .map_err(|error| anyhow::anyhow!("备份 {} 失败: {error}", path.display()))?;
    Ok(Some(backup))
}

fn restore(backup: &Option<PathBuf>, target: &Path) {
    if let Some(backup) = backup {
        let _ = fs::copy(backup, target);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crossterm::event::{KeyEvent, KeyModifiers};

    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    fn temp_dir(name: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("系统时间应晚于 UNIX_EPOCH")
            .as_nanos();
        let path = std::env::temp_dir().join(format!(
            "opcua-client-panel-{name}-{}-{nanos}",
            process::id()
        ));
        fs::create_dir_all(&path).unwrap();
        path
    }

    fn config(path: &Path) -> PathBuf {
        let file = path.join("client.toml");
        fs::write(
            &file,
            r#"[application]
name = "test"
config_version = 1

[[connections]]
id = "client-a"
protocol = "opcua"
role = "client"
enabled = true

[connections.opcua]
endpoint = "opc.tcp://127.0.0.1:4840"
application_uri = "urn:test:client"
namespace_uri = "urn:test:ns"
security_policy = "Basic256Sha256"
security_mode = "SignAndEncrypt"

[connections.opcua.security]
certificate = "old/client.der"
private_key = "old/client.key"
trust_list = "old/trust"
"#,
        )
        .unwrap();
        file
    }

    #[test]
    fn security_key_toggles_and_consumes_keys_when_open() {
        let directory = temp_dir("toggle");
        let file = config(&directory);
        let mut panel = ClientSecurityPanel::new(
            &file,
            "client-a",
            "opc.tcp://127.0.0.1:4840",
            "urn:test:client",
            &SecuritySettings::default(),
        );
        assert!(!panel.is_open());
        assert!(panel.handle_key(key(KeyCode::Char('K'))));
        assert!(panel.is_open());
        assert!(panel.handle_key(key(KeyCode::Esc)));
        assert!(!panel.is_open());
        let _ = fs::remove_dir_all(directory);
    }

    #[test]
    fn generate_writes_certificate_and_backs_up_existing() {
        let directory = temp_dir("generate");
        let file = config(&directory);
        let pki = directory.join("pki");
        fs::create_dir_all(&pki).unwrap();
        let certificate = pki.join("client.der");
        let private_key = pki.join("client.key");
        fs::write(&certificate, b"old-certificate").unwrap();
        fs::write(&private_key, b"old-key").unwrap();
        let security = SecuritySettings {
            policy: comm_opcua::security::SecurityPolicy::Basic256Sha256,
            mode: comm_opcua::security::SecurityMode::SignAndEncrypt,
            certificate: Some(certificate.clone()),
            private_key: Some(private_key.clone()),
            trust_list: Some(pki.join("trust-client")),
            ..SecuritySettings::default()
        };
        let mut panel = ClientSecurityPanel::new(
            &file,
            "client-a",
            "opc.tcp://127.0.0.1:4840",
            "urn:test:client",
            &security,
        );
        panel.handle_key(key(KeyCode::Char('K')));
        panel.handle_key(key(KeyCode::Char('g')));
        panel.handle_key(key(KeyCode::Char('y')));

        assert!(certificate.is_file());
        assert!(private_key.is_file());
        let info = inspect(&fs::read(&certificate).unwrap()).unwrap();
        assert_eq!(info.subject_common_name.as_deref(), Some("client"));
        let bak_files = fs::read_dir(&pki)
            .unwrap()
            .flatten()
            .filter(|entry| entry.file_name().to_string_lossy().contains(".bak."))
            .count();
        assert_eq!(bak_files, 2, "旧证书与私钥都应备份");
        let edited = fs::read_to_string(&file).unwrap();
        assert!(edited.contains(certificate.to_string_lossy().as_ref()));
        let _ = fs::remove_dir_all(directory);
    }
}
