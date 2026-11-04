use comm_core::PointQuality;
use open62541::ua;
use std::{
    collections::{HashMap, HashSet},
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

/// Server TUI 中其他 Server 实例的汇总状态；Client TUI 保持为空。
#[derive(Clone, Debug)]
pub struct ServerSummary {
    pub id: String,
    pub endpoint: String,
    pub connected: bool,
    pub sessions: Option<usize>,
    pub status: String,
}

#[derive(Clone)]
pub struct Entry {
    pub name: String,
    pub depth: usize,
    pub node_id: ua::NodeId,
    pub data_type: String,
    pub writable: bool,
}

/// 底部输入行当前模式：过滤输入或写入值输入。
pub enum InputMode {
    Filter(String),
    Write(String),
}

/// 写入确认：按 `w` 输入后先暂存，用户按 `y` 才真正提交。
pub struct PendingWrite {
    pub name: String,
    pub node_id: ua::NodeId,
    pub value: String,
}

/// 一次订阅/读取得到的实时值及其新鲜度元数据。
#[derive(Clone)]
pub struct LiveValue {
    pub value: Option<String>,
    pub quality: PointQuality,
    pub updated_at: Instant,
}

/// 服务端通过诊断对象暴露的内部指标；外部 Server 未暴露时为 None。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ServerMetrics {
    pub uptime_seconds: u64,
    pub points: u64,
    pub simulation_updates: u64,
    pub external_writes: u64,
    pub write_rejects: u64,
}

/// 超过该时长没有新数据即视为 Stale（订阅周期 1s、心跳 6–8s 判断线，10s 覆盖两者）。
pub const STALE_AFTER: Duration = Duration::from_secs(10);

impl LiveValue {
    pub fn new(value: Option<String>, quality: PointQuality) -> Self {
        Self {
            value,
            quality,
            updated_at: Instant::now(),
        }
    }

    pub fn is_stale(&self, now: Instant) -> bool {
        now.duration_since(self.updated_at) > STALE_AFTER
    }
}

pub struct App {
    pub connected: bool,
    pub status: String,
    /// 服务端当前会话数原始值（含本 TUI 自身连接，显示时扣除自身）；
    /// 非本仓库 Server 或未读到时为 None。
    pub client_sessions: Option<usize>,
    /// 当前连接尝试序号（从 1 开始），用于指标面板显示重连次数。
    pub attempt: u64,
    /// Server TUI：绿色表示存在外部客户端，而不是只有监控连接自身。
    pub server_monitor: bool,
    /// 同进程其他 Server 实例的状态汇总，由后台监控任务更新。
    pub peer_servers: Arc<Mutex<Vec<ServerSummary>>>,
    /// Server TUI：服务端内部指标，外部 Server 或未暴露诊断节点时为 None。
    pub server_metrics: Option<ServerMetrics>,
    pub entries: Vec<Entry>,
    /// 当前过滤条件下可见 entry 的下标；`selected` 指向这个数组。
    pub visible: Vec<usize>,
    /// 被折叠的对象节点下标；只在不使用过滤时生效。
    pub collapsed: HashSet<usize>,
    pub values: HashMap<String, LiveValue>,
    pub selected: usize,
    pub input: Option<InputMode>,
    /// 已确认的过滤条件；输入过程中以 `InputMode::Filter` 的文本为准。
    pub filter: Option<String>,
    pub pending_write: Option<PendingWrite>,
    pub logs: Vec<String>,
    pub quit: bool,
}
impl App {
    pub fn new() -> Self {
        Self {
            connected: false,
            status: "Connecting".into(),
            client_sessions: None,
            attempt: 0,
            server_monitor: false,
            peer_servers: Arc::new(Mutex::new(Vec::new())),
            server_metrics: None,
            entries: vec![],
            visible: vec![],
            collapsed: HashSet::new(),
            values: HashMap::new(),
            selected: 0,
            input: None,
            filter: None,
            pending_write: None,
            logs: vec![],
            quit: false,
        }
    }
    pub fn log(&mut self, text: impl Into<String>) {
        self.logs.push(text.into());
        if self.logs.len() > 120 {
            self.logs.remove(0);
        }
    }
    pub fn selected_entry(&self) -> Option<&Entry> {
        self.visible.get(self.selected).map(|&i| &self.entries[i])
    }

    /// 当前生效的过滤文本：输入中的过滤优先于已确认条件。
    pub fn filter_text(&self) -> Option<&str> {
        match &self.input {
            Some(InputMode::Filter(text)) => (!text.is_empty()).then_some(text.as_str()),
            _ => self.filter.as_deref(),
        }
    }

    /// 重新计算可见列表并把选中项重置到第一条匹配（无匹配时回到顶部）。
    pub fn refresh_visible(&mut self) {
        self.visible = self.compute_visible();
        self.selected = 0;
    }

    /// 过滤生效时忽略折叠，保证搜索结果完整；否则按层级隐藏折叠对象的后代。
    fn compute_visible(&self) -> Vec<usize> {
        if let Some(query) = self.filter_text().map(str::to_lowercase) {
            return self
                .entries
                .iter()
                .enumerate()
                .filter(|(_, entry)| entry.name.to_lowercase().contains(&query))
                .map(|(i, _)| i)
                .collect();
        }

        let mut visible = Vec::with_capacity(self.entries.len());
        let mut ancestors: Vec<(usize, bool)> = Vec::new();
        for (i, entry) in self.entries.iter().enumerate() {
            while ancestors
                .last()
                .is_some_and(|(depth, _)| *depth >= entry.depth)
            {
                ancestors.pop();
            }
            let hidden = ancestors.iter().any(|(_, collapsed)| *collapsed);
            if !hidden {
                visible.push(i);
            }
            if entry.data_type == "Object" {
                ancestors.push((entry.depth, self.collapsed.contains(&i)));
            }
        }
        visible
    }

    /// 折叠/展开当前选中的对象节点；选中项保持在该对象上。
    pub fn toggle_selected_collapse(&mut self) -> bool {
        let Some(focus) = self.visible.get(self.selected).copied() else {
            return false;
        };
        match self.entries.get(focus) {
            Some(entry) if entry.data_type == "Object" => {}
            _ => return false,
        }

        if !self.collapsed.remove(&focus) {
            self.collapsed.insert(focus);
        }
        self.visible = self.compute_visible();
        self.selected = self.visible.iter().position(|&i| i == focus).unwrap_or(0);
        true
    }
}

impl Default for App {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn app_with(names: &[&str]) -> App {
        let mut app = App::new();
        app.entries = names
            .iter()
            .map(|name| Entry {
                name: (*name).into(),
                depth: 0,
                node_id: ua::NodeId::string(1, name),
                data_type: "Double".into(),
                writable: true,
            })
            .collect();
        app.connected = true;
        app.refresh_visible();
        app
    }

    fn entry(name: &str, depth: usize, data_type: &str) -> Entry {
        Entry {
            name: name.into(),
            depth,
            node_id: ua::NodeId::string(1, name),
            data_type: data_type.into(),
            writable: true,
        }
    }

    #[test]
    fn collapse_hides_descendants_and_filter_ignores_collapse() {
        let mut app = App::new();
        app.entries = vec![
            entry("Process", 0, "Object"),
            entry("Temperature", 1, "Double"),
            entry("Line1", 1, "Object"),
            entry("Line1.Temperature", 2, "Double"),
            entry("Top", 0, "Double"),
        ];
        app.connected = true;
        app.refresh_visible();
        assert_eq!(app.visible, vec![0, 1, 2, 3, 4]);

        app.selected = 0;
        assert!(app.toggle_selected_collapse());
        assert_eq!(app.visible, vec![0, 4]);
        assert_eq!(
            app.selected_entry().map(|entry| entry.name.as_str()),
            Some("Process")
        );

        app.input = Some(InputMode::Filter("temperature".into()));
        app.refresh_visible();
        assert_eq!(app.visible, vec![1, 3]);

        app.input = None;
        app.filter = None;
        app.refresh_visible();
        assert_eq!(app.visible, vec![0, 4]);

        assert!(app.toggle_selected_collapse());
        assert_eq!(app.visible, vec![0, 1, 2, 3, 4]);

        app.selected = 1;
        assert!(!app.toggle_selected_collapse());
    }

    #[test]
    fn filter_is_case_insensitive_and_resets_selection() {
        let mut app = app_with(&["Process.Temperature", "Process.Pressure", "Server.Status"]);
        app.input = Some(InputMode::Filter("process.temp".into()));
        app.refresh_visible();

        assert_eq!(app.visible, vec![0]);
        assert_eq!(app.selected, 0);
        assert_eq!(
            app.selected_entry().map(|entry| entry.name.as_str()),
            Some("Process.Temperature")
        );

        app.input = None;
        app.filter = None;
        app.refresh_visible();
        assert_eq!(app.visible.len(), 3);
    }
}
