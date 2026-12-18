//! 安全路径写回：只修改指定连接的 `[connections.opcua.security]`。
//!
//! 不使用整份 TOML 重新序列化——那会丢掉注释、手写格式与未知字段。这里用
//! `toml_edit` 就地改表，写前备份 `.bak`，写前后各解析校验一次，失败回滚。
//! 证书生成仍由调用方显式触发，本模块只负责把路径写进配置。

use crate::{loader::load_config, validate_config};
use anyhow::{Context, Result, ensure};
use std::{
    fs,
    path::{Path, PathBuf},
    process,
};

/// 一次安全路径写回的结果。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EditSummary {
    /// 路径本来就一致时为 `false`，此时不写盘也不产生备份。
    pub changed: bool,
    /// 写盘前的 `.bak` 备份路径。
    pub backup: Option<PathBuf>,
}

/// 更新一个已存在的多证书组路径。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CertificateGroupPathUpdate {
    pub name: String,
    pub certificate: PathBuf,
    pub private_key: PathBuf,
}

/// 可写回的安全路径；`None` 表示保持原值不变。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SecurityPathUpdate {
    pub certificate: Option<PathBuf>,
    pub private_key: Option<PathBuf>,
    pub trust_list: Option<PathBuf>,
    pub rejected_dir: Option<PathBuf>,
    /// 客户端多证书组：写回当前启用的组名。
    pub active_certificate_group: Option<String>,
    /// 客户端多证书组：更新指定组的证书/私钥路径。
    pub certificate_group_paths: Option<CertificateGroupPathUpdate>,
}

impl SecurityPathUpdate {
    fn is_empty(&self) -> bool {
        self.certificate.is_none()
            && self.private_key.is_none()
            && self.trust_list.is_none()
            && self.rejected_dir.is_none()
            && self.active_certificate_group.is_none()
            && self.certificate_group_paths.is_none()
    }
}

/// 写回证书/私钥/信任目录路径（计划中的基础签名）。
pub fn set_security_paths(
    config_path: &Path,
    connection_id: &str,
    certificate: Option<&Path>,
    private_key: Option<&Path>,
    trust_list: Option<&Path>,
) -> Result<EditSummary> {
    set_security_paths_full(
        config_path,
        connection_id,
        &SecurityPathUpdate {
            certificate: certificate.map(Path::to_path_buf),
            private_key: private_key.map(Path::to_path_buf),
            trust_list: trust_list.map(Path::to_path_buf),
            rejected_dir: None,
            active_certificate_group: None,
            certificate_group_paths: None,
        },
    )
}

/// 写回全部安全路径，额外支持 `rejected_dir`。
///
/// 只改 `id == connection_id` 且 `protocol == "opcua"` 的 `security` 表；
/// 找不到连接时报错，不创建新的连接。路径为绝对路径且位于当前工作目录下时
/// 转成相对路径，保持与仓库内既有配置一致。
pub fn set_security_paths_full(
    config_path: &Path,
    connection_id: &str,
    update: &SecurityPathUpdate,
) -> Result<EditSummary> {
    ensure!(!update.is_empty(), "没有需要写回的安全路径");
    ensure!(
        !connection_id.trim().is_empty(),
        "写回安全路径时连接 ID 不能为空"
    );

    let original = fs::read_to_string(config_path)
        .with_context(|| format!("读取配置失败: {}", config_path.display()))?;
    let mut document: toml_edit::DocumentMut = original
        .parse()
        .with_context(|| format!("TOML 解析失败: {}", config_path.display()))?;

    let updates = [
        ("certificate", update.certificate.as_deref()),
        ("private_key", update.private_key.as_deref()),
        ("trust_list", update.trust_list.as_deref()),
        ("rejected_dir", update.rejected_dir.as_deref()),
    ];
    let mut changed = false;

    let connections = document
        .get_mut("connections")
        .and_then(toml_edit::Item::as_array_of_tables_mut)
        .with_context(|| format!("配置缺少 connections 数组: {}", config_path.display()))?;
    let table = connections
        .iter_mut()
        .find(|connection| {
            connection.get("id").and_then(toml_edit::Item::as_str) == Some(connection_id)
                && connection.get("protocol").and_then(toml_edit::Item::as_str) == Some("opcua")
        })
        .with_context(|| format!("找不到 OPC UA 连接: {connection_id}"))?;

    // 配置形状是 [[connections]] → [connections.opcua] → [connections.opcua.security]。
    if !table.contains_key("opcua") {
        table.insert("opcua", toml_edit::table());
    }
    let opcua = table
        .get_mut("opcua")
        .and_then(toml_edit::Item::as_table_mut)
        .context("opcua 不是 TOML 表")?;
    if !opcua.contains_key("security") {
        opcua.insert("security", toml_edit::table());
    }
    let security = opcua
        .get_mut("security")
        .and_then(toml_edit::Item::as_table_mut)
        .context("security 不是 TOML 表")?;

    for (key, path) in updates {
        let Some(path) = path else { continue };
        let value = stored_path(path).to_string_lossy().into_owned();
        if security.get(key).and_then(toml_edit::Item::as_str) == Some(value.as_str()) {
            continue;
        }
        security.insert(key, toml_edit::value(value));
        changed = true;
    }
    if let Some(group) = update.active_certificate_group.as_deref()
        && security
            .get("active_certificate_group")
            .and_then(toml_edit::Item::as_str)
            != Some(group)
    {
        security.insert("active_certificate_group", toml_edit::value(group));
        changed = true;
    }
    if let Some(group_update) = &update.certificate_group_paths {
        let groups = security
            .get_mut("certificate_groups")
            .and_then(toml_edit::Item::as_array_of_tables_mut)
            .with_context(|| {
                format!("连接 {connection_id} 的 security 缺少 certificate_groups 数组")
            })?;
        let table = groups
            .iter_mut()
            .find(|table| {
                table.get("name").and_then(toml_edit::Item::as_str)
                    == Some(group_update.name.as_str())
            })
            .with_context(|| format!("找不到证书组: {}", group_update.name))?;
        for (key, path) in [
            ("certificate", &group_update.certificate),
            ("private_key", &group_update.private_key),
        ] {
            let value = stored_path(path).to_string_lossy().into_owned();
            if table.get(key).and_then(toml_edit::Item::as_str) == Some(value.as_str()) {
                continue;
            }
            table.insert(key, toml_edit::value(value));
            changed = true;
        }
    }

    if !changed {
        return Ok(EditSummary {
            changed: false,
            backup: None,
        });
    }

    let edited = document.to_string();
    validate_edited(&edited, config_path)?;

    let backup = backup_path(config_path);
    fs::write(&backup, original.as_bytes())
        .with_context(|| format!("备份配置失败: {}", backup.display()))?;
    if let Err(error) = write_atomic(config_path, edited.as_bytes()) {
        let _ = fs::write(config_path, original.as_bytes());
        return Err(error).with_context(|| format!("写回配置失败: {}", config_path.display()));
    }

    // 写后重新加载：磁盘上的文件必须仍然是合法且通过校验的配置。
    if let Err(error) = load_config(config_path).and_then(|app| validate_config(&app)) {
        let _ = fs::write(config_path, original.as_bytes());
        return Err(error).context("写回后配置校验失败，已恢复原文件");
    }

    Ok(EditSummary {
        changed: true,
        backup: Some(backup),
    })
}

fn validate_edited(contents: &str, config_path: &Path) -> Result<()> {
    // 走同一套解析入口：带 extends 的配置需要先把公共配置合并进来再校验。
    let app = crate::loader::parse_config_str(contents, config_path)
        .with_context(|| format!("写回后的配置解析失败: {}", config_path.display()))?;
    validate_config(&app)
}

fn backup_path(config_path: &Path) -> PathBuf {
    let file_name = config_path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("config.toml");
    config_path.with_file_name(format!("{file_name}.bak"))
}

fn stored_path(path: &Path) -> PathBuf {
    if path.is_absolute()
        && let Ok(root) = std::env::current_dir()
        && let Ok(relative) = path.strip_prefix(root)
    {
        return relative.to_path_buf();
    }
    path.to_path_buf()
}

fn write_atomic(path: &Path, contents: &[u8]) -> Result<()> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent)
            .with_context(|| format!("创建配置目录失败: {}", parent.display()))?;
    }
    let file_name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("config.toml");
    let temporary = path.with_file_name(format!(".{file_name}.tmp.{}", process::id()));
    fs::write(&temporary, contents)
        .with_context(|| format!("写入临时配置失败: {}", temporary.display()))?;
    #[cfg(windows)]
    if path.exists() {
        fs::remove_file(path).with_context(|| format!("移除旧配置失败: {}", path.display()))?;
    }
    if let Err(error) = fs::rename(&temporary, path) {
        let _ = fs::remove_file(&temporary);
        return Err(error).with_context(|| format!("替换配置失败: {}", path.display()));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    const BASE: &str = r#"[application]
name = "test"
config_version = 1

# 保留这段注释
[[connections]]
id = "server-a"
protocol = "opcua"
role = "server"
enabled = true

[connections.opcua]
endpoint = "opc.tcp://127.0.0.1:4840"
application_uri = "urn:test"
namespace_uri = "urn:test:ns"
security_policy = "Basic256Sha256"
security_mode = "SignAndEncrypt"
# 安全注释
[connections.opcua.security]
certificate = "old.der"
private_key = "old.key"
trust_list = "old-trust"
# 未涉及的安全字段也要保留
crl_list = "old-crl"

[[connections.opcua.security.users]]
username = "operator"
password = "secret"
role = "admin"

[[connections]]
id = "server-b"
protocol = "opcua"
role = "server"
enabled = true

[connections.opcua]
endpoint = "opc.tcp://127.0.0.1:4841"
application_uri = "urn:test"
namespace_uri = "urn:test:ns"
security_policy = "None"
security_mode = "None"
"#;

    fn temp_dir(name: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("系统时间应晚于 UNIX_EPOCH")
            .as_nanos();
        let path =
            std::env::temp_dir().join(format!("opcua-edit-{name}-{}-{nanos}", process::id()));
        fs::create_dir_all(&path).expect("创建临时目录失败");
        path
    }

    #[test]
    fn writes_only_target_connection_and_preserves_comments() {
        let directory = temp_dir("write");
        let config = directory.join("server.toml");
        fs::write(&config, BASE).unwrap();

        let summary = set_security_paths_full(
            &config,
            "server-a",
            &SecurityPathUpdate {
                certificate: Some(PathBuf::from("new/server.der")),
                private_key: Some(PathBuf::from("new/server.key")),
                trust_list: Some(PathBuf::from("new/trust")),
                rejected_dir: Some(PathBuf::from("new/rejected")),
                ..SecurityPathUpdate::default()
            },
        )
        .unwrap();

        assert!(summary.changed);
        assert_eq!(summary.backup, Some(directory.join("server.toml.bak")));
        let edited = fs::read_to_string(&config).unwrap();
        assert!(edited.contains("# 保留这段注释"));
        assert!(edited.contains("# 安全注释"));
        assert!(edited.contains("crl_list = \"old-crl\""));
        assert!(edited.contains("certificate = \"new/server.der\""));
        assert!(edited.contains("rejected_dir = \"new/rejected\""));
        assert!(!edited.contains("certificate = \"old.der\""));
        assert_eq!(fs::read_to_string(summary.backup.unwrap()).unwrap(), BASE);

        let _ = fs::remove_dir_all(directory);
    }

    #[test]
    fn unchanged_paths_do_not_create_backup() {
        let directory = temp_dir("unchanged");
        let config = directory.join("server.toml");
        fs::write(&config, BASE).unwrap();

        let summary = set_security_paths(
            &config,
            "server-a",
            Some(Path::new("old.der")),
            Some(Path::new("old.key")),
            Some(Path::new("old-trust")),
        )
        .unwrap();

        assert!(!summary.changed);
        assert_eq!(summary.backup, None);
        assert_eq!(fs::read_to_string(&config).unwrap(), BASE);
        assert!(!config.with_extension("toml.bak").exists());

        let _ = fs::remove_dir_all(directory);
    }

    #[test]
    fn unknown_connection_is_rejected_without_touching_file() {
        let directory = temp_dir("unknown");
        let config = directory.join("server.toml");
        fs::write(&config, BASE).unwrap();

        let error = set_security_paths(&config, "missing", Some(Path::new("x.der")), None, None)
            .unwrap_err();
        assert!(error.to_string().contains("找不到 OPC UA 连接"), "{error}");
        assert_eq!(fs::read_to_string(&config).unwrap(), BASE);

        let _ = fs::remove_dir_all(directory);
    }

    #[test]
    fn invalid_result_is_restored() {
        let directory = temp_dir("invalid");
        let config = directory.join("server.toml");
        let invalid = BASE.replace("config_version = 1", "config_version = 99");
        fs::write(&config, invalid.as_str()).unwrap();

        // 原配置本身不合法时，校验失败发生在写盘之前。
        let error = set_security_paths(&config, "server-a", Some(Path::new("x.der")), None, None)
            .unwrap_err();
        assert!(error.to_string().contains("校验失败") || error.to_string().contains("配置版本"));
        assert_eq!(fs::read_to_string(&config).unwrap(), invalid);

        let _ = fs::remove_dir_all(directory);
    }
}
