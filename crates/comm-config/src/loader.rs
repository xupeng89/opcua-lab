use crate::model::{AppConfig, LdsServiceConfig};
use anyhow::{Context, Result, ensure};
use std::{fs, path::Path, path::PathBuf};

/// 子配置继承公共配置的字段：`extends = "server_common.toml"`（相对当前文件）。
const EXTENDS_KEY: &str = "extends";
/// 公共配置按协议分组的默认值：`[defaults.opcua]` / `[defaults.mqtt]` / `[defaults.modbus_tcp]`。
const DEFAULTS_KEY: &str = "defaults";
/// 允许出现在 `[defaults]` 下的协议名，与 `[[connections]]` 的 `protocol` 取值一致。
const DEFAULT_PROTOCOLS: [&str; 3] = ["opcua", "mqtt", "modbus_tcp"];

pub fn load_config(path: impl AsRef<Path>) -> Result<AppConfig> {
    let path = path.as_ref();
    let content = fs::read_to_string(path)
        .with_context(|| format!("无法读取配置文件: {}", path.display()))?;
    parse_config_str(&content, path)
}

/// 解析配置文本并应用 `extends` 继承；`path` 用于解析相对路径与报错定位。
///
/// 继承规则（只支持一层，公共配置自身不能再 `extends`）：
/// - `[application]`：子文件没写就整段继承；写了则与公共配置逐字段合并，子文件优先；
/// - `[defaults.<protocol>]`：作为每个同协议连接的底稿，与 `[[connections]].<protocol>`
///   逐层合并，子文件同名字段优先；数组（如 `users`）整体覆盖，不按元素合并；
/// - 公共配置只允许 `[application]` 与 `[defaults.*]`，多出其它键直接报错。
pub fn parse_config_str(contents: &str, path: &Path) -> Result<AppConfig> {
    let table = resolve_extends(contents, path)?;
    let config: AppConfig = table
        .try_into()
        .with_context(|| format!("配置解析失败: {}", path.display()))?;
    Ok(config)
}

/// 加载独立 LDS 配置（`opcua-lds` 使用），解析后立即校验。
pub fn load_lds_service_config(path: impl AsRef<Path>) -> Result<LdsServiceConfig> {
    let path = path.as_ref();
    let content = fs::read_to_string(path)
        .with_context(|| format!("无法读取 LDS 配置文件: {}", path.display()))?;
    parse_lds_service_config_str(&content, path)
}

/// 解析独立 LDS 配置文本并校验字段。
pub fn parse_lds_service_config_str(contents: &str, path: &Path) -> Result<LdsServiceConfig> {
    let config: LdsServiceConfig = toml::from_str(contents)
        .with_context(|| format!("LDS 配置解析失败: {}", path.display()))?;
    config
        .validate()
        .map_err(|error| anyhow::anyhow!("{}: {error}", path.display()))?;
    Ok(config)
}

fn resolve_extends(contents: &str, path: &Path) -> Result<toml::Table> {
    let mut table = parse_table(contents, path)?;

    let Some(extends) = table.remove(EXTENDS_KEY) else {
        ensure!(
            !table.contains_key(DEFAULTS_KEY),
            "{}: defaults 只能写在被 extends 指向的公共配置里",
            path.display()
        );
        return Ok(table);
    };

    let base_ref = extends
        .as_str()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .with_context(|| format!("{}: extends 必须是非空字符串路径", path.display()))?;
    let base_path = resolve_base_path(path, base_ref);
    let base_content = fs::read_to_string(&base_path).with_context(|| {
        format!(
            "{}: 无法读取公共配置（extends = {base_ref}）: {}",
            path.display(),
            base_path.display()
        )
    })?;
    let mut base = parse_table(&base_content, &base_path)?;
    ensure!(
        !base.contains_key(EXTENDS_KEY),
        "{}: 公共配置不支持再次 extends（只支持一层继承）",
        base_path.display()
    );

    let defaults = match base.remove(DEFAULTS_KEY) {
        Some(toml::Value::Table(defaults)) => defaults,
        Some(other) => anyhow::bail!(
            "{}: defaults 必须是表（如 [defaults.opcua]），实际是 {}",
            base_path.display(),
            other.type_str()
        ),
        None => toml::Table::new(),
    };
    for (protocol, value) in &defaults {
        ensure!(
            DEFAULT_PROTOCOLS.contains(&protocol.as_str()),
            "{}: defaults 下不认识的协议 {protocol}（可用: {}）",
            base_path.display(),
            DEFAULT_PROTOCOLS.join(" / ")
        );
        ensure!(
            value.is_table(),
            "{}: defaults.{protocol} 必须是表（如 [defaults.{protocol}]）",
            base_path.display()
        );
    }

    let base_application = base.remove("application");
    if let Some((key, _)) = base.iter().next() {
        anyhow::bail!(
            "{}: 公共配置只允许 [application] 与 [defaults.<protocol>]，多出 {key}",
            base_path.display()
        );
    }

    // [application]：公共配置为底，子文件逐字段覆盖；子文件没写就整段继承。
    if let Some(base_application) = base_application {
        match table.get_mut("application") {
            Some(toml::Value::Table(child)) => {
                if let toml::Value::Table(mut merged) = base_application {
                    deep_merge(&mut merged, child);
                    *child = merged;
                }
            }
            Some(_) => {}
            None => {
                table.insert("application".to_owned(), base_application);
            }
        }
    }

    // 把 [defaults.<protocol>] 合并进每条同协议连接；子文件已写的字段优先。
    if let Some(connections) = table
        .get_mut("connections")
        .and_then(toml::Value::as_array_mut)
    {
        for connection in connections {
            let Some(connection) = connection.as_table_mut() else {
                continue;
            };
            let Some(protocol) = connection
                .get("protocol")
                .and_then(toml::Value::as_str)
                .map(str::to_owned)
            else {
                continue;
            };
            let Some(toml::Value::Table(defaults)) = defaults.get(&protocol) else {
                continue;
            };
            let mut merged = defaults.clone();
            match connection.get_mut(&protocol) {
                Some(toml::Value::Table(child)) => {
                    deep_merge(&mut merged, child);
                    *child = merged;
                }
                Some(_) => {}
                None => {
                    connection.insert(protocol, toml::Value::Table(merged));
                }
            }
        }
    }

    Ok(table)
}

fn parse_table(contents: &str, path: &Path) -> Result<toml::Table> {
    contents
        .parse::<toml::Table>()
        .with_context(|| format!("TOML 解析失败: {}", path.display()))
}

fn resolve_base_path(config_path: &Path, extends: &str) -> PathBuf {
    let raw = Path::new(extends);
    if raw.is_absolute() {
        return raw.to_path_buf();
    }
    config_path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."))
        .join(raw)
}

/// 表递归合并，`over` 的标量与数组直接覆盖 `base`；数组不按元素合并。
fn deep_merge(base: &mut toml::Table, over: &toml::Table) {
    for (key, value) in over {
        match (base.get_mut(key), value) {
            (Some(toml::Value::Table(base_table)), toml::Value::Table(over_table)) => {
                deep_merge(base_table, over_table);
            }
            _ => {
                base.insert(key.clone(), value.clone());
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn temp_dir(name: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("系统时间应晚于 UNIX_EPOCH")
            .as_nanos();
        let directory = std::env::temp_dir().join(format!(
            "opcua-lab-loader-{name}-{}-{nanos}",
            std::process::id()
        ));
        fs::create_dir_all(&directory).expect("创建临时目录失败");
        directory
    }

    const COMMON: &str = r#"[application]
name = "common-app"
config_version = 1

[defaults.opcua]
namespace_uri = "urn:test:ns"
security_policy = "Basic256Sha256"
security_mode = "SignAndEncrypt"

[defaults.opcua.security]
trust_list = "config/pki/trust-server"
rejected_dir = "config/pki/rejected"

[[defaults.opcua.security.users]]
username = "operator"
password = "operator-secret"
role = "operator"

[defaults.opcua.discovery.mdns]
enabled = true
"#;

    const CHILD: &str = r#"extends = "server_common.toml"

[[connections]]
id = "opcua-main"
protocol = "opcua"
role = "server"
enabled = true

[connections.opcua]
endpoint = "opc.tcp://0.0.0.0:8840"
application_uri = "urn:test:server:main"

[connections.opcua.security]
certificate = "config/pki/server.der"
private_key = "config/pki/server.key"
"#;

    fn write_pair(name: &str, common: &str, child: &str) -> (PathBuf, PathBuf) {
        let directory = temp_dir(name);
        fs::write(directory.join("server_common.toml"), common).expect("写入公共配置失败");
        let child_path = directory.join("server_8840.toml");
        fs::write(&child_path, child).expect("写入子配置失败");
        (directory, child_path)
    }

    #[test]
    fn extends_merges_defaults_into_connection() {
        let (directory, child) = write_pair("merge", COMMON, CHILD);
        let app = load_config(&child).expect("extends 配置应能解析");

        assert_eq!(app.application.name, "common-app");
        let (id, opcua) = app
            .enabled_opcua_connections(crate::OpcuaRole::Server)
            .next()
            .expect("应有一条启用的 Server 连接");
        assert_eq!(id, "opcua-main");
        assert_eq!(opcua.endpoint, "opc.tcp://0.0.0.0:8840");
        assert_eq!(opcua.namespace_uris, vec!["urn:test:ns"]);
        assert_eq!(opcua.security_policy, "Basic256Sha256");
        assert_eq!(opcua.security_mode, "SignAndEncrypt");

        let security = opcua.security.as_ref().expect("security 应合并出");
        assert_eq!(
            security.certificate.as_deref(),
            Some("config/pki/server.der")
        );
        assert_eq!(
            security.private_key.as_deref(),
            Some("config/pki/server.key"),
            "子文件字段应保留"
        );
        assert_eq!(
            security.trust_list.as_deref(),
            Some("config/pki/trust-server"),
            "公共默认值应继承"
        );
        assert_eq!(security.users.len(), 1);
        assert_eq!(security.users[0].username, "operator");

        let discovery = opcua.discovery.as_ref().expect("discovery 应合并出");
        assert!(discovery.mdns.as_ref().expect("mdns 应继承").enabled);

        fs::remove_dir_all(directory).expect("清理临时目录失败");
    }

    #[test]
    fn child_overrides_scalars_and_replaces_arrays() {
        let child = r#"extends = "server_common.toml"

[application]
name = "child-app"

[[connections]]
id = "opcua-main"
protocol = "opcua"
role = "server"
enabled = true

[connections.opcua]
endpoint = "opc.tcp://0.0.0.0:8840"
application_uri = "urn:test:server:main"
namespace_uri = "urn:test:custom"
security_policy = "Aes128_Sha256_RsaOaep"
security_mode = "Sign"

[connections.opcua.security]
trust_list = "custom/trust"

[[connections.opcua.security.users]]
username = "only-viewer"
password = "pw"
role = "viewer"
"#;
        let (directory, child_path) = write_pair("override", COMMON, child);
        let app = load_config(&child_path).expect("覆盖配置应能解析");

        assert_eq!(app.application.name, "child-app");
        let (_, opcua) = app
            .enabled_opcua_connections(crate::OpcuaRole::Server)
            .next()
            .expect("应有一条启用的 Server 连接");
        assert_eq!(opcua.namespace_uris, vec!["urn:test:custom"]);
        assert_eq!(opcua.security_policy, "Aes128_Sha256_RsaOaep");
        assert_eq!(opcua.security_mode, "Sign");

        let security = opcua.security.as_ref().expect("security 应合并出");
        assert_eq!(security.trust_list.as_deref(), Some("custom/trust"));
        assert_eq!(security.users.len(), 1, "users 数组整体覆盖");
        assert_eq!(security.users[0].username, "only-viewer");
        assert_eq!(
            security.rejected_dir.as_deref(),
            Some("config/pki/rejected"),
            "未覆盖的公共字段仍保留"
        );

        fs::remove_dir_all(directory).expect("清理临时目录失败");
    }

    #[test]
    fn missing_base_is_reported_with_extend_target() {
        let directory = temp_dir("missing-base");
        let child = directory.join("server_8840.toml");
        fs::write(
            &child,
            CHILD.replace("server_common.toml", "no_such_common.toml"),
        )
        .expect("写入子配置失败");
        let error = load_config(&child).expect_err("公共配置缺失应报错");
        let message = format!("{error:#}");
        assert!(message.contains("no_such_common.toml"), "{message}");
        fs::remove_dir_all(directory).expect("清理临时目录失败");
    }

    #[test]
    fn chained_extends_is_rejected() {
        let common = format!("extends = \"other.toml\"\n{COMMON}");
        let (directory, child) = write_pair("chained", &common, CHILD);
        let error = load_config(&child).expect_err("二级继承应报错");
        let message = format!("{error:#}");
        assert!(message.contains("只支持一层"), "{message}");
        fs::remove_dir_all(directory).expect("清理临时目录失败");
    }

    #[test]
    fn defaults_only_allowed_in_common_file() {
        let directory = temp_dir("defaults-child");
        let child = directory.join("server_8840.toml");
        fs::write(
            &child,
            format!("[defaults.opcua]\nendpoint = \"x\"\n{CHILD}"),
        )
        .expect("写入子配置失败");
        let error = load_config(&child).expect_err("子配置写 defaults 应报错");
        assert!(format!("{error:#}").contains("defaults"));
        fs::remove_dir_all(directory).expect("清理临时目录失败");
    }

    #[test]
    fn unknown_default_protocol_is_rejected() {
        let common = format!("{COMMON}\n[defaults.udp]\nendpoint = \"x\"\n");
        let (directory, child) = write_pair("unknown-proto", &common, CHILD);
        let error = load_config(&child).expect_err("未知协议默认值应报错");
        let message = format!("{error:#}");
        assert!(message.contains("udp"), "{message}");
        fs::remove_dir_all(directory).expect("清理临时目录失败");
    }

    #[test]
    fn parse_config_str_resolves_extends_relative_to_path() {
        let (directory, child) = write_pair("parse-str", COMMON, CHILD);
        let contents = fs::read_to_string(&child).expect("读取子配置失败");
        let app = parse_config_str(&contents, &child).expect("按路径解析应成功");
        assert_eq!(app.connections.len(), 1);
        fs::remove_dir_all(directory).expect("清理临时目录失败");
    }
}
