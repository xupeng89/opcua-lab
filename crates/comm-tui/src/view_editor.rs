//! Server TUI F2 组 View 与 F3 单 View 数据范围。
//!
//! F2 在内存里维护 `points.toml` 的 `[[views]]` 草稿：节点树用 `Space` 把对象/点位
//! 配置 ID 加入或移出当前 View，`s` 校验并写回配置（保留注释、`.bak` 备份、原子替换）；
//! View 属于结构配置，写回后需重启服务端才会加载为标准 OPC UA View。
//!
//! F3 只展示当前选中的服务端 View：从 Objects 完整树按 View 节点链接取出子树作为
//! 节点树，并把订阅范围收窄到该 View 下所有点位。未配置任何 View 时退回全量树。

use crate::point_page::{PageNotice, concise_error, store_snapshot};
use crate::state::{App, Entry};
use comm_opcua::client::NodeRef;
use comm_points::ViewConfig;
use std::collections::HashSet;

pub const MAX_VIEW_NAME_CHARS: usize = 64;

/// F2 的服务端 View 草稿状态；`views` 与 `points_config.config.views` 不一致即未保存。
#[derive(Clone, Debug, Default)]
pub struct ViewEditorState {
    pub views: Vec<ViewConfig>,
    pub selected: usize,
    pub message: Option<PageNotice>,
}

impl App {
    /// 最近一次从磁盘加载的服务端 View 列表；Client TUI 或配置缺失时为空。
    pub fn saved_views(&self) -> &[ViewConfig] {
        self.points_config
            .as_ref()
            .map(|snapshot| snapshot.config.views.as_slice())
            .unwrap_or(&[])
    }

    /// F2 草稿是否有未保存修改。
    pub fn views_dirty(&self) -> bool {
        self.view_editor.views != self.saved_views()
    }

    /// 当前选中的 F2 草稿 View。
    pub fn draft_view(&self) -> Option<&ViewConfig> {
        self.view_editor.views.get(self.view_editor.selected)
    }

    /// F3 当前查看的服务端 View。
    pub fn active_server_view(&self) -> Option<&ViewConfig> {
        let id = self.active_view.as_deref()?;
        self.saved_views().iter().find(|view| view.id == id)
    }

    /// 用磁盘快照重置 F2 草稿（启动加载或外部修改文件后调用）。
    pub fn reset_view_editor_from_snapshot(&mut self) {
        self.view_editor.views = self.saved_views().to_vec();
        self.view_editor.selected = self
            .view_editor
            .selected
            .min(self.view_editor.views.len().saturating_sub(1));
        self.view_editor.message = None;
    }

    /// 确保 `active_view` 指向仍存在的服务端 View；不存在时选第一个或清空。
    /// 返回是否发生了选择变化。
    pub fn sync_active_server_view(&mut self) -> bool {
        let before = self.active_view.clone();
        if before
            .as_deref()
            .is_some_and(|id| self.saved_views().iter().any(|view| view.id == id))
        {
            return false;
        }
        self.active_view = self.saved_views().first().map(|view| view.id.clone());
        self.active_view != before
    }

    /// 把当前选中的服务端 View 展开成 F3 节点树：按 `view.nodes` 的配置 ID 从完整
    /// Objects 树中取出目标节点及其后代，并归一化层级深度。
    pub fn synthesize_view_entries(&self, view: &ViewConfig) -> Vec<Entry> {
        let mut entries = Vec::new();
        let mut seen: HashSet<NodeRef> = HashSet::new();
        for target in &view.nodes {
            let target = target.trim();
            if target.is_empty() {
                continue;
            }
            let Some(start) = self
                .objects_entries
                .iter()
                .position(|entry| entry.node_id.as_string_id().is_some_and(|id| id == target))
            else {
                continue;
            };
            let base_depth = self.objects_entries[start].depth;
            for (offset, entry) in self.objects_entries[start..].iter().enumerate() {
                if offset > 0 && entry.depth <= base_depth {
                    break;
                }
                if !seen.insert(entry.node_id.clone()) {
                    continue;
                }
                let mut cloned = entry.clone();
                cloned.depth = entry.depth.saturating_sub(base_depth);
                entries.push(cloned);
            }
        }
        entries
    }

    /// 按当前 `active_view` 重新计算订阅范围名（与 `point_names` 对齐），不修改节点树。
    pub fn refresh_server_view_scope(&mut self) {
        if !self.server_monitor {
            return;
        }
        let Some(view) = self.active_server_view().cloned() else {
            self.view_scope_names = None;
            return;
        };
        let entries = self.synthesize_view_entries(&view);
        let known: HashSet<&str> = self.point_names.values().map(String::as_str).collect();
        let mut names = HashSet::new();
        for entry in &entries {
            if matches!(entry.data_type.as_str(), "Object" | "Group" | "Method") {
                continue;
            }
            let name = self.point_name(entry);
            if known.contains(name) {
                names.insert(name.to_owned());
            }
        }
        let mut names: Vec<String> = names.into_iter().collect();
        names.sort();
        self.view_scope_names = Some(names);
    }

    /// 进入/刷新 F3 时按当前服务端 View 重建节点树；没有服务端 View 时退回全量树。
    pub fn rebuild_server_view_tree(&mut self) {
        if !self.server_monitor {
            return;
        }
        self.sync_active_server_view();
        self.refresh_server_view_scope();
        let entries = match self.active_server_view() {
            Some(view) => self.synthesize_view_entries(view),
            None => self.objects_entries.clone(),
        };
        self.entries = entries;
        self.collapsed.clear();
        self.filter = None;
        self.refresh_visible();
    }

    /// 进入 F2 时恢复完整 Objects 树（组 View 需要看到所有对象/点位）。
    pub fn prepare_server_views_page(&mut self) {
        if !self.server_monitor {
            return;
        }
        self.entries = self.objects_entries.clone();
        self.collapsed.clear();
        self.filter = None;
        self.refresh_visible();
    }

    /// 进入 F3：同步当前 View 并重建节点树；返回是否发生 View 选择变化。
    pub fn prepare_server_data_page(&mut self) -> bool {
        if !self.server_monitor {
            return false;
        }
        let changed = self.sync_active_server_view();
        self.rebuild_server_view_tree();
        changed
    }

    /// F2 切换草稿 View（`[` / `]`）。
    pub fn cycle_view_draft(&mut self, delta: isize) -> bool {
        let count = self.view_editor.views.len();
        if count == 0 {
            return false;
        }
        let current = self.view_editor.selected.min(count - 1) as isize;
        let next = (current + delta).rem_euclid(count as isize) as usize;
        self.view_editor.selected = next;
        self.view_editor.message = None;
        true
    }

    /// 新建空 View 草稿；空名、重复或超过长度限制时返回错误文本。
    pub fn create_view_draft(&mut self, name: &str) -> Result<usize, String> {
        if self.points_config.is_none() {
            return Err("points.toml 未加载，无法创建 View".into());
        }
        let name = name.trim();
        if name.is_empty() {
            return Err("View 名称不能为空".into());
        }
        if name.chars().count() > MAX_VIEW_NAME_CHARS {
            return Err(format!("View 名称不能超过 {MAX_VIEW_NAME_CHARS} 字符"));
        }
        if self.view_editor.views.iter().any(|view| view.id == name) {
            return Err(format!("View ID 已存在: {name}"));
        }
        if let Some(snapshot) = &self.points_config {
            let config = &snapshot.config;
            let collides = config.objects.iter().any(|item| item.id == name)
                || config.points.iter().any(|item| item.id == name)
                || config.methods.iter().any(|item| item.id == name)
                || config.enums.iter().any(|item| item.id == name)
                || config.object_types.iter().any(|item| item.id == name)
                || config.variable_types.iter().any(|item| item.id == name)
                || config.struct_types.iter().any(|item| item.id == name)
                || config.event_types.iter().any(|item| item.id == name);
            if collides {
                return Err(format!("节点 ID 重复，不能用作 View ID: {name}"));
            }
        }
        self.view_editor.views.push(ViewConfig {
            id: name.to_owned(),
            namespace: None,
            browse_name: None,
            display_name: name.to_owned(),
            description: None,
            nodes: Vec::new(),
        });
        let index = self.view_editor.views.len() - 1;
        self.view_editor.selected = index;
        self.view_editor.message = None;
        Ok(index)
    }

    /// 删除当前 F2 草稿 View（只改草稿，`s` 保存后才写盘）。
    pub fn delete_selected_view_draft(&mut self) -> Option<String> {
        if self.view_editor.views.is_empty() {
            return None;
        }
        let index = self
            .view_editor
            .selected
            .min(self.view_editor.views.len() - 1);
        let removed = self.view_editor.views.remove(index);
        self.view_editor.selected = index.min(self.view_editor.views.len().saturating_sub(1));
        self.view_editor.message = None;
        Some(removed.id)
    }

    /// 把 F2 节点树当前选中节点加入/移出草稿 View；返回 `(是否新增, 节点配置 ID)`。
    pub fn toggle_selected_node_in_view(&mut self) -> Result<(bool, String), String> {
        let entry = self
            .selected_entry()
            .cloned()
            .ok_or_else(|| "No node selected".to_owned())?;
        if entry.data_type == "Method" {
            return Err("Method nodes cannot be added to a server View".into());
        }
        if entry.data_type == "Group" {
            return Err("Group header cannot be added to a server View".into());
        }
        let id = entry
            .node_id
            .as_string_id()
            .as_deref()
            .map(str::trim)
            .filter(|id| !id.is_empty())
            .map(str::to_owned)
            .ok_or_else(|| {
                "Selected node has no string NodeId usable in a server View".to_owned()
            })?;
        let view = self
            .view_editor
            .views
            .get_mut(self.view_editor.selected)
            .ok_or_else(|| "No view selected; press n to create a view".to_owned())?;
        let added = if let Some(position) = view.nodes.iter().position(|node| node == &id) {
            view.nodes.remove(position);
            false
        } else {
            view.nodes.push(id.clone());
            true
        };
        self.view_editor.message = None;
        Ok((added, id))
    }

    /// 丢弃 F2 草稿改动，重新从磁盘快照加载 View 列表。
    pub fn reload_view_draft(&mut self) {
        self.reset_view_editor_from_snapshot();
    }

    /// 校验并把 F2 草稿写回 `points.toml`；成功返回当前选中的 View ID（若有）。
    pub fn save_view_draft(&mut self) -> Result<Option<String>, String> {
        let Some(snapshot) = &self.points_config else {
            return Err("points.toml 未加载，无法保存 View".into());
        };
        let path = snapshot.path.clone();
        let views = self.view_editor.views.clone();
        let result = comm_points::replace_views(&path, &views).map_err(|error| {
            let message = concise_error(&error);
            self.log(format!("[ViewEdit] 写回失败: {error:#}"));
            message
        })?;
        store_snapshot(self, path, result.config);
        let selected_id = self.draft_view().map(|view| view.id.clone());
        if let Some(id) = &selected_id {
            self.active_view = Some(id.clone());
        } else {
            self.active_view = None;
        }
        self.refresh_server_view_scope();
        let notice = if result.changed {
            format!(
                "已写回 {} 个 View；请重启服务端使 View 生效",
                self.view_editor.views.len()
            )
        } else {
            "View 配置未变化".into()
        };
        self.log(format!("[ViewEdit] {notice}"));
        self.view_editor.message = Some(PageNotice {
            text: notice,
            error: false,
        });
        Ok(selected_id)
    }

    /// 外部改动 `points.toml` 后同步 View 草稿与 F3 范围；必要时标记订阅范围待刷新。
    pub fn on_external_view_config_change(
        &mut self,
        old_views: &[ViewConfig],
        draft_dirty_before: bool,
    ) {
        let views_changed = old_views != self.saved_views();
        if !draft_dirty_before {
            self.reset_view_editor_from_snapshot();
        } else if views_changed {
            self.log(
                "[ViewEdit] points.toml 的 views 已在外部修改；F2 草稿保留未保存改动，按 r 可重新加载",
            );
        }
        if !self.server_monitor || !views_changed {
            return;
        }
        let before_active = self.active_view.clone();
        self.sync_active_server_view();
        self.refresh_server_view_scope();
        self.view_scope_refresh_pending = true;
        if self.server_page == crate::state::ServerPage::ViewData {
            self.rebuild_server_view_tree();
        }
        if before_active != self.active_view {
            self.log(format!(
                "Active server View changed to {}",
                self.active_view.as_deref().unwrap_or("(none)")
            ));
        }
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use crate::input::{Command, handle_key};
    use crate::state::{Entry, ServerPage};
    use comm_opcua::client::NodeRef;
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
    use std::fs;
    use std::path::PathBuf;
    use std::time::{SystemTime, UNIX_EPOCH};

    const BASE: &str = r#"[[objects]]
id = "Process"
browse_name = "Process"
display_name = "Process"

[[points]]
id = "Temperature"
parent = "Process"
browse_name = "Temperature"
display_name = "Temperature"
data_type = "double"
initial_value = 25.0
access = "read_write"

[[points]]
id = "Pressure"
parent = "Process"
browse_name = "Pressure"
display_name = "Pressure"
data_type = "double"
initial_value = 1.2
access = "read_only"
"#;

    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    fn temp_points(name: &str) -> (PathBuf, PathBuf) {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("system clock")
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "opcua-tui-view-{name}-{}-{nanos}",
            std::process::id()
        ));
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("points.toml");
        fs::write(&path, BASE).unwrap();
        (dir, path)
    }

    fn entry(name: &str, id: &str, depth: usize, data_type: &str) -> Entry {
        Entry {
            name: name.into(),
            depth,
            node_id: NodeRef::string(1, id),
            data_type: data_type.into(),
            writable: data_type != "Object",
            metadata: Default::default(),
        }
    }

    fn server_app(path: PathBuf) -> App {
        let mut app = App::new();
        app.server_monitor = true;
        app.attach_points_config(path);
        app.objects_entries = vec![
            entry("Process", "Process", 0, "Object"),
            entry("Process.Temperature", "Temperature", 1, "Double"),
            entry("Process.Pressure", "Pressure", 1, "Double"),
        ];
        app.browse_entries = app.objects_entries.clone();
        app.entries = app.objects_entries.clone();
        app.point_names = [
            (
                NodeRef::string(1, "Temperature"),
                "Process.Temperature".to_owned(),
            ),
            (
                NodeRef::string(1, "Pressure"),
                "Process.Pressure".to_owned(),
            ),
        ]
        .into_iter()
        .collect();
        app.refresh_visible();
        app
    }

    fn type_text(app: &mut App, text: &str) {
        for ch in text.chars() {
            handle_key(app, key(KeyCode::Char(ch)));
        }
    }

    #[test]
    fn f2_groups_nodes_saves_view_and_f3_scopes_tree_and_subscription() {
        let (dir, path) = temp_points("flow");
        let mut app = server_app(path.clone());
        app.set_server_page(ServerPage::Views);
        app.prepare_server_views_page();

        handle_key(&mut app, key(KeyCode::Char('n')));
        type_text(&mut app, "DataAccess");
        handle_key(&mut app, key(KeyCode::Enter));
        assert_eq!(app.view_editor.views.len(), 1);
        assert_eq!(app.draft_view().unwrap().id, "DataAccess");
        assert!(app.views_dirty());

        // 选中 Process 对象加入 View，再选中 Temperature 点位加入 View。
        app.selected = 0;
        handle_key(&mut app, key(KeyCode::Char(' ')));
        app.selected = 1;
        handle_key(&mut app, key(KeyCode::Char(' ')));
        assert_eq!(
            app.draft_view().unwrap().nodes,
            vec!["Process".to_owned(), "Temperature".to_owned()]
        );

        let command = handle_key(&mut app, key(KeyCode::Char('s')));
        assert!(matches!(command, Some(Command::ApplyServerViewScope)));
        assert!(!app.views_dirty());
        assert!(
            app.view_editor
                .message
                .as_ref()
                .is_some_and(|notice| notice.text.contains("请重启服务端")),
            "View 写回应提示需重启服务端生效: {:?}",
            app.view_editor.message
        );
        assert_eq!(app.saved_views().len(), 1);
        assert_eq!(app.saved_views()[0].id, "DataAccess");
        assert_eq!(app.active_view.as_deref(), Some("DataAccess"));
        let saved = fs::read_to_string(&path).unwrap();
        assert!(saved.contains("[[views]]"));
        assert!(saved.contains("id = \"DataAccess\""));
        assert!(saved.contains("nodes = [\"Process\", \"Temperature\"]"));

        // F3 只展示当前 View：Process 子树展开 + 去重，订阅范围只含该 View 下点位。
        handle_key(&mut app, key(KeyCode::F(3)));
        assert_eq!(app.server_page, ServerPage::ViewData);
        let names: Vec<&str> = app
            .entries
            .iter()
            .map(|entry| entry.name.as_str())
            .collect();
        assert_eq!(
            names,
            vec!["Process", "Process.Temperature", "Process.Pressure"]
        );
        assert_eq!(app.entries[0].depth, 0);
        assert_eq!(app.entries[1].depth, 1);
        assert_eq!(app.entries[2].depth, 1);
        assert_eq!(
            app.subscription_filter(),
            Some(vec![
                "Process.Pressure".to_owned(),
                "Process.Temperature".to_owned()
            ])
        );

        // 再建第二个只含 Pressure 的 View，F3 用 [ / ] 切换并重建范围。
        app.set_server_page(ServerPage::Views);
        app.prepare_server_views_page();
        handle_key(&mut app, key(KeyCode::Char('n')));
        type_text(&mut app, "PressureOnly");
        handle_key(&mut app, key(KeyCode::Enter));
        app.selected = 2;
        handle_key(&mut app, key(KeyCode::Char(' ')));
        let command = handle_key(&mut app, key(KeyCode::Char('s')));
        assert!(matches!(command, Some(Command::ApplyServerViewScope)));
        assert_eq!(app.active_view.as_deref(), Some("PressureOnly"));

        handle_key(&mut app, key(KeyCode::F(3)));
        assert_eq!(
            app.entries
                .iter()
                .map(|entry| entry.name.as_str())
                .collect::<Vec<_>>(),
            vec!["Process.Pressure"]
        );
        assert_eq!(
            app.subscription_filter(),
            Some(vec!["Process.Pressure".to_owned()])
        );
        let command = handle_key(&mut app, key(KeyCode::Char('[')));
        assert!(matches!(command, Some(Command::ApplyServerViewScope)));
        assert_eq!(app.active_view.as_deref(), Some("DataAccess"));
        assert_eq!(app.entries.len(), 3);
        let command = handle_key(&mut app, key(KeyCode::Char(']')));
        assert!(matches!(command, Some(Command::ApplyServerViewScope)));
        assert_eq!(app.active_view.as_deref(), Some("PressureOnly"));
        assert_eq!(app.entries.len(), 1);

        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn f2_rejects_empty_view_save_without_writing_config() {
        let (dir, path) = temp_points("invalid");
        let mut app = server_app(path.clone());
        app.set_server_page(ServerPage::Views);
        app.prepare_server_views_page();
        handle_key(&mut app, key(KeyCode::Char('n')));
        type_text(&mut app, "Empty");
        handle_key(&mut app, key(KeyCode::Enter));
        let before = fs::read_to_string(&path).unwrap();
        let command = handle_key(&mut app, key(KeyCode::Char('s')));
        assert!(command.is_none());
        assert_eq!(fs::read_to_string(&path).unwrap(), before);
        assert!(app.views_dirty());
        assert!(
            app.view_editor
                .message
                .as_ref()
                .is_some_and(|notice| notice.error)
        );
        assert!(app.logs.iter().any(|line| line.contains("ViewEdit")));

        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn external_view_change_updates_f3_scope_and_marks_pending() {
        let (dir, path) = temp_points("external");
        let mut app = server_app(path.clone());
        let mut view = ViewConfig {
            id: "V1".into(),
            namespace: None,
            browse_name: None,
            display_name: "V1".into(),
            description: None,
            nodes: vec!["Temperature".into()],
        };
        comm_points::replace_views(&path, std::slice::from_ref(&view)).unwrap();
        app.refresh_points_config_if_changed();
        assert_eq!(app.active_view.as_deref(), Some("V1"));
        assert_eq!(app.saved_views(), std::slice::from_ref(&view));

        view.nodes = vec!["Pressure".into()];
        comm_points::replace_views(&path, std::slice::from_ref(&view)).unwrap();
        app.refresh_points_config_if_changed();
        assert!(app.view_scope_refresh_pending);
        assert_eq!(
            app.subscription_filter(),
            Some(vec!["Process.Pressure".to_owned()])
        );

        let _ = fs::remove_dir_all(dir);
    }
}
