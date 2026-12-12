//! Client TUI 安全/证书页。
//!
//! 只做与当前连接相关的最小闭环：查看本端证书、生成客户端自签名证书、导入
//! 已有证书/私钥并写回 `client.toml`、把服务端证书或签发 CA 放进信任目录。
//! 所有生成/覆盖动作都需要二次确认；私钥内容不进入界面或日志。

use anyhow::Context;
use comm_config::{CertificateGroupPathUpdate, SecurityPathUpdate, set_security_paths_full};
use comm_opcua::security::{
    CertificateInfo, CertificateSpec, SecuritySettings, TrustMode, count_certificate_files,
    format_unix_utc_date, generate_csr, generate_self_signed, inspect, inspect_file,
    is_certificate_trusted, issue_leaf, load_local_ca, sign_csr, trust_certificate,
    validate_application_uri, validate_endpoint_host, validate_key_pair, validate_time,
    write_generated,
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
    CsrPath(String),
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
            Self::CsrPath(_) => "待签发 CSR 路径",
        }
    }

    fn input(&self) -> &str {
        match self {
            Self::Browse => "",
            Self::CertificatePath(input)
            | Self::PrivateKeyPath { input, .. }
            | Self::TrustPath(input)
            | Self::CsrPath(input) => input,
        }
    }

    fn input_mut(&mut self) -> Option<&mut String> {
        match self {
            Self::Browse => None,
            Self::CertificatePath(input)
            | Self::PrivateKeyPath { input, .. }
            | Self::TrustPath(input)
            | Self::CsrPath(input) => Some(input),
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
    TrustFetched,
    SignCsr {
        csr: PathBuf,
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
    server_certificate: Option<Vec<u8>>,
    server_info: Option<CertificateInfo>,
    trusted_files: usize,
    status: String,
    mode: PanelMode,
    pending: Option<PendingAction>,
    fetch_requested: bool,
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
            server_certificate: None,
            server_info: None,
            trusted_files: 0,
            status: "按 K 打开证书页".into(),
            mode: PanelMode::Browse,
            pending: None,
            fetch_requested: false,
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

    /// 取出一次异步读取服务端证书的请求。
    pub fn take_fetch_request(&mut self) -> bool {
        std::mem::take(&mut self.fetch_requested)
    }

    /// 回填 `GetEndpoints` 读到的服务端证书 DER；失败只在状态行展示。
    pub fn set_server_certificate(&mut self, result: Result<Vec<u8>, String>) {
        match result {
            Ok(der) => match inspect(&der) {
                Ok(info) => {
                    let host_check = validate_endpoint_host(&info, &self.endpoint);
                    let trust = match self.security.trust_list.as_deref() {
                        None => "信任目录未配置".to_owned(),
                        Some(dir) => match is_certificate_trusted(&der, dir) {
                            Ok(true) => "信任=已受信".to_owned(),
                            Ok(false) => "信任=未受信（目录无匹配 CA）".to_owned(),
                            Err(error) => format!("信任检查失败: {error:#}"),
                        },
                    };
                    let validity = match validate_time(&info) {
                        Ok(()) => format!("到期={}", format_unix_utc_date(info.not_after_unix)),
                        Err(error) => format!("有效期异常: {error:#}"),
                    };
                    let mut summary = format!(
                        "服务端证书 CN={} 签发={} 自签名={} URI={} SHA256={}；{}；{}",
                        info.subject_common_name.as_deref().unwrap_or("<无>"),
                        info.issuer_common_name.as_deref().unwrap_or("<无>"),
                        info.self_signed,
                        info.application_uris.join(","),
                        info.sha256_fingerprint,
                        trust,
                        validity
                    );
                    if let Err(error) = host_check {
                        summary.push_str(&format!("；SAN 警告: {error}"));
                    }
                    self.server_info = Some(info);
                    self.server_certificate = Some(der);
                    self.status = summary;
                }
                Err(error) => {
                    self.server_certificate = None;
                    self.server_info = None;
                    self.status = format!("服务端证书解析失败: {error:#}");
                }
            },
            Err(error) => self.status = format!("读取服务端证书失败: {error}"),
        }
    }

    fn export_csr(&mut self) {
        let spec = CertificateSpec::for_client(&self.application_uri);
        let pki = self
            .security
            .certificate
            .as_deref()
            .and_then(Path::parent)
            .map(Path::to_path_buf)
            .or_else(|| self.config_path.parent().map(|parent| parent.join("pki")))
            .unwrap_or_else(|| PathBuf::from("config/pki"));
        let stem = self
            .connection_id
            .chars()
            .map(|character| {
                if character.is_ascii_alphanumeric() || matches!(character, '-' | '_') {
                    character
                } else {
                    '-'
                }
            })
            .collect::<String>();
        match generate_csr(&spec, &pki, &stem) {
            Ok(outcome) => {
                self.status = format!(
                    "已导出 CSR: {}（私钥 {}）；交给外部 CA 签发后把证书放到配置的 certificate 路径",
                    outcome.csr_path.display(),
                    outcome.private_key_path.display()
                );
            }
            Err(error) => self.status = format!("导出 CSR 失败: {error:#}"),
        }
    }

    fn trust_fetched(&mut self) -> anyhow::Result<String> {
        let der = self
            .server_certificate
            .as_ref()
            .cloned()
            .context("没有已读取的服务端证书")?;
        let info = inspect(&der).context("服务端证书解析失败")?;
        validate_endpoint_host(&info, &self.endpoint)
            .context("服务端证书 SAN 与 endpoint 不匹配，拒绝信任")?;
        // trust_certificate 接收路径；这里 DER 来自网络，写在 0700 临时目录里再导入。
        let directory = std::env::temp_dir().join(format!(
            "opcua-client-server-cert-{}-{}",
            process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|elapsed| elapsed.as_nanos())
                .unwrap_or(0)
        ));
        std::fs::create_dir_all(&directory)
            .map_err(|error| anyhow::anyhow!("创建临时目录失败: {error}"))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&directory, std::fs::Permissions::from_mode(0o700));
        }
        let source = directory.join("server.der");
        std::fs::write(&source, &der)
            .map_err(|error| anyhow::anyhow!("写入临时证书失败: {error}"))?;

        let trust_dir = self.trust_list_path();
        let result = trust_certificate(&source, &trust_dir, TrustMode::Leaf)
            .map_err(|error| anyhow::anyhow!("{error:#}"));
        let _ = std::fs::remove_dir_all(&directory);
        let promotion = result?;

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
            "已信任服务端证书 -> {}（{}）；重启当前标签后生效",
            promotion.destination.display(),
            if promotion.already_trusted {
                "已存在"
            } else {
                "新导入"
            }
        ))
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
            "证书组={}；证书{}；信任目录 {} 个文件",
            self.security
                .active_certificate_group
                .as_deref()
                .unwrap_or("<单证书>"),
            if self.current.is_some() {
                "可读"
            } else {
                "不可读/未配置"
            },
            self.trusted_files
        );
    }

    fn switch_certificate_group(&mut self, delta: isize) {
        let groups = self.security.certificate_groups.clone();
        if groups.len() < 2 {
            self.status =
                "未配置多个证书组；在 [connections.opcua.security] 添加 certificate_groups".into();
            return;
        }
        let current = self
            .security
            .active_certificate_group
            .as_deref()
            .and_then(|name| groups.iter().position(|group| group.name == name))
            .unwrap_or(0);
        let next = (current as isize + delta).rem_euclid(groups.len() as isize) as usize;
        let group = groups[next].clone();
        match set_security_paths_full(
            &self.config_path,
            &self.connection_id,
            &SecurityPathUpdate {
                active_certificate_group: Some(group.name.clone()),
                ..SecurityPathUpdate::default()
            },
        ) {
            Ok(summary) => {
                self.security.active_certificate_group = Some(group.name.clone());
                self.security.certificate = Some(group.certificate.clone());
                self.security.private_key = Some(group.private_key.clone());
                self.refresh();
                self.status = format!(
                    "已切换到证书组 {}（{} / {}）{}；重连或重启当前标签后生效",
                    group.name,
                    next + 1,
                    groups.len(),
                    if summary.changed {
                        "，client.toml 已写回"
                    } else {
                        ""
                    }
                );
            }
            Err(error) => self.status = format!("切换证书组失败: {error:#}"),
        }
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
            KeyCode::Char('a') => {
                self.mode = PanelMode::CsrPath(String::new());
                self.status = "输入待签发的 CSR 路径，Enter 后按 y 用本地 CA 签发".into();
            }
            KeyCode::Char('e') => self.export_csr(),
            KeyCode::Char('s') => {
                self.fetch_requested = true;
                self.status = format!("正在从 {} 读取服务端证书（GetEndpoints）…", self.endpoint);
            }
            KeyCode::Char('u') => {
                if self.server_certificate.is_none() {
                    self.status = "请先按 s 读取服务端证书".into();
                } else {
                    self.pending = Some(PendingAction::TrustFetched);
                    self.status = "按 y 信任已读取的服务端证书，n 取消".into();
                }
            }
            KeyCode::Char(']') => self.switch_certificate_group(1),
            KeyCode::Char('[') => self.switch_certificate_group(-1),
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
            PanelMode::CsrPath(_) => {
                self.mode = PanelMode::Browse;
                self.pending = Some(PendingAction::SignCsr {
                    csr: PathBuf::from(input),
                });
                self.status = "按 y 用本地 CA 签发 CSR，n 取消".into();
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
            PendingAction::TrustFetched => self.trust_fetched(),
            PendingAction::SignCsr { csr } => self.sign_csr(csr),
        };
        match result {
            Ok(message) => {
                self.refresh();
                self.status = message;
            }
            Err(error) => self.status = format!("操作失败: {error:#}"),
        }
    }

    fn path_update(
        &self,
        certificate: PathBuf,
        private_key: PathBuf,
        trust_list: PathBuf,
    ) -> SecurityPathUpdate {
        if let Some(name) = self.security.active_certificate_group.clone() {
            SecurityPathUpdate {
                active_certificate_group: Some(name.clone()),
                certificate_group_paths: Some(CertificateGroupPathUpdate {
                    name,
                    certificate,
                    private_key,
                }),
                trust_list: Some(trust_list),
                ..SecurityPathUpdate::default()
            }
        } else {
            SecurityPathUpdate {
                certificate: Some(certificate),
                private_key: Some(private_key),
                trust_list: Some(trust_list),
                ..SecurityPathUpdate::default()
            }
        }
    }

    fn remember_group_paths(&mut self, certificate: &Path, private_key: &Path) {
        let Some(name) = self.security.active_certificate_group.as_deref() else {
            return;
        };
        if let Some(group) = self
            .security
            .certificate_groups
            .iter_mut()
            .find(|group| group.name == name)
        {
            group.certificate = certificate.to_path_buf();
            group.private_key = private_key.to_path_buf();
        }
        self.security.certificate = Some(certificate.to_path_buf());
        self.security.private_key = Some(private_key.to_path_buf());
    }

    fn sign_csr(&mut self, csr: PathBuf) -> anyhow::Result<String> {
        let pki = self
            .config_path
            .parent()
            .map(|parent| parent.join("pki"))
            .unwrap_or_else(|| PathBuf::from("config/pki"));
        let ca = load_local_ca(&pki)?.with_context(|| {
            format!(
                "未找到本地根 CA: {}；先执行 opcua-server --init-ca",
                pki.join("ca").display()
            )
        })?;
        let spec = CertificateSpec::for_client(&self.application_uri);
        let certificate = csr.with_extension("der");
        let outcome = sign_csr(&ca, &csr, &certificate, &spec, false)?;
        Ok(format!(
            "已签发 {} -> {}；SHA256={}；请求方私钥不变，按 i 导入证书",
            csr.display(),
            outcome.certificate_path.display(),
            outcome.info.sha256_fingerprint
        ))
    }

    fn generate(
        &mut self,
        certificate: PathBuf,
        private_key: PathBuf,
        overwrite: bool,
    ) -> anyhow::Result<String> {
        let spec = CertificateSpec::for_client(&self.application_uri);
        let pki = certificate
            .parent()
            .map(Path::to_path_buf)
            .or_else(|| self.config_path.parent().map(|parent| parent.join("pki")))
            .unwrap_or_else(|| PathBuf::from("config/pki"));
        let (generated, mode) = match load_local_ca(&pki)? {
            Some(ca) => (issue_leaf(&ca, &spec)?, "根 CA 签发"),
            None => (generate_self_signed(&spec)?, "自签名"),
        };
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
            &self.path_update(certificate.clone(), private_key.clone(), trust_list.clone()),
        )?;
        self.remember_group_paths(&certificate, &private_key);
        self.security.trust_list = Some(trust_list);
        let info = inspect(&generated.certificate_der)?;

        let mut message = format!(
            "已生成客户端证书 {}（{mode}，CN={}，覆盖={overwrite}）；SHA256={}",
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
        validate_application_uri(&info, &self.application_uri)
            .map_err(|error| anyhow::anyhow!("证书身份不匹配: {error:#}"))?;
        validate_key_pair(&certificate_bytes, &private_key_bytes)
            .map_err(|error| anyhow::anyhow!("{error:#}"))?;

        let trust_list = self.trust_list_path();
        let summary = set_security_paths_full(
            &self.config_path,
            &self.connection_id,
            &self.path_update(certificate.clone(), private_key.clone(), trust_list.clone()),
        )?;
        self.remember_group_paths(&certificate, &private_key);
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
                Constraint::Length(9),
                Constraint::Min(4),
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
                    "CN={} 签发={} 自签名={} 到期={} 指纹={}",
                    info.subject_common_name.as_deref().unwrap_or("<无>"),
                    info.issuer_common_name.as_deref().unwrap_or("<无>"),
                    info.self_signed,
                    format_unix_utc_date(info.not_after_unix),
                    info.sha256_fingerprint.chars().take(16).collect::<String>()
                )
            })
            .unwrap_or_else(|| "当前证书不可读".into());
        let server_summary = self
            .server_info
            .as_ref()
            .map(|info| {
                format!(
                    "服务端证书: CN={} 签发={} URI={} SHA256={}",
                    info.subject_common_name.as_deref().unwrap_or("<无>"),
                    info.issuer_common_name.as_deref().unwrap_or("<无>"),
                    info.application_uris.join(","),
                    info.sha256_fingerprint.chars().take(16).collect::<String>()
                )
            })
            .unwrap_or_else(|| "服务端证书: 未读取（按 s）".into());
        let header = Paragraph::new(vec![
            Line::from(format!(
                "策略={:?} 模式={:?} 端点={}",
                self.security.policy, self.security.mode, self.endpoint
            )),
            Line::from(format!("Application URI: {}", self.application_uri)),
            Line::from(format!(
                "证书组: {}（{} 组）",
                self.security
                    .active_certificate_group
                    .as_deref()
                    .unwrap_or("<单证书>"),
                self.security.certificate_groups.len()
            )),
            Line::from(format!("证书: {certificate}")),
            Line::from(format!("私钥: {private_key}")),
            Line::from(summary),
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
                "信任目录: {trust}（{} 个文件）",
                self.trusted_files
            )),
            Line::from(server_summary),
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
                        "g 生成 | e 导出 CSR | a 代签 CSR | i 导入 | [/] 证书组 | s 读服务端证书 | u/t 信任 | r 刷新 | K/Esc 关闭",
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
    use comm_opcua::security::create_local_ca;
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

    fn grouped_config(path: &Path) -> PathBuf {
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
trust_list = "old/trust"
active_certificate_group = "alpha"

[[connections.opcua.security.certificate_groups]]
name = "alpha"
certificate = "pki/alpha.der"
private_key = "pki/alpha.key"

[[connections.opcua.security.certificate_groups]]
name = "beta"
certificate = "pki/beta.der"
private_key = "pki/beta.key"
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
    fn csr_export_writes_request_and_key() {
        if !std::process::Command::new("openssl")
            .arg("version")
            .output()
            .is_ok_and(|output| output.status.success())
        {
            return;
        }
        let directory = temp_dir("csr");
        let file = config(&directory);
        let pki = directory.join("pki");
        fs::create_dir_all(&pki).unwrap();
        let security = SecuritySettings {
            policy: comm_opcua::security::SecurityPolicy::Basic256Sha256,
            mode: comm_opcua::security::SecurityMode::SignAndEncrypt,
            certificate: Some(pki.join("client.der")),
            private_key: Some(pki.join("client.key")),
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
        panel.handle_key(key(KeyCode::Char('e')));
        assert!(pki.join("client-a.csr").is_file(), "{}", panel.status);
        assert!(pki.join("client-a.key").is_file(), "{}", panel.status);
        let _ = fs::remove_dir_all(directory);
    }

    #[test]
    fn import_rejects_certificate_with_mismatched_application_uri() {
        let directory = temp_dir("import-uri");
        let file = config(&directory);
        let pki = directory.join("pki");
        fs::create_dir_all(&pki).unwrap();
        let certificate = pki.join("client.der");
        let private_key = pki.join("client.key");
        let generated =
            generate_self_signed(&CertificateSpec::for_client("urn:test:another-client"))
                .expect("生成测试证书失败");
        write_generated(&certificate, &private_key, &generated, false).expect("写入测试证书失败");

        let security = SecuritySettings {
            policy: comm_opcua::security::SecurityPolicy::Basic256Sha256,
            mode: comm_opcua::security::SecurityMode::SignAndEncrypt,
            certificate: Some(pki.join("current.der")),
            private_key: Some(pki.join("current.key")),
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
        let error = panel
            .import(certificate, private_key)
            .expect_err("Application URI 不匹配的证书应被拒绝");
        assert!(format!("{error:#}").contains("证书身份不匹配"), "{error:#}");
        assert_eq!(
            panel.security.certificate.as_deref(),
            Some(pki.join("current.der").as_path())
        );
        let _ = fs::remove_dir_all(directory);
    }

    #[test]
    fn certificate_groups_can_be_switched_and_written_back() {
        let directory = temp_dir("group-switch");
        let file = grouped_config(&directory);
        let security = SecuritySettings {
            policy: comm_opcua::security::SecurityPolicy::Basic256Sha256,
            mode: comm_opcua::security::SecurityMode::SignAndEncrypt,
            certificate: Some(PathBuf::from("pki/alpha.der")),
            private_key: Some(PathBuf::from("pki/alpha.key")),
            certificate_groups: vec![
                comm_opcua::security::CertificateGroup {
                    name: "alpha".into(),
                    certificate: PathBuf::from("pki/alpha.der"),
                    private_key: PathBuf::from("pki/alpha.key"),
                },
                comm_opcua::security::CertificateGroup {
                    name: "beta".into(),
                    certificate: PathBuf::from("pki/beta.der"),
                    private_key: PathBuf::from("pki/beta.key"),
                },
            ],
            active_certificate_group: Some("alpha".into()),
            trust_list: Some(PathBuf::from("old/trust")),
            ..SecuritySettings::default()
        };
        let mut panel = ClientSecurityPanel::new(
            &file,
            "client-a",
            "opc.tcp://127.0.0.1:4840",
            "urn:test:client",
            &security,
        );
        assert!(panel.handle_key(key(KeyCode::Char('K'))));
        assert!(panel.handle_key(key(KeyCode::Char(']'))));
        assert_eq!(
            panel.security().active_certificate_group.as_deref(),
            Some("beta")
        );
        assert_eq!(
            panel.security().certificate.as_deref(),
            Some(Path::new("pki/beta.der"))
        );
        assert!(
            panel.status.contains("已切换到证书组 beta"),
            "{}",
            panel.status
        );
        let saved = fs::read_to_string(&file).unwrap();
        assert!(
            saved.contains(r#"active_certificate_group = "beta""#),
            "{saved}"
        );

        assert!(panel.handle_key(key(KeyCode::Char('['))));
        assert_eq!(
            panel.security().active_certificate_group.as_deref(),
            Some("alpha")
        );
        let _ = fs::remove_dir_all(directory);
    }

    #[test]
    fn group_import_updates_active_group_paths() {
        let directory = temp_dir("group-import");
        let file = grouped_config(&directory);
        let cert = directory.join("imported.der");
        let key = directory.join("imported.key");
        let generated = generate_self_signed(&CertificateSpec::for_client("urn:test:client"))
            .expect("生成测试证书失败");
        fs::write(&cert, &generated.certificate_der).unwrap();
        fs::write(&key, &generated.private_key).unwrap();
        let security = SecuritySettings {
            policy: comm_opcua::security::SecurityPolicy::Basic256Sha256,
            mode: comm_opcua::security::SecurityMode::SignAndEncrypt,
            certificate: Some(PathBuf::from("pki/alpha.der")),
            private_key: Some(PathBuf::from("pki/alpha.key")),
            certificate_groups: vec![
                comm_opcua::security::CertificateGroup {
                    name: "alpha".into(),
                    certificate: PathBuf::from("pki/alpha.der"),
                    private_key: PathBuf::from("pki/alpha.key"),
                },
                comm_opcua::security::CertificateGroup {
                    name: "beta".into(),
                    certificate: PathBuf::from("pki/beta.der"),
                    private_key: PathBuf::from("pki/beta.key"),
                },
            ],
            active_certificate_group: Some("alpha".into()),
            trust_list: Some(PathBuf::from("old/trust")),
            ..SecuritySettings::default()
        };
        let mut panel = ClientSecurityPanel::new(
            &file,
            "client-a",
            "opc.tcp://127.0.0.1:4840",
            "urn:test:client",
            &security,
        );
        panel.import(cert.clone(), key.clone()).expect("导入应成功");
        assert_eq!(
            panel.security().certificate_groups[0].certificate,
            cert,
            "活动组路径应更新"
        );
        assert_eq!(
            panel.security().certificate_groups[0].private_key,
            key,
            "活动组私钥路径应更新"
        );
        let saved = fs::read_to_string(&file).unwrap();
        assert!(saved.contains("imported.der"), "{saved}");
        assert!(saved.contains("imported.key"), "{saved}");
        let _ = fs::remove_dir_all(directory);
    }

    #[test]
    fn fetched_server_certificate_can_be_trusted() {
        let directory = temp_dir("server-cert");
        let file = config(&directory);
        let trust = directory.join("trust");
        fs::create_dir_all(&trust).unwrap();
        let security = SecuritySettings {
            policy: comm_opcua::security::SecurityPolicy::Basic256Sha256,
            mode: comm_opcua::security::SecurityMode::SignAndEncrypt,
            trust_list: Some(trust.clone()),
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
        assert!(panel.handle_key(key(KeyCode::Char('s'))));
        assert!(panel.take_fetch_request());

        let generated = generate_self_signed(&CertificateSpec::for_client("urn:test:server"))
            .expect("生成测试服务端证书失败");
        panel.set_server_certificate(Ok(generated.certificate_der.clone()));
        assert!(panel.status.contains("服务端证书"));
        assert!(panel.status.contains("信任=未受信"), "{}", panel.status);
        panel.handle_key(key(KeyCode::Char('u')));
        panel.handle_key(key(KeyCode::Char('y')));

        assert_eq!(fs::read_dir(&trust).unwrap().count(), 1);
        assert!(
            panel.status.contains("已信任服务端证书"),
            "{}",
            panel.status
        );
        panel.set_server_certificate(Ok(generated.certificate_der));
        assert!(panel.status.contains("信任=已受信"), "{}", panel.status);
        let _ = fs::remove_dir_all(directory);
    }

    #[test]
    fn sign_csr_with_local_ca_writes_client_certificate() {
        let directory = temp_dir("sign-csr");
        let file = config(&directory);
        let pki = directory.join("pki");
        create_local_ca(&pki, "Client Test CA", "DTSP", "CN", 365).unwrap();
        let spec = CertificateSpec::for_client("urn:test:client");
        let request = generate_csr(&spec, &pki, "client").unwrap();
        let security = SecuritySettings {
            policy: comm_opcua::security::SecurityPolicy::Basic256Sha256,
            mode: comm_opcua::security::SecurityMode::SignAndEncrypt,
            certificate: Some(pki.join("client.der")),
            private_key: Some(pki.join("client.key")),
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
        panel.pending = Some(PendingAction::SignCsr {
            csr: request.csr_path.clone(),
        });
        panel.confirm();

        assert!(panel.status.contains("已签发"), "{}", panel.status);
        let certificate = pki.join("client.der");
        let info = inspect(&fs::read(&certificate).unwrap()).unwrap();
        assert_eq!(info.issuer_common_name.as_deref(), Some("Client Test CA"));
        assert!(!info.self_signed);
        assert!(
            info.application_uris
                .contains(&"urn:test:client".to_owned())
        );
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
