//! 服务端安全初始化：为启用的安全 Server 连接生成证书和信任目录。
//!
//! 只由显式命令调用；普通启动仍走 `SecuritySettings::load_certificate_bytes`，
//! 不会在这里隐式生成或覆盖任何文件。

use crate::security::{
    CertificateInfo, CertificateSpec, SecurityPolicy, generate_self_signed, inspect, issue_leaf,
    load_local_ca, validate_time, write_generated,
};
use anyhow::{Context, Result, bail, ensure};
use comm_config::OpcuaConnections;
use std::{
    collections::HashSet,
    fs,
    path::{Path, PathBuf},
};

/// 单个 Server 连接的初始化结果。
#[derive(Clone, Debug)]
pub struct CertificateInitOutcome {
    pub connection_id: String,
    pub certificate_path: PathBuf,
    pub private_key_path: PathBuf,
    pub trust_list: Option<PathBuf>,
    pub created: bool,
    /// 签发者 CN；自签名证书等于本端 CN，CA 签发时是根 CA 的 CN。
    pub issuer: Option<String>,
    pub info: Option<CertificateInfo>,
}

/// 为所有“已启用且安全策略不为 None”的 Server 连接初始化证书。
///
/// `overwrite = false` 时，已存在的证书/私钥会被跳过；只存在其中一个则报错，
/// 避免把不匹配的证书与私钥留在现场。`overwrite = true` 必须由调用方显式传入。
pub fn initialize_server_certificates(
    connections: &OpcuaConnections,
    overwrite: bool,
) -> Result<Vec<CertificateInitOutcome>> {
    let mut outcomes = Vec::new();
    let mut generated_paths = HashSet::new();

    for connection in connections.iter() {
        let policy = SecurityPolicy::parse(&connection.opcua.security_policy)
            .with_context(|| format!("连接 {} 的安全策略解析失败", connection.id))?;
        if policy == SecurityPolicy::None {
            continue;
        }

        let security = connection.opcua.security.as_ref().with_context(|| {
            format!(
                "连接 {} 启用了安全策略但缺少 security 配置；请先配置 certificate/private_key",
                connection.id
            )
        })?;
        let certificate_path = security.certificate.as_deref().with_context(|| {
            format!(
                "连接 {} 缺少 security.certificate；请先确定证书路径",
                connection.id
            )
        })?;
        let private_key_path = security.private_key.as_deref().with_context(|| {
            format!(
                "连接 {} 缺少 security.private_key；请先确定私钥路径",
                connection.id
            )
        })?;
        let certificate_path = PathBuf::from(certificate_path);
        let private_key_path = PathBuf::from(private_key_path);
        let trust_list = security.trust_list.as_deref().map(PathBuf::from);

        if !overwrite {
            let certificate_exists = certificate_path.exists();
            let private_key_exists = private_key_path.exists();
            ensure!(
                certificate_exists == private_key_exists,
                "连接 {} 的证书/私钥只存在其中一个，拒绝继续: {} / {}",
                connection.id,
                certificate_path.display(),
                private_key_path.display()
            );
            if certificate_exists && private_key_exists {
                if let Some(trust) = &trust_list {
                    prepare_trust_dir(trust, security.accept_all)?;
                }
                outcomes.push(CertificateInitOutcome {
                    connection_id: connection.id.clone(),
                    certificate_path,
                    private_key_path,
                    trust_list,
                    created: false,
                    issuer: None,
                    info: None,
                });
                continue;
            }
        }

        let key = (certificate_path.clone(), private_key_path.clone());
        if generated_paths.contains(&key) {
            continue;
        }
        generated_paths.insert(key);

        let spec = CertificateSpec::for_server(
            &connection.opcua.endpoint,
            &connection.opcua.application_uri,
        )
        .with_context(|| format!("连接 {} 的证书描述构造失败", connection.id))?;
        let pki_dir = certificate_path.parent().unwrap_or_else(|| Path::new("."));
        let generated = match load_local_ca(pki_dir)
            .with_context(|| format!("连接 {} 读取根 CA 失败", connection.id))?
        {
            Some(ca) => issue_leaf(&ca, &spec)
                .with_context(|| format!("连接 {} 用根 CA 签发证书失败", connection.id))?,
            None => generate_self_signed(&spec)
                .with_context(|| format!("连接 {} 生成服务端证书失败", connection.id))?,
        };
        let info = inspect(&generated.certificate_der)
            .with_context(|| format!("连接 {} 生成证书后解析失败", connection.id))?;
        validate_time(&info)
            .with_context(|| format!("连接 {} 生成证书有效期异常", connection.id))?;
        write_generated(&certificate_path, &private_key_path, &generated, overwrite)
            .with_context(|| format!("连接 {} 写入证书失败", connection.id))?;

        if let Some(trust) = &trust_list {
            prepare_trust_dir(trust, security.accept_all)?;
        }

        outcomes.push(CertificateInitOutcome {
            connection_id: connection.id.clone(),
            certificate_path,
            private_key_path,
            trust_list,
            created: true,
            issuer: info.issuer_common_name.clone(),
            info: Some(info),
        });
    }

    if outcomes.is_empty() {
        bail!("没有找到启用的安全 Server 连接；无需初始化证书");
    }
    Ok(outcomes)
}

/// 创建信任目录；非 `accept_all` 且目录为空时给出明确的启动前警告。
fn prepare_trust_dir(path: &Path, accept_all: bool) -> Result<()> {
    fs::create_dir_all(path).with_context(|| format!("创建信任目录失败: {}", path.display()))?;
    if !accept_all
        && fs::read_dir(path)
            .with_context(|| format!("读取信任目录失败: {}", path.display()))?
            .next()
            .is_none()
    {
        eprintln!(
            "[Security] 警告: 信任目录为空: {}；服务端安全模式启动前需放入客户端叶子证书\
             （async-opcua 服务端按叶子指纹匹配，仅放 CA 不够），或显式配置 accept_all = true（仅实验环境）",
            path.display()
        );
    }
    Ok(())
}

/// 读取路径对应证书并校验有效期；供启动前提示/后续 TUI 复用。
pub fn inspect_file(path: &Path) -> Result<CertificateInfo> {
    let bytes = fs::read(path).with_context(|| format!("读取证书失败: {}", path.display()))?;
    let info = inspect(&bytes).with_context(|| format!("解析证书失败: {}", path.display()))?;
    validate_time(&info).with_context(|| format!("证书不可用: {}", path.display()))?;
    Ok(info)
}

#[cfg(test)]
mod tests {
    use super::initialize_server_certificates;
    use comm_config::{OpcuaConnections, OpcuaRole};
    use std::path::PathBuf;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn temp_dir(name: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("系统时间应晚于 UNIX_EPOCH")
            .as_nanos();
        let path =
            std::env::temp_dir().join(format!("opcua-init-{name}-{}-{nanos}", std::process::id()));
        std::fs::create_dir_all(&path).expect("创建临时目录失败");
        path
    }

    #[test]
    fn existing_pair_is_skipped_and_missing_pair_is_generated() {
        let directory = temp_dir("server");
        let certificate = directory.join("server.der");
        let private_key = directory.join("server.key");
        let trust = directory.join("trust");
        let config = directory.join("server.toml");
        std::fs::write(
            &config,
            format!(
                r#"[application]
name = "test"
config_version = 1

[[connections]]
id = "server-a"
protocol = "opcua"
role = "server"
enabled = true

[connections.opcua]
endpoint = "opc.tcp://127.0.0.1:4840"
application_uri = "urn:dtsp:opcua:server"
namespace_uri = "urn:dtsp:opcua:lab"
security_policy = "Basic256Sha256"
security_mode = "SignAndEncrypt"

[connections.opcua.security]
certificate = "{}"
private_key = "{}"
trust_list = "{}"
"#,
                certificate.display(),
                private_key.display(),
                trust.display()
            ),
        )
        .expect("写入测试配置失败");

        let app = comm_config::load_config(&config).expect("读取测试配置失败");
        let connections = OpcuaConnections::from_config(&app, OpcuaRole::Server);
        let first =
            initialize_server_certificates(&connections, false).expect("首次初始化应生成证书");
        assert_eq!(first.len(), 1);
        assert!(first[0].created);
        assert!(certificate.is_file());
        assert!(private_key.is_file());
        assert!(trust.is_dir());
        assert_eq!(
            first[0]
                .info
                .as_ref()
                .unwrap()
                .subject_common_name
                .as_deref(),
            Some("server")
        );

        let second = initialize_server_certificates(&connections, false).expect("已有证书应跳过");
        assert_eq!(second.len(), 1);
        assert!(!second[0].created);

        let _ = std::fs::remove_dir_all(directory);
    }

    #[test]
    fn ca_signed_initialization_uses_existing_root_ca() {
        if !std::process::Command::new("openssl")
            .arg("version")
            .output()
            .is_ok_and(|output| output.status.success())
        {
            return;
        }
        let directory = temp_dir("ca-signed");
        let pki = directory.join("pki");
        crate::security::create_local_ca(&pki, "Test Root CA", "DTSP", "CN", 365)
            .expect("创建测试根 CA 失败");
        let certificate = pki.join("server.der");
        let private_key = pki.join("server.key");
        let trust = pki.join("trust");
        let config = directory.join("server.toml");
        std::fs::write(
            &config,
            format!(
                r#"[application]
name = "test"
config_version = 1

[[connections]]
id = "server-a"
protocol = "opcua"
role = "server"
enabled = true

[connections.opcua]
endpoint = "opc.tcp://127.0.0.1:4840"
application_uri = "urn:dtsp:opcua:server"
namespace_uri = "urn:dtsp:opcua:lab"
security_policy = "Basic256Sha256"
security_mode = "SignAndEncrypt"

[connections.opcua.security]
certificate = "{}"
private_key = "{}"
trust_list = "{}"
"#,
                certificate.display(),
                private_key.display(),
                trust.display()
            ),
        )
        .expect("写入测试配置失败");

        let app = comm_config::load_config(&config).expect("读取测试配置失败");
        let connections = OpcuaConnections::from_config(&app, OpcuaRole::Server);
        let outcome = initialize_server_certificates(&connections, false)
            .expect("初始化应使用现有根 CA")
            .remove(0);
        assert!(outcome.created);
        assert_eq!(outcome.issuer.as_deref(), Some("Test Root CA"));
        let info =
            crate::security::inspect(&std::fs::read(&certificate).expect("读取生成证书失败"))
                .expect("解析生成证书失败");
        assert!(!info.self_signed);

        let _ = std::fs::remove_dir_all(directory);
    }

    #[test]
    fn one_sided_pair_is_rejected() {
        let directory = temp_dir("one-sided");
        let certificate = directory.join("server.der");
        let private_key = directory.join("server.key");
        std::fs::write(&certificate, b"not a certificate").expect("写入占位证书失败");
        let config = directory.join("server.toml");
        std::fs::write(
            &config,
            format!(
                r#"[application]
name = "test"
config_version = 1

[[connections]]
id = "server-a"
protocol = "opcua"
role = "server"
enabled = true

[connections.opcua]
endpoint = "opc.tcp://127.0.0.1:4840"
application_uri = "urn:dtsp:opcua:server"
namespace_uri = "urn:dtsp:opcua:lab"
security_policy = "Basic256Sha256"
security_mode = "SignAndEncrypt"

[connections.opcua.security]
certificate = "{}"
private_key = "{}"
"#,
                certificate.display(),
                private_key.display()
            ),
        )
        .expect("写入测试配置失败");

        let app = comm_config::load_config(&config).expect("读取测试配置失败");
        let connections = OpcuaConnections::from_config(&app, OpcuaRole::Server);
        let error = initialize_server_certificates(&connections, false)
            .expect_err("证书/私钥只存在一个时应拒绝");
        assert!(error.to_string().contains("只存在其中一个"), "{error}");

        let _ = std::fs::remove_dir_all(directory);
    }
}
