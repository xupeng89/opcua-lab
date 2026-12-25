use anyhow::{Context, Result, bail, ensure};
use comm_config::{
    DEFAULT_STARTUP_CONFIG, OpcuaConnections, OpcuaRole, SecurityPathUpdate, load_config,
    resolve_startup_paths, set_security_paths_full, validate_config,
};
use comm_modbus::{ModbusConnections, ModbusSource};
use comm_opcua::{
    LdsServer, PointValueSource, run_server_with_source,
    security::{
        ApprovalOptions, ApprovalResult, CertificateInfo, RegisteredIdentity,
        ServerSecurityPrecheck, TrustMode, approve_pending_csrs, create_local_ca,
        default_rejected_dir, ensure_dir_ready, find_issuer_certificate, format_unix_utc_date,
        generate_csr, import_signed_certificate, initialize_server_certificates, inspect_file,
        list_rejected_certificates, load_local_ca, sign_csr, startup_hint, suggested_trust_mode,
        trust_server_certificate,
    },
};
use comm_points::{load_points, validate_points};
use comm_simulation::{SimulationSource, StaticSource};
use std::path::{Path, PathBuf};

mod dtsp;

/// `--approve-csrs --watch` 的默认轮询间隔（秒）。
const DEFAULT_APPROVAL_INTERVAL_SECS: u64 = 2;

/// 数据源选择；具体实例要等配置加载后才能构造（Modbus 需要连接参数）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SourceKind {
    Simulation,
    Static,
    Modbus,
    Dtsp,
}

/// `--trust` 的信任方式。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TrustChoice {
    /// 优先信任签发 CA，找不到时退回信任叶子证书。
    Auto,
    /// 必须找到并信任签发 CA。
    Issuer,
    /// 只信任该叶子证书。
    Leaf,
}

impl TrustChoice {
    fn parse(value: &str) -> Result<Self> {
        match value {
            "auto" => Ok(Self::Auto),
            "issuer" | "ca" => Ok(Self::Issuer),
            "leaf" => Ok(Self::Leaf),
            other => bail!("未知信任方式 {other}；可选 auto / issuer / leaf"),
        }
    }
}

/// 启动参数。默认读 `config/active.toml`，由它选择 server/points；
/// `--config/--points` 保留为直接指定文件的逃生口。
#[derive(Debug)]
struct Args {
    source: SourceKind,
    profile: Option<String>,
    config: Option<PathBuf>,
    points: Option<PathBuf>,
    init_security: bool,
    init_ca: bool,
    csr: Option<String>,
    sign_csr: Option<PathBuf>,
    sign_out: Option<PathBuf>,
    import_cert: Option<PathBuf>,
    import_key: Option<PathBuf>,
    force: bool,
    check_security: bool,
    list_rejected: bool,
    trust_cert: Option<PathBuf>,
    trust_mode: TrustChoice,
    approve_csrs: bool,
    watch: bool,
    interval_secs: Option<u64>,
}

/// 解析轮询秒数；0 或非数字直接报错。
fn parse_interval(value: &str) -> Result<u64> {
    let seconds = value
        .trim()
        .parse::<u64>()
        .with_context(|| format!("--interval 需要秒数，收到: {value}"))?;
    ensure!(seconds > 0, "--interval 必须大于 0 秒");
    Ok(seconds)
}

/// 解析 `--source <simulation|static|modbus|dtsp>`、`--profile <name>`、
/// `--config <path>`、`--points <path>`。
fn parse_args(args: impl Iterator<Item = String>) -> Result<Args> {
    let mut kind = SourceKind::Simulation;
    let mut profile = None;
    let mut config = None;
    let mut points = None;
    let mut init_security = false;
    let mut init_ca = false;
    let mut csr = None;
    let mut sign_csr = None;
    let mut sign_out = None;
    let mut import_cert = None;
    let mut import_key = None;
    let mut force = false;
    let mut check_security = false;
    let mut list_rejected = false;
    let mut trust_cert = None;
    let mut trust_mode = TrustChoice::Auto;
    let mut trust_mode_given = false;
    let mut approve_csrs = false;
    let mut watch = false;
    let mut interval_secs = None;
    let mut args = args.peekable();
    while let Some(arg) = args.next() {
        if let Some(value) = arg.strip_prefix("--profile=") {
            profile = Some(value.to_owned());
            continue;
        }
        if let Some(value) = arg.strip_prefix("--config=") {
            config = Some(PathBuf::from(value));
            continue;
        }
        if let Some(value) = arg.strip_prefix("--points=") {
            points = Some(PathBuf::from(value));
            continue;
        }
        if let Some(value) = arg.strip_prefix("--csr=") {
            csr = Some(value.to_owned());
            continue;
        }
        if let Some(value) = arg.strip_prefix("--sign-csr=") {
            sign_csr = Some(PathBuf::from(value));
            continue;
        }
        if let Some(value) = arg.strip_prefix("--sign-out=") {
            sign_out = Some(PathBuf::from(value));
            continue;
        }
        if let Some(value) = arg.strip_prefix("--import-cert=") {
            import_cert = Some(PathBuf::from(value));
            continue;
        }
        if let Some(value) = arg.strip_prefix("--import-key=") {
            import_key = Some(PathBuf::from(value));
            continue;
        }
        if let Some(value) = arg.strip_prefix("--trust=") {
            trust_cert = Some(PathBuf::from(value));
            continue;
        }
        if let Some(value) = arg.strip_prefix("--trust-mode=") {
            trust_mode = TrustChoice::parse(value)?;
            trust_mode_given = true;
            continue;
        }
        if let Some(value) = arg.strip_prefix("--interval=") {
            interval_secs = Some(parse_interval(value)?);
            continue;
        }
        match arg.as_str() {
            "--init-security" => {
                init_security = true;
            }
            "--init-ca" => {
                init_ca = true;
            }
            "--csr" => {
                csr = Some(args.next().context("--csr 需要一个文件名（不含扩展名）")?);
            }
            "--sign-csr" => {
                let Some(value) = args.next() else {
                    bail!("--sign-csr 需要一个 CSR 文件路径");
                };
                sign_csr = Some(PathBuf::from(value));
            }
            "--sign-out" => {
                let Some(value) = args.next() else {
                    bail!("--sign-out 需要一个证书输出路径");
                };
                sign_out = Some(PathBuf::from(value));
            }
            "--import-cert" => {
                let Some(value) = args.next() else {
                    bail!("--import-cert 需要一个证书文件路径");
                };
                import_cert = Some(PathBuf::from(value));
            }
            "--import-key" => {
                let Some(value) = args.next() else {
                    bail!("--import-key 需要一个私钥文件路径");
                };
                import_key = Some(PathBuf::from(value));
            }
            "--force" => {
                force = true;
            }
            "--check-security" => {
                check_security = true;
            }
            "--list-rejected" => {
                list_rejected = true;
            }
            "--trust" => {
                let Some(value) = args.next() else {
                    bail!("--trust 需要一个证书文件路径（DER/PEM）");
                };
                trust_cert = Some(PathBuf::from(value));
            }
            "--trust-mode" => {
                let Some(value) = args.next() else {
                    bail!("--trust-mode 需要一个取值：auto / issuer / leaf");
                };
                trust_mode = TrustChoice::parse(&value)?;
                trust_mode_given = true;
            }
            "--approve-csrs" => {
                approve_csrs = true;
            }
            "--watch" => {
                watch = true;
            }
            "--interval" => {
                let Some(value) = args.next() else {
                    bail!("--interval 需要一个秒数（必须与 --watch 一起使用）");
                };
                interval_secs = Some(parse_interval(&value)?);
            }
            "--source" => {
                let Some(value) = args.next() else {
                    bail!("--source 需要一个取值：simulation / static / modbus / dtsp");
                };
                kind = match value.as_str() {
                    "simulation" => SourceKind::Simulation,
                    "static" => SourceKind::Static,
                    "modbus" => SourceKind::Modbus,
                    "dtsp" => SourceKind::Dtsp,
                    other => bail!("未知数据源 {other}；可选 simulation / static / modbus / dtsp"),
                };
            }
            "--profile" => {
                let Some(value) = args.next() else {
                    bail!("--profile 需要一个配置档名：secure_8840 / secure_8841 / no_security");
                };
                profile = Some(value);
            }
            "--config" => {
                let Some(value) = args.next() else {
                    bail!("--config 需要一个配置文件路径");
                };
                config = Some(PathBuf::from(value));
            }
            "--points" => {
                let Some(value) = args.next() else {
                    bail!("--points 需要一个点表文件路径");
                };
                points = Some(PathBuf::from(value));
            }
            other => {
                bail!(
                    "未知参数 {other}；用法：opcua-server [--source simulation|static|modbus|dtsp] \
                     [--profile secure_8840|secure_8841|no_security] [--config <server.toml>] \
                     [--points <points.toml>] [--init-ca] [--init-security] \
                     [--csr <name>] [--sign-csr <csr>] [--sign-out <cert>] \
                     [--import-cert <cert>] [--import-key <key>] [--force] \
                     [--check-security] [--list-rejected] \
                     [--trust <cert>] [--trust-mode auto|issuer|leaf] \
                     [--approve-csrs [--watch] [--interval <secs>]]"
                )
            }
        }
    }
    if trust_mode_given && trust_cert.is_none() {
        bail!("--trust-mode 必须与 --trust 一起使用");
    }
    if list_rejected && trust_cert.is_some() {
        bail!("--list-rejected 与 --trust 不能同时使用");
    }
    if watch && !approve_csrs {
        bail!("--watch 必须与 --approve-csrs 一起使用");
    }
    if interval_secs.is_some() && !watch {
        bail!("--interval 必须与 --watch 一起使用");
    }
    Ok(Args {
        source: kind,
        profile,
        config,
        points,
        init_security,
        init_ca,
        csr,
        sign_csr,
        sign_out,
        import_cert,
        import_key,
        force,
        check_security,
        list_rejected,
        trust_cert,
        trust_mode,
        approve_csrs,
        watch,
        interval_secs,
    })
}

/// 配置里启用的安全 Server 连接就是允许被本地 CA 签发的登记身份。
fn registered_identities(connections: &OpcuaConnections) -> Vec<RegisteredIdentity> {
    connections
        .iter()
        .filter(|connection| connection.opcua.security_policy != "None")
        .map(|connection| RegisteredIdentity {
            id: connection.id.clone(),
            application_uri: connection.opcua.application_uri.clone(),
            endpoint: connection.opcua.endpoint.clone(),
        })
        .collect()
}

/// 目录式 CSR 审批队列：一次性处理收件目录，或 `--watch` 常驻轮询。
fn run_approval_queue(
    server_path: &Path,
    connections: &OpcuaConnections,
    force: bool,
    watch: bool,
    interval_secs: u64,
) -> Result<()> {
    let pki = server_path
        .parent()
        .unwrap_or_else(|| Path::new("."))
        .join("pki");
    let identities = registered_identities(connections);
    if identities.is_empty() {
        bail!(
            "没有启用的安全 Server 连接，无法登记 CSR 审批身份；             请先配置 security_policy 并执行 --init-ca"
        );
    }
    let paths = comm_opcua::security::ApprovalPaths::for_pki(&pki);
    loop {
        // 每轮重新读 CA，CA 轮换后无需重启轮询进程。
        let ca = load_local_ca(&pki)?.with_context(|| {
            format!(
                "未找到本地根 CA: {}；先执行 --init-ca 创建 CA",
                pki.join("ca").display()
            )
        })?;
        let report = approve_pending_csrs(&ca, &pki, &identities, &ApprovalOptions { force })?;
        if report.outcomes.is_empty() && !watch {
            comm_core::log_out!(
                "[Security] CSR 收件目录为空: {}（投递 .csr 后再运行 --approve-csrs）",
                paths.inbox.display()
            );
        }
        for outcome in &report.outcomes {
            match &outcome.result {
                ApprovalResult::Issued {
                    identity_id,
                    certificate_path,
                    info,
                } => {
                    comm_core::log_out!(
                        "[Security] CSR 已签发: {} -> {}（连接 {}，CN={}）",
                        outcome.stem,
                        certificate_path.display(),
                        identity_id,
                        info.subject_common_name.as_deref().unwrap_or("<无>")
                    );
                    match backfill_local_certificate(
                        server_path,
                        connections,
                        &pki,
                        &outcome.stem,
                        identity_id,
                        certificate_path,
                        info,
                    ) {
                        Ok(Some(target)) => comm_core::log_out!(
                            "[Security] 已自动回填本机证书: {}（配置已写回）",
                            target.display()
                        ),
                        Ok(None) => {}
                        Err(error) => comm_core::log_out!(
                            "[Security] 自动回填失败（可用 --import-cert 手动处理）: {error:#}"
                        ),
                    }
                }
                ApprovalResult::Rejected { reason } => {
                    comm_core::log_out!(
                        "[Security] CSR 被拒: {}：{reason}（见 {}）",
                        outcome.stem,
                        paths.rejected.display()
                    );
                }
            }
        }
        if !watch {
            return Ok(());
        }
        std::thread::sleep(std::time::Duration::from_secs(interval_secs));
    }
}

/// 签发结果对应的私钥就在本机 `pki/<stem>.key` 时，自动回填到该连接的证书路径并写回配置。
///
/// 远端请求方自持私钥时这里返回 `Ok(None)`，只保留 `pki/csr-issued/` 下的签发结果。
fn backfill_local_certificate(
    server_path: &Path,
    connections: &OpcuaConnections,
    pki: &Path,
    stem: &str,
    identity_id: &str,
    certificate_path: &Path,
    info: &CertificateInfo,
) -> Result<Option<PathBuf>> {
    let private_key = pki.join(format!("{stem}.key"));
    if !private_key.is_file() {
        return Ok(None);
    }
    let Some(connection) = connections.iter().find(|entry| entry.id == identity_id) else {
        return Ok(None);
    };
    let security = connection.opcua.security.clone().unwrap_or_default();
    let target_certificate = security
        .certificate
        .map(PathBuf::from)
        .unwrap_or_else(|| pki.join("server.der"));
    let target_private_key = security
        .private_key
        .map(PathBuf::from)
        .unwrap_or_else(|| pki.join("server.key"));
    let spec = comm_opcua::security::CertificateSpec::for_server(
        &connection.opcua.endpoint,
        &connection.opcua.application_uri,
    )?;
    let outcome = import_signed_certificate(
        certificate_path,
        &private_key,
        &target_certificate,
        &target_private_key,
        &spec,
        &connection.opcua.endpoint,
    )?;
    let summary = set_security_paths_full(
        server_path,
        &connection.id,
        &SecurityPathUpdate {
            certificate: Some(target_certificate.clone()),
            private_key: Some(target_private_key.clone()),
            ..SecurityPathUpdate::default()
        },
    )?;
    comm_core::log_out!(
        "[Security]   CN={} 签发={} SHA256={}",
        info.subject_common_name.as_deref().unwrap_or("<无>"),
        info.issuer_common_name.as_deref().unwrap_or("<无>"),
        info.sha256_fingerprint
    );
    if let Some(backup) = outcome.certificate_backup {
        comm_core::log_out!("[Security]   旧证书备份: {}", backup.display());
    }
    if summary.changed {
        comm_core::log_out!(
            "[Security]   已写回 {} 的 security 路径{}",
            connection.id,
            summary
                .backup
                .as_ref()
                .map(|backup| format!("，原配置备份: {}", backup.display()))
                .unwrap_or_default()
        );
    }
    Ok(Some(outcome.certificate_path))
}

fn build_source(
    kind: SourceKind,
    app: &comm_config::AppConfig,
    points: &comm_points::PointsConfig,
) -> Result<Box<dyn PointValueSource + Send>> {
    Ok(match kind {
        SourceKind::Simulation => Box::new(SimulationSource::default()),
        SourceKind::Static => Box::new(StaticSource),
        SourceKind::Modbus => {
            let connections = ModbusConnections::from_config(app);
            let Some(connection) = connections.iter().next() else {
                bail!(
                    "未配置 Modbus 采集连接：请在 config/server_8840.toml（或 server_8841.toml / server_common.toml）里加一条 \
                     protocol = \"modbus_tcp\"、role = \"client\"、enabled = true 的连接"
                );
            };
            comm_core::log_out!(
                "[Source] Modbus 采集: {} → {}（unit {}，周期 {}ms）",
                connection.id,
                connection.endpoint,
                connection.unit_id,
                connection.poll_interval.as_millis()
            );
            Box::new(ModbusSource::from_connection(connection))
        }
        SourceKind::Dtsp => dtsp::build_source(points)?,
    })
}

/// 为第一条启用的安全 Server 连接导出 CSR 与私钥，供外部 CA 签发。
fn export_csr(server_path: &Path, connections: &OpcuaConnections, stem: &str) -> Result<()> {
    let connection = connections
        .iter()
        .find(|connection| connection.opcua.security_policy != "None")
        .context("没有启用的安全 Server 连接，无法生成 CSR")?;
    let spec = comm_opcua::security::CertificateSpec::for_server(
        &connection.opcua.endpoint,
        &connection.opcua.application_uri,
    )?;
    let pki = server_path
        .parent()
        .unwrap_or_else(|| Path::new("."))
        .join("pki");
    let outcome = generate_csr(&spec, &pki, stem)?;
    comm_core::log_out!(
        "[Security] 已生成 CSR: {}（私钥 {}）",
        outcome.csr_path.display(),
        outcome.private_key_path.display()
    );
    comm_core::log_out!(
        "[Security]   CN={} Application URI={} SAN DNS={:?} IP={:?}",
        outcome.spec.common_name,
        outcome.spec.application_uri,
        outcome.spec.dns_names,
        outcome.spec.ip_addresses
    );
    comm_core::log_out!(
        "[Security] 把 CSR 交给 CA 签发后，将证书放回配置的 certificate 路径并保留该私钥"
    );
    Ok(())
}

/// 用本地根 CA 给 CSR 签发证书；私钥仍保留在请求方。
fn sign_csr_with_local_ca(
    server_path: &Path,
    connections: &OpcuaConnections,
    csr_path: &Path,
    output: Option<&Path>,
    force: bool,
) -> Result<()> {
    let connection = connections
        .iter()
        .find(|connection| connection.opcua.security_policy != "None")
        .context("没有启用的安全 Server 连接，无法确定 CSR 的证书身份")?;
    let spec = comm_opcua::security::CertificateSpec::for_server(
        &connection.opcua.endpoint,
        &connection.opcua.application_uri,
    )?;
    let pki = server_path
        .parent()
        .unwrap_or_else(|| Path::new("."))
        .join("pki");
    let ca = load_local_ca(&pki)?.with_context(|| {
        format!(
            "未找到本地根 CA: {}；先执行 --init-ca 创建 CA，或把 CSR 交给外部 CA",
            pki.join("ca").display()
        )
    })?;
    let certificate_path = output
        .map(Path::to_path_buf)
        .unwrap_or_else(|| csr_path.with_extension("der"));
    let outcome = sign_csr(&ca, csr_path, &certificate_path, &spec, force)?;
    comm_core::log_out!(
        "[Security] 已用本地 CA 签发 CSR: {} -> {}",
        csr_path.display(),
        outcome.certificate_path.display()
    );
    comm_core::log_out!(
        "[Security]   CN={} 签发={} SHA256={}",
        outcome
            .info
            .subject_common_name
            .as_deref()
            .unwrap_or("<无>"),
        outcome.info.issuer_common_name.as_deref().unwrap_or("<无>"),
        outcome.info.sha256_fingerprint
    );
    comm_core::log_out!(
        "[Security] 请求方私钥保持不变；用 --import-cert {} --import-key <原 CSR 私钥> 回填",
        outcome.certificate_path.display()
    );
    Ok(())
}

/// 外部 CA 签发后的证书回填：校验身份/密钥后写入配置路径并写回配置。
fn import_external_certificate(
    server_path: &Path,
    connections: &OpcuaConnections,
    certificate: &Path,
    private_key: Option<&Path>,
) -> Result<()> {
    let connection = connections
        .iter()
        .find(|connection| connection.opcua.security_policy != "None")
        .context("没有启用的安全 Server 连接，无法回填证书")?;
    let security = connection.opcua.security.clone().unwrap_or_default();
    let pki = server_path
        .parent()
        .unwrap_or_else(|| Path::new("."))
        .join("pki");
    let target_certificate = security
        .certificate
        .map(PathBuf::from)
        .unwrap_or_else(|| pki.join("server.der"));
    let target_private_key = security
        .private_key
        .map(PathBuf::from)
        .unwrap_or_else(|| pki.join("server.key"));
    let source_private_key = private_key.unwrap_or(&target_private_key);
    let spec = comm_opcua::security::CertificateSpec::for_server(
        &connection.opcua.endpoint,
        &connection.opcua.application_uri,
    )?;

    let outcome = comm_opcua::security::import_signed_certificate(
        certificate,
        source_private_key,
        &target_certificate,
        &target_private_key,
        &spec,
        &connection.opcua.endpoint,
    )?;
    let summary = set_security_paths_full(
        server_path,
        &connection.id,
        &SecurityPathUpdate {
            certificate: Some(target_certificate.clone()),
            private_key: Some(target_private_key.clone()),
            ..SecurityPathUpdate::default()
        },
    )?;

    comm_core::log_out!(
        "[Security] 已回填外部签发证书: {} / {}",
        outcome.certificate_path.display(),
        outcome.private_key_path.display()
    );
    comm_core::log_out!(
        "[Security]   CN={} 签发={} URI={} SHA256={}",
        outcome
            .info
            .subject_common_name
            .as_deref()
            .unwrap_or("<无>"),
        outcome.info.issuer_common_name.as_deref().unwrap_or("<无>"),
        outcome.info.application_uris.join(","),
        outcome.info.sha256_fingerprint
    );
    if let Some(backup) = outcome.certificate_backup {
        comm_core::log_out!("[Security] 旧证书备份: {}", backup.display());
    }
    if let Some(backup) = outcome.private_key_backup {
        comm_core::log_out!("[Security] 旧私钥备份: {}", backup.display());
    }
    if summary.changed {
        comm_core::log_out!(
            "[Security] 已写回 {} 的 security 路径{}",
            connection.id,
            summary
                .backup
                .as_ref()
                .map(|backup| format!("，原配置备份: {}", backup.display()))
                .unwrap_or_default()
        );
    }
    comm_core::log_out!(
        "[Security] 证书/私钥已替换；请重启 Server 生效，重启期间现有会话/订阅中断，客户端重连恢复"
    );
    Ok(())
}

/// 打印各安全 Server 连接 configured rejected 目录里的被拒证书。
///
/// rejected 是运维线索，不是信任来源：这里只读目录、不改配置、不写信任目录。
fn list_rejected_cli(server_path: &Path, connections: &OpcuaConnections) -> Result<()> {
    let secure = connections
        .iter()
        .filter(|connection| connection.opcua.security_policy != "None")
        .collect::<Vec<_>>();
    if secure.is_empty() {
        bail!("没有启用的安全 Server 连接，无法读取 rejected 目录");
    }

    let fallback = default_rejected_dir(server_path);
    let mut total = 0usize;
    for connection in secure {
        let dir = connection
            .opcua
            .security
            .as_ref()
            .and_then(|security| security.rejected_dir.as_deref())
            .map(PathBuf::from)
            .unwrap_or_else(|| fallback.clone());
        let entries = list_rejected_certificates(&dir)?;
        total += entries.len();
        comm_core::log_out!(
            "[Security] rejected 目录: {}（连接 {}{}）",
            dir.display(),
            connection.id,
            if dir.is_dir() {
                ""
            } else {
                "，目录不存在"
            }
        );
        if entries.is_empty() {
            comm_core::log_out!("[Security]   没有被拒证书");
            continue;
        }
        for entry in &entries {
            match &entry.info {
                Some(info) => comm_core::log_out!(
                    "[Security]   {} CN={} 签发={} 到期={} SHA256={}",
                    entry.file_name,
                    info.subject_common_name.as_deref().unwrap_or("<无>"),
                    info.issuer_common_name.as_deref().unwrap_or("<无>"),
                    format_unix_utc_date(info.not_after_unix),
                    info.sha256_fingerprint
                ),
                None => comm_core::log_out!(
                    "[Security]   {} 无法解析: {}",
                    entry.file_name,
                    entry.error.as_deref().unwrap_or("未知错误")
                ),
            }
        }
    }

    if total == 0 {
        comm_core::log_out!(
            "[Security] 共 0 张被拒证书；确认 security.rejected_dir 已配置（--init-security 会自动写回，Server TUI 安全页按 c 也可写回）"
        );
    } else {
        comm_core::log_out!(
            "[Security] 共 {total} 张；用 --trust <文件> 提升进 trust_list（rejected 原文件保留）"
        );
    }
    Ok(())
}

/// 信任提升时可搜索签发 CA 的目录：trust_list 本身、其父目录与父目录下的 `ca`。
fn trust_candidate_dirs(trust_dir: &Path) -> Vec<PathBuf> {
    let mut dirs = vec![trust_dir.to_path_buf()];
    if let Some(parent) = trust_dir.parent() {
        dirs.push(parent.to_path_buf());
        dirs.push(parent.join("ca"));
    }
    dirs
}

/// 把一个证书文件提升进 trust_list，供无 TUI 环境做外部 CA 联调。
///
/// async-opcua 0.20.1 服务端只按叶子证书规范指纹文件匹配，因此无论哪种模式都会把
/// 传入的叶子证书写入 trust_list；`auto`/`issuer` 找到签发 CA 时额外复制 CA（便于审计，
/// 但不能替代叶子证书）。`auto` 找不到 CA 时只写叶子；`issuer` 必须找到 CA；`leaf` 只写叶子。
fn trust_certificate_cli(
    connections: &OpcuaConnections,
    source: &Path,
    choice: TrustChoice,
) -> Result<()> {
    let connection = connections
        .iter()
        .find(|connection| connection.opcua.security_policy != "None")
        .context("没有启用的安全 Server 连接，无法确定 trust_list")?;
    let security = connection.opcua.security.clone().unwrap_or_default();
    let trust_dir = security.trust_list.map(PathBuf::from).with_context(|| {
        format!(
            "连接 {} 未配置 security.trust_list；先运行 --init-security 或手工配置信任目录",
            connection.id
        )
    })?;

    let source = source.to_path_buf();
    ensure!(source.is_file(), "证书文件不存在: {}", source.display());
    inspect_file(&source).with_context(|| format!("解析证书失败: {}", source.display()))?;
    let source_bytes =
        std::fs::read(&source).with_context(|| format!("读取证书失败: {}", source.display()))?;
    let candidate_dirs = trust_candidate_dirs(&trust_dir);

    let (mode, issuer_target) = match choice {
        TrustChoice::Leaf => (TrustMode::Leaf, None),
        TrustChoice::Auto => {
            let (_, candidate) = suggested_trust_mode(&source_bytes, &candidate_dirs);
            (TrustMode::Leaf, candidate.map(|(path, _)| path))
        }
        TrustChoice::Issuer => {
            let (path, _) = find_issuer_certificate(&source_bytes, &candidate_dirs).with_context(|| {
                format!(
                    "找不到 {} 的签发 CA（搜索: {}）；把 CA 的 DER 放进这些目录，或改用 --trust-mode leaf",
                    source.display(),
                    candidate_dirs
                        .iter()
                        .map(|dir| dir.display().to_string())
                        .collect::<Vec<_>>()
                        .join(", ")
                )
            })?;
            (TrustMode::Issuer, Some(path))
        }
    };

    let promotion = trust_server_certificate(&source, &trust_dir, issuer_target.as_deref())?;
    let mut promotions = Vec::new();
    if let Some(issuer) = &promotion.issuer {
        promotions.push(("签发 CA", issuer.source.as_path(), issuer));
    }
    promotions.push((
        "叶子证书（服务端按指纹匹配必需）",
        source.as_path(),
        &promotion.leaf,
    ));
    for (label, origin, promotion) in promotions {
        if promotion.already_trusted {
            comm_core::log_out!(
                "[Security] {} {} 已在信任目录，未重复写入: {}",
                label,
                mode.label(),
                promotion.destination.display()
            );
            continue;
        }
        comm_core::log_out!(
            "[Security] 已信任{}（{}）: {} -> {}",
            label,
            mode.label(),
            origin.display(),
            promotion.destination.display()
        );
        comm_core::log_out!(
            "[Security]   CN={} 签发={} 到期={} SHA256={}",
            promotion
                .info
                .subject_common_name
                .as_deref()
                .unwrap_or("<无>"),
            promotion
                .info
                .issuer_common_name
                .as_deref()
                .unwrap_or("<无>"),
            format_unix_utc_date(promotion.info.not_after_unix),
            promotion.info.sha256_fingerprint
        );
    }
    comm_core::log_out!(
        "[Security] 连接 {} 的信任目录已更新；请重启 Server 生效，客户端重连后按新信任目录校验（rejected 原文件保留）",
        connection.id
    );
    Ok(())
}

/// 创建本地根 CA，并分发到服务端/客户端默认信任目录；不覆盖已有 CA。
fn initialize_local_ca(server_path: &Path) -> Result<()> {
    let pki = server_path
        .parent()
        .unwrap_or_else(|| Path::new("."))
        .join("pki");
    let ca = create_local_ca(&pki, "DTSP Local CA", "DTSP", "CN", 3650)?;
    comm_core::log_out!(
        "[Security] 已创建本地根 CA: {} / {}",
        ca.certificate_path.display(),
        ca.private_key_path.display()
    );
    comm_core::log_out!(
        "[Security]   CN={} SHA256={}",
        ca.info.subject_common_name.as_deref().unwrap_or("<无>"),
        ca.info.sha256_fingerprint
    );

    for trust in [pki.join("trust-server"), pki.join("trust-client")] {
        std::fs::create_dir_all(&trust)
            .context(format!("创建信任目录失败: {}", trust.display()))?;
        let destination = trust.join("ca.der");
        if destination.exists() {
            comm_core::log_out!(
                "[Security] 信任目录已有 CA，未覆盖: {}",
                destination.display()
            );
        } else {
            std::fs::copy(&ca.certificate_path, &destination)
                .context(format!("复制 CA 到信任目录失败: {}", destination.display()))?;
            comm_core::log_out!("[Security] 已信任本地 CA: {}", destination.display());
        }
    }
    comm_core::log_out!(
        "[Security] 注意: async-opcua 服务端按客户端叶子证书指纹匹配，trust-server 仅放 CA 不会放行客户端；请用 --trust 或手工加入客户端叶子证书"
    );
    comm_core::log_out!("[Security] 下一步运行 --init-security，叶子证书会自动改用该 CA 签发");
    Ok(())
}

/// 只做安全预检，不启动 Server；用于部署前检查和 CI。
fn check_server_security(connections: &OpcuaConnections) -> Result<()> {
    if connections.is_empty() {
        bail!("没有启用的 Server 连接，无法做安全预检");
    }

    let mut fatal_connections = 0usize;
    for connection in connections.iter() {
        let precheck = ServerSecurityPrecheck::new(&connection.id, &connection.opcua);
        comm_core::log_out!(
            "[Security] 预检 {}: {}（{}/{}）",
            connection.id,
            connection.opcua.endpoint,
            connection.opcua.security_policy,
            connection.opcua.security_mode
        );
        if let Some(info) = &precheck.certificate {
            comm_core::log_out!(
                "[Security]   证书 CN={} 签发者={} 到期={} SHA256={}",
                info.subject_common_name.as_deref().unwrap_or("<无>"),
                info.issuer_common_name.as_deref().unwrap_or("<无>"),
                format_unix_utc_date(info.not_after_unix),
                info.sha256_fingerprint
            );
        }
        for trusted in &precheck.trusts {
            match &trusted.info {
                Some(info) => comm_core::log_out!(
                    "[Security]   信任证书 CN={} 到期={} SHA256={}",
                    info.subject_common_name.as_deref().unwrap_or("<无>"),
                    format_unix_utc_date(info.not_after_unix),
                    info.sha256_fingerprint
                ),
                None => comm_core::log_out!(
                    "[Security]   信任证书无法解析: {}（{}）",
                    trusted.path.display(),
                    trusted.error.as_deref().unwrap_or("未知错误")
                ),
            }
        }
        if precheck.issues.is_empty() {
            comm_core::log_out!("[Security]   通过");
        } else {
            for line in precheck.lines() {
                comm_core::log_out!("[Security]   {line}");
            }
        }
        if precheck.has_fatal() {
            fatal_connections += 1;
        }
    }

    if fatal_connections > 0 {
        bail!(
            "安全预检未通过：{fatal_connections}/{} 个 Server 连接存在错误",
            connections.len()
        );
    }
    comm_core::log_out!(
        "[Security] 安全预检通过：{} 个 Server 连接",
        connections.len()
    );
    Ok(())
}

fn main() -> Result<()> {
    let args = parse_args(std::env::args().skip(1))?;
    let startup = resolve_startup_paths(
        Path::new(DEFAULT_STARTUP_CONFIG),
        args.profile.as_deref(),
        args.config.as_deref(),
        args.points.as_deref(),
    )?;
    let server_path = startup.server.as_path();
    let points_path = startup.points.as_path();

    let app = load_config(server_path)?;
    validate_config(&app)?;

    // 应用层负责从整份配置里提取 OPC UA 角色配置，协议层只看到 UA 连接。
    let opcua = OpcuaConnections::from_config(&app, OpcuaRole::Server);

    if args.check_security {
        if args.init_ca
            || args.init_security
            || args.csr.is_some()
            || args.sign_csr.is_some()
            || args.sign_out.is_some()
            || args.import_cert.is_some()
            || args.import_key.is_some()
            || args.list_rejected
            || args.trust_cert.is_some()
            || args.approve_csrs
        {
            bail!("--check-security 不能与初始化、CSR、导入、信任或审批参数同时使用");
        }
        return check_server_security(&opcua);
    }

    let trust_action = args.list_rejected || args.trust_cert.is_some();
    let init_action = args.init_ca
        || args.init_security
        || args.csr.is_some()
        || args.sign_csr.is_some()
        || args.sign_out.is_some()
        || args.import_cert.is_some()
        || args.import_key.is_some();
    if trust_action && init_action {
        bail!("--list-rejected / --trust 不能与初始化、CSR 或导入参数同时使用");
    }
    if args.list_rejected {
        return list_rejected_cli(server_path, &opcua);
    }
    if let Some(source) = args.trust_cert.as_deref() {
        return trust_certificate_cli(&opcua, source, args.trust_mode);
    }
    if args.approve_csrs {
        if init_action {
            bail!("--approve-csrs 不能与初始化、CSR 或导入参数同时使用");
        }
        return run_approval_queue(
            server_path,
            &opcua,
            args.force,
            args.watch,
            args.interval_secs.unwrap_or(DEFAULT_APPROVAL_INTERVAL_SECS),
        );
    }

    let points = load_points(points_path)?;
    validate_points(&points)?;

    if let Some(csr_path) = args.sign_csr.as_deref() {
        sign_csr_with_local_ca(
            server_path,
            &opcua,
            csr_path,
            args.sign_out.as_deref(),
            args.force,
        )?;
        return Ok(());
    }
    if args.sign_out.is_some() {
        bail!("--sign-out 必须与 --sign-csr 一起使用");
    }

    if let Some(certificate) = args.import_cert.as_deref() {
        import_external_certificate(server_path, &opcua, certificate, args.import_key.as_deref())?;
        return Ok(());
    }
    if args.import_key.is_some() {
        bail!("--import-key 必须与 --import-cert 一起使用");
    }

    if let Some(stem) = args.csr.as_deref() {
        export_csr(server_path, &opcua, stem)?;
        return Ok(());
    }

    if args.init_ca {
        initialize_local_ca(server_path)?;
        return Ok(());
    }

    if args.init_security {
        let outcomes = initialize_server_certificates(&opcua, args.force)?;
        let rejected = default_rejected_dir(server_path);
        ensure_dir_ready(&rejected)
            .with_context(|| format!("创建 rejected 目录失败: {}", rejected.display()))?;
        for outcome in outcomes {
            if outcome.created {
                comm_core::log_out!(
                    "[Security] 已生成证书: {} -> {} / {}",
                    outcome.connection_id,
                    outcome.certificate_path.display(),
                    outcome.private_key_path.display()
                );
                if let Some(info) = &outcome.info {
                    comm_core::log_out!(
                        "[Security]   CN={} 签发={} 有效期={}..{} SHA256={}",
                        info.subject_common_name.as_deref().unwrap_or("<无>"),
                        outcome.issuer.as_deref().unwrap_or("<无>"),
                        info.not_before_unix,
                        info.not_after_unix,
                        info.sha256_fingerprint
                    );
                }
            } else {
                comm_core::log_out!(
                    "[Security] 证书已存在，跳过: {} / {}",
                    outcome.certificate_path.display(),
                    outcome.private_key_path.display()
                );
            }
            if let Some(trust) = &outcome.trust_list {
                comm_core::log_out!("[Security] 信任目录: {}", trust.display());
            }

            // 初始化成功后写回路径；只改该连接的 security 段，原文件留 .bak。
            let summary = set_security_paths_full(
                server_path,
                &outcome.connection_id,
                &SecurityPathUpdate {
                    certificate: Some(outcome.certificate_path.clone()),
                    private_key: Some(outcome.private_key_path.clone()),
                    trust_list: outcome.trust_list.clone(),
                    rejected_dir: Some(rejected.clone()),
                    ..SecurityPathUpdate::default()
                },
            )?;
            if summary.changed
                && let Some(backup) = summary.backup
            {
                comm_core::log_out!(
                    "[Security] 已写回 {} 的安全路径，原配置备份: {}",
                    outcome.connection_id,
                    backup.display()
                );
            }
        }
        comm_core::log_out!("[Security] 初始化完成；普通启动仍只加载证书，不会自动生成");
        return Ok(());
    }

    let source = build_source(args.source, &app, &points)?;
    comm_core::log_out!("[Source] 数据源: {}", source.name());

    // 旧版内置 LDS 入口：async-opcua 0.20.1 不支持内嵌 DiscoveryServer，开启会由
    // LdsServer::start 明确报错；标准 LDS 请单独运行独立进程 `opcua-lds`，Server 通过
    // discovery.lds 向其注册。
    let lds_config = {
        let mut configs = opcua
            .iter()
            .filter_map(|connection| connection.opcua.lds_server.clone())
            .filter(|lds| lds.enabled);
        let first = configs.next();
        if configs.next().is_some() {
            bail!("只支持一个内置 LDS（不能重复开启）：多个连接都配了 lds_server，请只保留一个");
        }
        first
    };
    let _lds = match lds_config {
        Some(config) => {
            let server = LdsServer::start(&config)?;
            comm_core::log_out!(
                "[LDS] 内置发现服务已启动: {}（TTL {}s）",
                server.endpoint(),
                config.cleanup_timeout_secs()
            );
            Some(server)
        }
        None => None,
    };

    // 启动前预检：证书/信任目录/用户配置的错误在这里一次性给出可执行提示。
    let hints = opcua
        .iter()
        .filter_map(|connection| startup_hint(&connection.opcua, &connection.id))
        .collect::<Vec<_>>();
    if !hints.is_empty() {
        bail!("{}", hints.join("\n\n"));
    }

    run_server_with_source(
        &opcua,
        &points,
        Some(points_path),
        Some(server_path),
        source,
    )?;

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{SourceKind, TrustChoice, build_source, check_server_security, parse_args};
    use anyhow::Result;
    use comm_config::{AppConfig, ApplicationConfig, OpcuaConnections, OpcuaRole};
    use std::path::PathBuf;

    fn source_kind(args: &[&str]) -> Result<SourceKind> {
        parse_args(args.iter().map(|value| (*value).to_owned())).map(|args| args.source)
    }

    fn empty_app() -> AppConfig {
        AppConfig {
            application: ApplicationConfig {
                name: "test".into(),
                config_version: 1,
            },
            connections: Vec::new(),
        }
    }

    fn empty_points() -> comm_points::PointsConfig {
        toml::from_str("").unwrap()
    }

    fn points_with_dtsp() -> comm_points::PointsConfig {
        toml::from_str(
            r#"
[[objects]]
id = "Process"
browse_name = "Process"
display_name = "Process"

[[points]]
id = "Temperature"
parent = "Process"
browse_name = "Temperature"
display_name = "Temperature"
point_kind = "telemetry"
data_type = "double"
initial_value = 25.0
access = "read_only"

[points.dtsp]
id = "line.temperature"
"#,
        )
        .unwrap()
    }

    #[test]
    fn default_source_is_simulation() {
        let kind = source_kind(&[]).unwrap();
        assert_eq!(kind, SourceKind::Simulation);
        let source = build_source(kind, &empty_app(), &empty_points()).unwrap();
        assert_eq!(source.name(), "Simulation");
    }

    #[test]
    fn static_source_is_selectable() {
        let kind = source_kind(&["--source", "static"]).unwrap();
        assert_eq!(kind, SourceKind::Static);
        assert_eq!(
            build_source(kind, &empty_app(), &empty_points())
                .unwrap()
                .name(),
            "Static"
        );
    }

    #[test]
    fn modbus_without_connection_fails_with_actionable_message() {
        let kind = source_kind(&["--source", "modbus"]).unwrap();
        assert_eq!(kind, SourceKind::Modbus);
        let result = build_source(kind, &empty_app(), &empty_points());
        let Err(error) = result else {
            panic!("没有 Modbus 连接时应当报错");
        };
        let message = format!("{error:#}");
        assert!(message.contains("modbus_tcp"), "{message}");
    }

    #[test]
    fn dtsp_source_is_selectable_and_requires_mapping() {
        let kind = source_kind(&["--source", "dtsp"]).unwrap();
        assert_eq!(kind, SourceKind::Dtsp);
        let result = build_source(kind, &empty_app(), &empty_points());
        let Err(error) = result else {
            panic!("没有 DTSP 映射时应当报错");
        };
        let message = format!("{error:#}");
        assert!(message.contains("points.dtsp"), "{message}");

        let source = build_source(kind, &empty_app(), &points_with_dtsp()).unwrap();
        assert_eq!(source.name(), "DTSP");
    }

    #[test]
    fn config_and_points_paths_are_selectable() {
        let args = parse_args(
            [
                "--config",
                "config/server-no-security.toml",
                "--points=config/points-no-security.toml",
            ]
            .into_iter()
            .map(String::from),
        )
        .unwrap();
        assert_eq!(
            args.config,
            Some(PathBuf::from("config/server-no-security.toml"))
        );
        assert_eq!(
            args.points,
            Some(PathBuf::from("config/points-no-security.toml"))
        );
        assert_eq!(args.source, SourceKind::Simulation);
    }

    #[test]
    fn profile_is_selectable() {
        let args = parse_args(["--profile", "no_security"].into_iter().map(String::from)).unwrap();
        assert_eq!(args.profile.as_deref(), Some("no_security"));
        assert_eq!(args.config, None);
        assert_eq!(args.points, None);
        assert!(!args.init_security);
        assert!(!args.init_ca);
        assert!(args.csr.is_none());
        assert!(args.sign_csr.is_none());
        assert!(!args.force);
    }

    #[test]
    fn security_init_flags_are_selectable() {
        let args = parse_args(
            [
                "--init-ca",
                "--init-security",
                "--csr=server-csr",
                "--force",
            ]
            .into_iter()
            .map(String::from),
        )
        .unwrap();
        assert!(args.init_ca);
        assert!(args.init_security);
        assert_eq!(args.csr.as_deref(), Some("server-csr"));
        assert!(args.force);
    }

    #[test]
    fn sign_csr_flags_are_selectable() {
        let args = parse_args(
            [
                "--sign-csr",
                "pki/server.csr",
                "--sign-out=pki/server-signed.der",
                "--force",
            ]
            .into_iter()
            .map(String::from),
        )
        .unwrap();
        assert_eq!(args.sign_csr, Some(PathBuf::from("pki/server.csr")));
        assert_eq!(args.sign_out, Some(PathBuf::from("pki/server-signed.der")));
        assert!(args.force);
        assert!(parse_args(["--sign-csr"].into_iter().map(String::from)).is_err());
        assert!(parse_args(["--sign-out"].into_iter().map(String::from)).is_err());
    }

    #[test]
    fn import_certificate_flags_are_selectable() {
        let args = parse_args(
            [
                "--import-cert",
                "pki/signed.der",
                "--import-key=pki/signed.key",
            ]
            .into_iter()
            .map(String::from),
        )
        .unwrap();
        assert_eq!(args.import_cert, Some(PathBuf::from("pki/signed.der")));
        assert_eq!(args.import_key, Some(PathBuf::from("pki/signed.key")));
        assert!(parse_args(["--import-cert"].into_iter().map(String::from)).is_err());
        assert!(parse_args(["--import-key"].into_iter().map(String::from)).is_err());
    }

    #[test]
    fn approve_csrs_flags_are_selectable() {
        let args = parse_args(["--approve-csrs"].into_iter().map(String::from)).unwrap();
        assert!(args.approve_csrs);
        assert!(!args.watch);
        assert_eq!(args.interval_secs, None);

        let args = parse_args(
            ["--approve-csrs", "--watch", "--interval", "5"]
                .into_iter()
                .map(String::from),
        )
        .unwrap();
        assert!(args.approve_csrs);
        assert!(args.watch);
        assert_eq!(args.interval_secs, Some(5));

        let args = parse_args(
            ["--approve-csrs", "--watch", "--interval=7"]
                .into_iter()
                .map(String::from),
        )
        .unwrap();
        assert_eq!(args.interval_secs, Some(7));

        assert!(
            parse_args(["--watch"].into_iter().map(String::from)).is_err(),
            "--watch 必须与 --approve-csrs 一起使用"
        );
        assert!(
            parse_args(
                ["--approve-csrs", "--interval", "5"]
                    .into_iter()
                    .map(String::from)
            )
            .is_err(),
            "--interval 必须与 --watch 一起使用"
        );
        assert!(
            parse_args(["--interval=5"].into_iter().map(String::from)).is_err(),
            "--interval 必须与 --watch 一起使用"
        );
        assert!(
            parse_args(
                ["--approve-csrs", "--watch", "--interval", "0"]
                    .into_iter()
                    .map(String::from)
            )
            .is_err(),
            "轮询间隔必须大于 0"
        );
        assert!(
            parse_args(
                ["--approve-csrs", "--watch", "--interval=abc"]
                    .into_iter()
                    .map(String::from)
            )
            .is_err()
        );
        assert!(
            parse_args(
                ["--approve-csrs", "--interval"]
                    .into_iter()
                    .map(String::from)
            )
            .is_err()
        );
    }

    #[test]
    fn security_check_flag_is_selectable() {
        let args = parse_args(
            ["--profile", "secure", "--check-security"]
                .into_iter()
                .map(String::from),
        )
        .unwrap();
        assert!(args.check_security);
        assert_eq!(args.profile.as_deref(), Some("secure"));
    }

    #[test]
    fn rejected_and_trust_flags_are_selectable() {
        let args = parse_args(["--list-rejected"].into_iter().map(String::from)).unwrap();
        assert!(args.list_rejected);
        assert!(args.trust_cert.is_none());
        assert_eq!(args.trust_mode, TrustChoice::Auto);

        let args = parse_args(
            [
                "--trust",
                "pki/rejected/UaExpert[AB].der",
                "--trust-mode",
                "issuer",
            ]
            .into_iter()
            .map(String::from),
        )
        .unwrap();
        assert_eq!(
            args.trust_cert,
            Some(PathBuf::from("pki/rejected/UaExpert[AB].der"))
        );
        assert_eq!(args.trust_mode, TrustChoice::Issuer);

        let args = parse_args(["--trust=pki/client.der"].into_iter().map(String::from)).unwrap();
        assert_eq!(args.trust_mode, TrustChoice::Auto);

        assert!(parse_args(["--trust"].into_iter().map(String::from)).is_err());
        assert!(
            parse_args(["--trust-mode", "leaf"].into_iter().map(String::from)).is_err(),
            "--trust-mode 必须与 --trust 一起使用"
        );
        assert!(
            parse_args(
                ["--trust", "a.der", "--trust-mode", "bogus"]
                    .into_iter()
                    .map(String::from)
            )
            .is_err()
        );
        assert!(
            parse_args(
                ["--list-rejected", "--trust", "a.der"]
                    .into_iter()
                    .map(String::from)
            )
            .is_err()
        );
    }

    #[test]
    fn security_check_requires_a_server_connection() {
        let app = empty_app();
        let connections = OpcuaConnections::from_config(&app, OpcuaRole::Server);
        assert!(check_server_security(&connections).is_err());
    }

    #[test]
    fn unknown_source_and_args_are_rejected() {
        assert!(source_kind(&["--source", "plc"]).is_err());
        assert!(source_kind(&["--source"]).is_err());
        assert!(source_kind(&["--foo"]).is_err());
    }
}
