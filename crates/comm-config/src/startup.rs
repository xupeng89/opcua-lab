use anyhow::{Context, Result, bail};
use serde::Deserialize;
use std::{
    collections::BTreeMap,
    fs,
    path::{Path, PathBuf},
};

/// 默认启动入口文件；相对当前工作目录。
pub const DEFAULT_STARTUP_CONFIG: &str = "config/active.toml";

/// TUI 日志面板默认保留的日志条数。
pub const DEFAULT_LOG_LINES: usize = 20;

/// `config/active.toml` 的结构：一个当前配置档 + 若干具名配置档。
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StartupConfig {
    /// 默认使用的配置档名。
    pub profile: String,
    /// 配置档名 → server/points 文件。
    #[serde(default)]
    pub profiles: BTreeMap<String, StartupProfile>,
    /// TUI 展示设置（可选）；不写时使用默认值。
    #[serde(default)]
    pub tui: TuiConfig,
}

/// `[tui]` 段：仅影响 opcua-server-tui 的界面展示，不影响 Server 子进程。
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TuiConfig {
    /// 日志面板保留的日志条数；超出后丢弃最旧一条。默认 [`DEFAULT_LOG_LINES`]。
    #[serde(default = "default_log_lines")]
    pub log_lines: usize,
}

impl Default for TuiConfig {
    fn default() -> Self {
        Self {
            log_lines: default_log_lines(),
        }
    }
}

fn default_log_lines() -> usize {
    DEFAULT_LOG_LINES
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StartupProfile {
    pub server: PathBuf,
    pub points: PathBuf,
}

/// 已解析成可直接读取的 server/points 路径。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedStartup {
    pub server: PathBuf,
    pub points: PathBuf,
}

/// 读取启动入口配置，不做配置档选择。
pub fn load_startup_config(path: impl AsRef<Path>) -> Result<StartupConfig> {
    let path = path.as_ref();
    let content = fs::read_to_string(path)
        .with_context(|| format!("无法读取启动配置: {}", path.display()))?;
    toml::from_str(&content).with_context(|| format!("启动配置解析失败: {}", path.display()))
}

/// 按 `profile`（缺省用文件里的 `profile`）解析出 server/points 路径。
/// 相对路径以启动配置文件所在目录为基准，方便从仓库根目录直接运行。
pub fn load_startup_profile(
    path: impl AsRef<Path>,
    profile: Option<&str>,
) -> Result<ResolvedStartup> {
    let path = path.as_ref();
    let config = load_startup_config(path)?;
    let selected = profile.unwrap_or(&config.profile).trim();
    if selected.is_empty() {
        bail!("启动配置 {} 的 profile 为空", path.display());
    }

    let selected_profile = config.profiles.get(selected).with_context(|| {
        let available = if config.profiles.is_empty() {
            "<无>".to_owned()
        } else {
            config
                .profiles
                .keys()
                .map(String::as_str)
                .collect::<Vec<_>>()
                .join(", ")
        };
        format!(
            "启动配置 {} 选择未知配置档 {selected}；可用：{available}",
            path.display()
        )
    })?;

    let base = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));

    Ok(ResolvedStartup {
        server: resolve_path(base, &selected_profile.server),
        points: resolve_path(base, &selected_profile.points),
    })
}

/// 解析最终启动路径。
///
/// 优先级：
/// - `--config` + `--points` 同时给出：完全按显式路径，不读启动配置；
/// - 否则读启动配置，显式给出的单个路径覆盖对应项；
/// - `--profile` 不能和显式路径混用，避免配置档与单文件路径各来自一套配置。
pub fn resolve_startup_paths(
    active_path: &Path,
    profile: Option<&str>,
    server_override: Option<&Path>,
    points_override: Option<&Path>,
) -> Result<ResolvedStartup> {
    if profile.is_some() && (server_override.is_some() || points_override.is_some()) {
        bail!("--profile 不能和 --config/--points 同时使用");
    }

    if let (Some(server), Some(points)) = (server_override, points_override) {
        return Ok(ResolvedStartup {
            server: server.to_path_buf(),
            points: points.to_path_buf(),
        });
    }

    let mut resolved = load_startup_profile(active_path, profile)?;
    if let Some(server) = server_override {
        resolved.server = server.to_path_buf();
    }
    if let Some(points) = points_override {
        resolved.points = points.to_path_buf();
    }
    Ok(resolved)
}

fn resolve_path(base: &Path, path: &Path) -> PathBuf {
    if path.is_absolute() {
        path.to_path_buf()
    } else {
        base.join(path)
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
            "opcua-lab-startup-{name}-{}-{nanos}",
            std::process::id()
        ));
        fs::create_dir_all(&directory).expect("创建临时目录失败");
        directory
    }

    fn write_active(directory: &Path, content: &str) -> PathBuf {
        let path = directory.join("active.toml");
        fs::write(&path, content).expect("写入启动配置失败");
        path
    }

    #[test]
    fn profile_paths_are_relative_to_active_file() {
        let directory = temp_dir("relative");
        let active = write_active(
            &directory,
            r#"
profile = "no_security"

[profiles.secure]
server = "server.toml"
points = "points.toml"

[profiles.no_security]
server = "server-no-security.toml"
points = "points-no-security.toml"
"#,
        );

        let resolved = load_startup_profile(&active, None).expect("配置档应能解析");
        assert_eq!(resolved.server, directory.join("server-no-security.toml"));
        assert_eq!(resolved.points, directory.join("points-no-security.toml"));
        fs::remove_dir_all(directory).expect("清理临时目录失败");
    }

    #[test]
    fn profile_override_is_honored() {
        let directory = temp_dir("override");
        let active = write_active(
            &directory,
            r#"
profile = "secure"

[profiles.secure]
server = "server.toml"
points = "points.toml"

[profiles.no_security]
server = "server-no-security.toml"
points = "points-no-security.toml"
"#,
        );

        let resolved =
            load_startup_profile(&active, Some("no_security")).expect("覆盖配置档应能解析");
        assert_eq!(resolved.server, directory.join("server-no-security.toml"));
        fs::remove_dir_all(directory).expect("清理临时目录失败");
    }

    #[test]
    fn unknown_profile_lists_available_profiles() {
        let directory = temp_dir("unknown");
        let active = write_active(
            &directory,
            r#"
profile = "secure"

[profiles.secure]
server = "server.toml"
points = "points.toml"
"#,
        );

        let error = load_startup_profile(&active, Some("missing")).expect_err("未知配置档应当报错");
        let message = format!("{error:#}");
        assert!(message.contains("missing"), "{message}");
        assert!(message.contains("secure"), "{message}");
        fs::remove_dir_all(directory).expect("清理临时目录失败");
    }

    #[test]
    fn explicit_paths_skip_active_file() {
        let resolved = resolve_startup_paths(
            Path::new("config/active.toml"),
            None,
            Some(Path::new("custom/server.toml")),
            Some(Path::new("custom/points.toml")),
        )
        .expect("显式路径不应读取启动配置");
        assert_eq!(resolved.server, PathBuf::from("custom/server.toml"));
        assert_eq!(resolved.points, PathBuf::from("custom/points.toml"));
    }

    #[test]
    fn tui_section_defaults_and_override() {
        let directory = temp_dir("tui");
        let active = write_active(
            &directory,
            r#"
profile = "secure"

[profiles.secure]
server = "server.toml"
points = "points.toml"
"#,
        );
        let config = load_startup_config(&active).expect("缺省 tui 段应能解析");
        assert_eq!(config.tui.log_lines, DEFAULT_LOG_LINES);

        let active = write_active(
            &directory,
            r#"
profile = "secure"

[profiles.secure]
server = "server.toml"
points = "points.toml"

[tui]
log_lines = 5
"#,
        );
        let config = load_startup_config(&active).expect("显式 tui 段应能解析");
        assert_eq!(config.tui.log_lines, 5);
        fs::remove_dir_all(directory).expect("清理临时目录失败");
    }

    #[test]
    fn profile_and_explicit_paths_conflict() {
        let error = resolve_startup_paths(
            Path::new("config/active.toml"),
            Some("secure"),
            Some(Path::new("custom/server.toml")),
            None,
        )
        .expect_err("混用应当报错");
        assert!(format!("{error:#}").contains("--profile"));
    }
}
