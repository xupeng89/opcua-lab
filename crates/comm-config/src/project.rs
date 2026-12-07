//! Client TUI 的当前项目状态文件。
//!
//! 项目文件只保存“工作区状态”：当前标签、每个连接选择的浏览方式/浏览根、
//! 命名 Watch View 及其点位。连接端点、安全策略和证书仍以 `client.toml` 为准，
//! 项目文件只按连接 ID 引用，不复制密码或证书路径。

use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use std::{fs, path::Path};

/// 当前项目文件版本；结构变化时递增并做迁移。
pub const CLIENT_PROJECT_VERSION: u32 = 1;

/// 客户端当前项目。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ClientProject {
    #[serde(default = "default_version")]
    pub version: u32,
    /// 退出/保存时激活的 Server 标签。
    #[serde(default)]
    pub active_connection: Option<String>,
    /// 按连接保存的状态；`id` 对应 `client.toml` 中的 Client 连接 ID。
    #[serde(default)]
    pub connections: Vec<ProjectConnection>,
}

impl Default for ClientProject {
    fn default() -> Self {
        Self {
            version: CLIENT_PROJECT_VERSION,
            active_connection: None,
            connections: Vec::new(),
        }
    }
}

impl ClientProject {
    pub fn connection(&self, id: &str) -> Option<&ProjectConnection> {
        self.connections
            .iter()
            .find(|connection| connection.id == id)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProjectConnection {
    pub id: String,
    #[serde(default)]
    pub browse_mode: ProjectBrowseMode,
    /// 浏览根：`objects` / `views` / `i=<n>` / `s=<名称>` / `n=<NodeId>`。
    #[serde(default = "default_browse_root")]
    pub browse_root: String,
    #[serde(default)]
    pub watch_selection: ProjectWatchSelection,
    #[serde(default)]
    pub views: Vec<ProjectWatchView>,
    /// 已保存的服务器列表：`a` 手动添加或发现后确认保留的端点。
    /// 只存端点与展示信息，不存凭据；安全策略仍取 `client.toml` 的连接配置。
    #[serde(default)]
    pub devices: Vec<ProjectDevice>,
}

impl ProjectConnection {
    pub fn new(id: impl Into<String>) -> Self {
        Self {
            id: id.into(),
            browse_mode: ProjectBrowseMode::Objects,
            browse_root: default_browse_root(),
            watch_selection: ProjectWatchSelection::All,
            views: Vec::new(),
            devices: Vec::new(),
        }
    }
}

/// 项目文件里的一台已保存服务器。
///
/// `source` 记录它最初是怎么进入列表的，恢复时原样回填到发现面板的对应分组。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct ProjectDevice {
    /// 分组名：按安全策略归类，手动添加固定为 `Manual`。
    pub group: String,
    /// 规范化端点，形如 `opc.tcp://host:port`。
    pub endpoint: String,
    /// 一行摘要；旧项目文件可能没有，恢复时显示为 `saved`。
    #[serde(default = "default_device_detail")]
    pub detail: String,
    /// 来源：`scan` / `mdns` / `lds` / `manual`。
    #[serde(default)]
    pub source: ProjectDeviceSource,
}

impl ProjectDevice {
    pub fn new(
        group: impl Into<String>,
        endpoint: impl Into<String>,
        detail: impl Into<String>,
        source: ProjectDeviceSource,
    ) -> Self {
        Self {
            group: group.into(),
            endpoint: endpoint.into(),
            detail: detail.into(),
            source,
        }
    }
}

fn default_device_detail() -> String {
    "saved".into()
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "snake_case")]
pub enum ProjectDeviceSource {
    Scan,
    Mdns,
    Lds,
    #[default]
    Manual,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "snake_case")]
pub enum ProjectBrowseMode {
    #[default]
    Objects,
    Views,
    Watch,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "snake_case")]
pub enum ProjectWatchSelection {
    #[default]
    All,
    Views,
    Empty,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct ProjectWatchView {
    pub name: String,
    #[serde(default = "default_enabled")]
    pub enabled: bool,
    #[serde(default)]
    pub points: Vec<String>,
}

impl ProjectWatchView {
    pub fn new(
        name: impl Into<String>,
        points: impl IntoIterator<Item = String>,
        enabled: bool,
    ) -> Self {
        Self {
            name: name.into(),
            enabled,
            points: points.into_iter().collect(),
        }
    }
}

fn default_version() -> u32 {
    CLIENT_PROJECT_VERSION
}

fn default_browse_root() -> String {
    "objects".into()
}

fn default_enabled() -> bool {
    true
}

/// 读取项目文件；文件不存在时返回 `Ok(None)`，让上层用默认工作区启动。
pub fn load_client_project(path: impl AsRef<Path>) -> Result<Option<ClientProject>> {
    let path = path.as_ref();
    if !path.exists() {
        return Ok(None);
    }
    let content = fs::read_to_string(path)
        .with_context(|| format!("无法读取客户端项目文件: {}", path.display()))?;
    let project: ClientProject = toml::from_str(&content)
        .with_context(|| format!("客户端项目 TOML 解析失败: {}", path.display()))?;
    ensure!(
        project.version == CLIENT_PROJECT_VERSION,
        "客户端项目版本不支持: {}（期望 {}）",
        project.version,
        CLIENT_PROJECT_VERSION
    );
    Ok(Some(project))
}

/// 保存项目文件；父目录不存在时自动创建。
pub fn save_client_project(path: impl AsRef<Path>, project: &ClientProject) -> Result<()> {
    let path = path.as_ref();
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent)
            .with_context(|| format!("无法创建项目目录: {}", parent.display()))?;
    }
    let content = toml::to_string_pretty(project)
        .with_context(|| format!("客户端项目序列化失败: {}", path.display()))?;
    fs::write(path, content)
        .with_context(|| format!("无法写入客户端项目文件: {}", path.display()))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn project_round_trips_through_toml() {
        let mut project = ClientProject {
            active_connection: Some("main".into()),
            ..ClientProject::default()
        };
        let mut connection = ProjectConnection::new("main");
        connection.browse_mode = ProjectBrowseMode::Views;
        connection.browse_root = "views".into();
        connection.watch_selection = ProjectWatchSelection::Views;
        connection.views.push(ProjectWatchView::new(
            "drive",
            vec!["Process.A".into(), "Process.B".into()],
            true,
        ));
        connection.devices.push(ProjectDevice::new(
            "Basic256Sha256",
            "opc.tcp://192.168.1.10:4840",
            "1 endpoint(s) · 3ms",
            ProjectDeviceSource::Manual,
        ));
        project.connections.push(connection);

        let encoded = toml::to_string_pretty(&project).unwrap();
        let decoded: ClientProject = toml::from_str(&encoded).unwrap();
        assert_eq!(decoded.version, CLIENT_PROJECT_VERSION);
        assert_eq!(decoded.active_connection.as_deref(), Some("main"));
        let main = decoded.connection("main").unwrap();
        assert_eq!(main.browse_mode, ProjectBrowseMode::Views);
        assert_eq!(main.watch_selection, ProjectWatchSelection::Views);
        assert_eq!(main.views[0].points, vec!["Process.A", "Process.B"]);
        let device = &main.devices[0];
        assert_eq!(device.endpoint, "opc.tcp://192.168.1.10:4840");
        assert_eq!(device.detail, "1 endpoint(s) · 3ms");
        assert_eq!(device.source, ProjectDeviceSource::Manual);
    }

    #[test]
    fn repository_default_project_is_valid() {
        let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../config/client_project.toml");
        let project = load_client_project(&path)
            .expect("默认项目文件可读")
            .expect("默认项目文件存在");
        assert_eq!(project.version, CLIENT_PROJECT_VERSION);
        assert!(project.connection("opcua-client-main").is_some());
    }

    #[test]
    fn missing_project_is_not_an_error() {
        let path = std::env::temp_dir().join(format!(
            "opcua-lab-project-missing-{}.toml",
            std::process::id()
        ));
        let _ = fs::remove_file(&path);
        assert!(load_client_project(&path).unwrap().is_none());
    }

    #[test]
    fn project_without_devices_still_loads() {
        // v1 早期文件没有 devices 段；必须按空列表读取而不是解析失败。
        let content = r#"
version = 1
active_connection = "main"

[[connections]]
id = "main"
browse_mode = "objects"
browse_root = "objects"
watch_selection = "all"
views = []
"#;
        let project: ClientProject = toml::from_str(content).unwrap();
        assert!(project.connection("main").unwrap().devices.is_empty());
    }

    #[test]
    fn saved_devices_are_grouped_for_the_discovery_panel() {
        let device = |endpoint: &str, source: ProjectDeviceSource| {
            ProjectDevice::new("Basic256Sha256", endpoint, "saved", source)
        };
        let saved = vec![
            device("opc.tcp://10.0.0.5:4840", ProjectDeviceSource::Manual),
            device("opc.tcp://10.0.0.6:4840", ProjectDeviceSource::Scan),
            device("opc.tcp://10.0.0.5:4840", ProjectDeviceSource::Mdns),
        ];
        let project = ClientProject {
            active_connection: None,
            connections: vec![ProjectConnection {
                id: "main".into(),
                devices: saved.clone(),
                ..ProjectConnection::new("main")
            }],
            ..ClientProject::default()
        };
        let encoded = toml::to_string_pretty(&project).unwrap();
        let decoded: ClientProject = toml::from_str(&encoded).unwrap();
        let restored = &decoded.connection("main").unwrap().devices;
        assert_eq!(restored, &saved);
    }
}
