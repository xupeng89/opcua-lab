use comm_core::{DataFreshness, FreshnessPolicy, PointQuality};
use comm_opcua::client_api::SubscriptionSnapshot;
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
    /// 由 Browse 读到的点位元数据；缺省表示服务端没有暴露。
    pub metadata: comm_opcua::client_api::PointMetadata,
}

/// 底部输入行当前模式：过滤输入、写入值输入或手动加设备。
pub enum InputMode {
    Filter(String),
    Write(String),
    /// 手动添加设备：输入 `host` 或 `host:port`。
    Device(String),
}

/// 发现面板里的一台设备：按 `group` 分组展示，选中即连。
///
/// 会话内数据：退出 TUI 即丢，不写回 `config/client.toml`。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Device {
    /// 分组名：扫描/mDNS 结果按安全策略归类，手动添加固定为「手动」。
    pub group: String,
    pub endpoint: String,
    /// 一行摘要：端点清单/握手耗时，或「手动添加」。
    pub detail: String,
    /// 来源：刷新某一来源时只替换同源条目，避免互相清掉。
    pub source: DeviceSource,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DeviceSource {
    /// 局域网探测（`d`）。
    Scan,
    /// mDNS 浏览（`m`）。
    Mdns,
    /// 会话内手动添加（`a`）。
    Manual,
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
///
/// 判据本身在 [`comm_core::FreshnessPolicy`]，这里只保留一个默认值供界面侧使用。
pub const STALE_AFTER: Duration = Duration::from_secs(10);

impl LiveValue {
    pub fn new(value: Option<String>, quality: PointQuality) -> Self {
        Self {
            value,
            quality,
            updated_at: Instant::now(),
        }
    }

    /// 按新鲜度策略判定；陈旧值对外应按 Uncertain 展示。
    pub fn freshness(&self, now: Instant, policy: FreshnessPolicy) -> DataFreshness {
        policy.classify_elapsed(now.duration_since(self.updated_at))
    }

    /// 对外展示的质量：断线值时由调用方直接写入 Bad，这里只做陈旧降级。
    pub fn reported_quality(&self, now: Instant, policy: FreshnessPolicy) -> PointQuality {
        self.freshness(now, policy).degrade(self.quality)
    }

    pub fn is_stale(&self, now: Instant, policy: FreshnessPolicy) -> bool {
        self.freshness(now, policy).is_stale()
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
    /// 订阅运行期统计；未建立订阅时为 None。
    pub subscription: Option<SubscriptionSnapshot>,
    /// 陈旧判定策略；由调用方按配置注入，默认 10s。
    pub freshness: FreshnessPolicy,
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
    /// 最近一次发现摘要（局域网扫描或 mDNS 浏览）；按 `d`/`m` 触发，结果回填后展示。
    pub discovery_summary: Option<String>,
    /// 面板被用户收起（选定并连接后置位），但设备列表保留，`Tab` 可重新打开。
    pub discovery_dismissed: bool,
    /// 局域网扫描进行中（可与 mDNS 浏览并行）。
    pub scan_running: bool,
    /// mDNS 浏览进行中（可与局域网扫描并行）。
    pub mdns_running: bool,
    /// 上次扫描的失败原因；成功或重新触发时清空。
    pub scan_error: Option<String>,
    /// 发现列表焦点：扫描出结果后自动进入，方向键选、Enter 切换、Esc 回节点树。
    pub discovery_focus: bool,
    /// 发现列表里的当前选项下标（指向 `devices`，不含分组标题行）。
    pub discovery_selected: usize,
    /// 会话内设备清单：扫描结果 + 手动添加，按 `group` 分组展示。
    pub devices: Vec<Device>,
    /// 待切换的端点：由按键置位，重连循环在下一轮连接时取用。
    pub switch_endpoint: Option<String>,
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
            subscription: None,
            freshness: FreshnessPolicy::DEFAULT,
            entries: vec![],
            visible: vec![],
            collapsed: HashSet::new(),
            values: HashMap::new(),
            selected: 0,
            input: None,
            filter: None,
            pending_write: None,
            discovery_summary: None,
            discovery_dismissed: false,
            scan_running: false,
            mdns_running: false,
            scan_error: None,
            discovery_focus: false,
            discovery_selected: 0,
            devices: Vec::new(),
            switch_endpoint: None,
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
    /// 是否有任一发现任务在跑（面板高度/状态行共用）。
    pub fn discovery_running(&self) -> bool {
        self.scan_running || self.mdns_running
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

    /// 链路不可用（断线、订阅结束、心跳连续失败）时，把相关点位统一降级。
    ///
    /// 值置空但保留 `updated_at`：界面能同时看出"多久没有新值"和"为什么没有"。
    pub fn mark_unavailable(&mut self, point_ids: &[String], quality: PointQuality) {
        for id in point_ids {
            match self.values.get_mut(id) {
                Some(value) => {
                    value.value = None;
                    value.quality = quality;
                }
                None => {
                    self.values
                        .insert(id.clone(), LiveValue::new(None, quality));
                }
            }
        }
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
                metadata: Default::default(),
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
            metadata: Default::default(),
        }
    }

    #[test]
    fn stale_policy_degrades_quality_and_disconnect_marks_bad() {
        let policy = FreshnessPolicy::DEFAULT;
        let now = Instant::now();
        let mut value = LiveValue::new(Some("25.000".into()), PointQuality::Good);
        assert_eq!(value.reported_quality(now, policy), PointQuality::Good);

        value.updated_at = now - STALE_AFTER - Duration::from_secs(1);
        assert!(value.is_stale(now, policy));
        assert_eq!(
            value.reported_quality(now, policy),
            PointQuality::Uncertain,
            "陈旧 Good 值对外必须降为 Uncertain"
        );

        // 断线降级独立于新鲜度：质量直接置 Bad，值清空。
        let mut app = App::new();
        app.values.insert(
            "Temperature".into(),
            LiveValue::new(Some("25.000".into()), PointQuality::Good),
        );
        app.mark_unavailable(
            &["Temperature".into(), "Pressure".into()],
            PointQuality::Bad,
        );

        let temperature = app.values.get("Temperature").unwrap();
        assert_eq!(temperature.quality, PointQuality::Bad);
        assert!(temperature.value.is_none());
        assert_eq!(
            app.values.get("Pressure").unwrap().quality,
            PointQuality::Bad,
            "尚未收到过值的点位也要建立 Bad 记录"
        );
        assert_eq!(
            temperature.reported_quality(now, policy),
            PointQuality::Bad,
            "陈旧判定不能把断线 Bad 改回 Uncertain"
        );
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
