use crate::point_page::{PointPageState, PointsConfigSnapshot};
use crate::process::ProcessSampler;
use crate::subscription_view::SubscriptionPanelState;
use crate::view_editor::ViewEditorState;
use comm_core::{DataFreshness, FreshnessPolicy, PointQuality};
use comm_opcua::client::{
    EventNotification, MethodArgument, MethodValues, NodeRef, ServerMetrics,
    SubscriptionDiagnosticsSnapshot, SubscriptionStatsSnapshot, WriteQueue,
};
use std::{
    collections::{BTreeSet, HashMap, HashSet, VecDeque},
    path::PathBuf,
    sync::{Arc, Mutex},
    time::{Duration, Instant, SystemTime},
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

/// Server TUI：内置 LDS 通过 FindServers 返回的一条服务记录摘要。
/// 只包含通过 RegisterServer 登记的业务 Server，`DiscoveryServer`（LDS 自身）在刷新快照时已过滤。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LdsServiceSummary {
    pub name: String,
    pub application_type: String,
    pub server_uri: String,
    pub discovery_urls: Vec<String>,
}

/// Server TUI：内置 LDS 服务列表快照，由宿主后台任务周期刷新。
#[derive(Clone, Debug, Default)]
pub struct LdsServicesSnapshot {
    pub services: Vec<LdsServiceSummary>,
    /// 最近一次查询失败原因；查询成功后清空。
    pub error: Option<String>,
    /// 是否至少成功查询过一次。
    pub loaded: bool,
}

#[derive(Clone)]
pub struct Entry {
    pub name: String,
    pub depth: usize,
    pub node_id: NodeRef,
    pub data_type: String,
    pub writable: bool,
    /// 由 Browse 读到的点位元数据；缺省表示服务端没有暴露。
    pub metadata: comm_opcua::client::PointMetadata,
}

/// 节点树的浏览根：默认 Objects 文件夹，可切到 Views 文件夹或任意已浏览节点（含 View）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BrowseRoot {
    /// ns=0 的标准节点，如 Root(84)、Objects(85)、Types(86)、Views(87)。
    Standard(u32),
    /// 本连接命名空间里的字符串 NodeId（如 View 节点 `ProcessView`），连接后按 ns 索引解析。
    Local(String),
    /// 已经解析好的 NodeId（选中节点设为根时使用）。
    Node { node_id: NodeRef, label: String },
}

impl BrowseRoot {
    /// 面板标题显示用的名字；未单独命名的标准节点显示为 `i=<id>`。
    #[must_use]
    pub fn label(&self) -> String {
        match self {
            Self::Standard(id) => match id {
                84 => "Root".into(),
                85 => "Objects".into(),
                86 => "Types".into(),
                87 => "Views".into(),
                other => format!("i={other}"),
            },
            Self::Local(name) => name.clone(),
            Self::Node { label, .. } => label.clone(),
        }
    }

    /// 可写回项目文件的浏览根字符串，能被 `parse_browse_root` 还原。
    #[must_use]
    pub fn config_value(&self) -> String {
        match self {
            Self::Standard(84) => "root".into(),
            Self::Standard(85) => "objects".into(),
            Self::Standard(86) => "types".into(),
            Self::Standard(87) => "views".into(),
            Self::Standard(id) => format!("i={id}"),
            Self::Local(name) => format!("s={name}"),
            Self::Node { node_id, .. } => format!("n={node_id}"),
        }
    }

    /// 解析成当前连接可用的 NodeId；`Local` 需要连接后才知道 ns 索引。
    #[must_use]
    pub fn node_id(&self, ns: u16) -> NodeRef {
        match self {
            Self::Standard(id) => NodeRef::numeric(0, *id),
            Self::Local(name) => NodeRef::string(ns, name),
            Self::Node { node_id, .. } => node_id.clone(),
        }
    }
}

/// 解析命令行 `--root` 取值：`objects` / `views` / `types` / `root`、`i=<n>`、`<n>`、`s=<名称>`。
pub fn parse_browse_root(text: &str) -> Result<BrowseRoot, String> {
    let text = text.trim();
    let lower = text.to_ascii_lowercase();
    let standard = match lower.as_str() {
        "root" => Some(84),
        "objects" => Some(85),
        "types" => Some(86),
        "views" => Some(87),
        _ => None,
    };
    if let Some(id) = standard {
        return Ok(BrowseRoot::Standard(id));
    }
    if let Some(id) = lower.strip_prefix("i=") {
        return id
            .parse()
            .map(BrowseRoot::Standard)
            .map_err(|_| format!("无法解析 NodeId 数字: {text}"));
    }
    if let Ok(id) = lower.parse::<u32>() {
        return Ok(BrowseRoot::Standard(id));
    }
    if let Some(name) = text.strip_prefix("s=") {
        if name.is_empty() {
            return Err("--root s= 后缺少 NodeId 名称".into());
        }
        return Ok(BrowseRoot::Local(name.to_owned()));
    }
    if let Some(raw) = text.strip_prefix("n=") {
        let node_id = raw
            .parse::<NodeRef>()
            .map_err(|error| format!("无法解析 NodeId: {raw} ({error})"))?;
        return Ok(BrowseRoot::Node {
            node_id,
            label: raw.to_owned(),
        });
    }
    Err(format!(
        "无法识别 --root 取值: {text}（可用 objects / views / types / root / i=<n> / s=<名称>）"
    ))
}

/// 客户端浏览方式：对象树、服务端 Views、客户端监听视图。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BrowseMode {
    Objects,
    Views,
    Watch,
}

impl BrowseMode {
    pub fn label(self) -> &'static str {
        match self {
            Self::Objects => "Objects",
            Self::Views => "Views",
            Self::Watch => "Watch",
        }
    }
}

/// 底部输入行当前模式：过滤输入、写入值输入、方法参数、手动加设备或新建分组。
#[derive(Clone)]
pub enum InputMode {
    Filter(String),
    Write(String),
    /// 结构字段写入：字段名 + 输入文本（打开时预填当前字段值）。
    StructField {
        field: String,
        text: String,
    },
    /// 方法参数：按方法签名的顺序输入逗号分隔值。
    MethodArgs(String),
    /// 手动添加设备：输入 `host` 或 `host:port`。
    Device(String),
    /// 新建点位分组：输入分组名。
    GroupName(String),
    /// Server TUI F2 新建服务端 View：输入 View 名称。
    ViewName(String),
}

/// 一次等待确认的方法调用；参数已解析成 UA Variant。
#[derive(Clone)]
pub struct PendingCall {
    pub name: String,
    pub object_id: NodeRef,
    pub method_id: NodeRef,
    /// 服务端 `InputArguments` 签名，用于提示和参数解析。
    pub arguments: Vec<MethodArgument>,
    pub values: MethodValues,
}

/// 一次成功应用的订阅范围快照：应用失败时按它回滚，保证界面与订阅一致。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ScopeSnapshot {
    pub subscribe_all: bool,
    /// 用户主动清空监听集合；回滚时也要恢复这个状态。
    pub watch_empty: bool,
    /// 按分组下标记录启用状态；快照之后新建的分组回滚时视为停用。
    pub group_enabled: Vec<bool>,
}

/// 一个会话内点位分组：手动命名 + 勾选点位；不持久化到配置。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PointGroup {
    pub name: String,
    /// 是否参与当前订阅；多个分组取并集。
    pub enabled: bool,
    pub points: BTreeSet<String>,
}

/// 发现面板里的一台设备：按 `group` 分组展示，选中即连。
///
/// 由 Client TUI Workspace 随项目文件保存与恢复（`client_project.toml`）；
/// 单连接模式下仅为会话内数据。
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
    /// LDS 查询（`l`）。
    Lds,
    /// 手动添加（`a`），随项目保存。
    Manual,
}

/// 写入确认：按 `w` 输入后先暂存，用户按 `y` 才真正提交。
#[derive(Clone)]
pub struct PendingWrite {
    pub name: String,
    pub node_id: NodeRef,
    pub value: String,
    /// `Some(字段名)` 表示结构点位按字段写（客户端读-改-写）；`None` 表示整值写。
    pub field: Option<String>,
}

/// Events 面板里的一条 UA 事件及其本地到达时间。
#[derive(Clone, Debug)]
pub struct EventItem {
    pub received_at: Instant,
    pub notification: EventNotification,
}

/// Events 面板的两个页签：UA 事件流与本地运行日志。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EventPaneTab {
    Events,
    Logs,
}

/// Server TUI 的三个主页面（`F1`/`F2`/`F3` 切换）：
/// - `Overview`：首页，连接/运行摘要 + 只读配置摘要 + 实例 + 大幅日志，默认页；
/// - `Views`：组服务端 View 页面，节点树勾选加入/移出 `[[views]]` 并写回 `points.toml`；
/// - `ViewData`：单个服务端 View 的数据页，节点树/实时值/详情与读写方法调用。
///
/// Client TUI 不使用该字段（恒为默认 `Overview`，但 client 布局不读它）。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ServerPage {
    #[default]
    Overview,
    Views,
    ViewData,
}

/// 通用 TUI（客户端调试端）日志缓冲默认容量。
///
/// Server TUI 的日志条数由 `active.toml` 的 `[tui].log_lines` 注入（默认 20），不在这里下调共享默认值。
pub const DEFAULT_LOG_CAPACITY: usize = 120;

/// TUI 事件队列容量：按计划取 1024，超出丢最旧并累计 dropped。
pub const EVENT_QUEUE_CAPACITY: usize = 1024;

/// 一次订阅/读取得到的实时值及其新鲜度元数据。
#[derive(Clone)]
pub struct LiveValue {
    pub value: Option<String>,
    pub quality: PointQuality,
    pub updated_at: Instant,
    /// 服务端数据源时间戳（采集侧写入时刻）；读取/本地更新缺失时为 None。
    pub source_time: Option<SystemTime>,
}

/// 收集节点树里服务端暴露的逐点陈旧阈值；键为订阅点位路径名（缺失时退回树内名字）。
fn collect_point_freshness(
    entries: &[Entry],
    point_names: &HashMap<NodeRef, String>,
    policies: &mut HashMap<String, FreshnessPolicy>,
) {
    for entry in entries {
        let Some(stale_after_ms) = entry.metadata.stale_after_ms else {
            continue;
        };
        let Some(policy) = FreshnessPolicy::from_millis(stale_after_ms) else {
            continue;
        };
        let key = point_names
            .get(&entry.node_id)
            .cloned()
            .unwrap_or_else(|| entry.name.clone());
        policies.insert(key, policy);
    }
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
            source_time: None,
        }
    }

    /// 附加服务端数据源时间戳；链路上没有时间戳时保持 None。
    pub fn with_source_time(mut self, source_time: Option<SystemTime>) -> Self {
        self.source_time = source_time;
        self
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

#[derive(Clone)]
pub struct App {
    pub connected: bool,
    pub status: String,
    /// Client Workspace 的 Server 标签行；单连接 TUI 为空。
    pub tabs_line: Option<String>,
    /// 当前浏览方式；`1/2/3` 切换，Watch 会打开监听视图面板。
    pub browse_mode: BrowseMode,
    /// Server TUI 当前监控的连接 ID；Client TUI 为 None。
    pub server_id: Option<String>,
    /// 服务端当前会话数原始值（含本 TUI 自身连接，显示时扣除自身）；
    /// 非本仓库 Server 或未读到时为 None。
    pub client_sessions: Option<usize>,
    /// 当前连接尝试序号（从 1 开始），用于指标面板显示重连次数。
    pub attempt: u64,
    /// Server TUI：绿色表示存在外部客户端，而不是只有监控连接自身。
    pub server_monitor: bool,
    /// Server TUI 当前主页面（F1 Overview / F2 Views / F3 ViewData）；Client TUI 不读取。
    pub server_page: ServerPage,
    /// Server TUI F2 的 View 草稿状态（Client TUI 不使用）。
    pub view_editor: ViewEditorState,
    /// Server TUI F3 当前查看的服务端 View ID；无 View 配置时为 None。
    pub active_view: Option<String>,
    /// 最近一次成功应用订阅的服务端 View ID，订阅重建失败时用于回滚。
    pub applied_view: Option<String>,
    /// 当前服务端 View 订阅范围内的点位路径名；None 表示全量点位。
    pub view_scope_names: Option<Vec<String>>,
    /// 外部改动 `points.toml` 后待重建订阅范围（runtime 消费）。
    pub view_scope_refresh_pending: bool,
    /// Server TUI 的完整 Objects 节点树快照（按配置 ID 取 View 子树用）。
    pub objects_entries: Vec<Entry>,
    /// Server TUI 首页的只读配置摘要（label, value），由宿主在启动时注入；
    /// 展示 profile/配置路径/点位文件/数据源/安全策略等启动快照，运行期不可编辑。
    pub server_config: Vec<(String, String)>,
    /// 同进程其他 Server 实例的状态汇总，由后台监控任务更新。
    pub peer_servers: Arc<Mutex<Vec<ServerSummary>>>,
    /// Server TUI：配置文件启用内置 LDS 时的查询端点（`opc.tcp://127.0.0.1:<port>`）；
    /// 未启用时为 None，F1 首页不显示 LDS 服务面板，也不启动轮询。
    pub lds_server_endpoint: Option<String>,
    /// Server TUI：内置 LDS 当前登记的服务快照，由宿主后台任务周期刷新。
    pub lds_services: Arc<Mutex<LdsServicesSnapshot>>,
    /// Server TUI：服务端内部指标，外部 Server 或未暴露诊断节点时为 None。
    pub server_metrics: Option<ServerMetrics>,
    /// 订阅运行期统计；未建立订阅时为 None。
    pub subscription: Option<SubscriptionStatsSnapshot>,
    /// 订阅管理诊断快照（T7.1）：纯数据，渲染线程不接触句柄或锁。
    pub subscription_diagnostics: Option<SubscriptionDiagnosticsSnapshot>,
    /// 订阅管理视图状态（T7.2）：过滤、选中键与临时提示。
    pub subscription_panel: SubscriptionPanelState,
    /// 客户端全局陈旧判定策略；由调用方按配置注入，默认 10s。
    /// 服务端通过点位 `StaleAfterMs` 元数据暴露逐点阈值时，以逐点策略优先。
    pub freshness: FreshnessPolicy,
    /// 服务端逐点陈旧策略表（订阅点位路径名 → 策略）；缺失点位回退 `freshness`。
    pub point_freshness: HashMap<String, FreshnessPolicy>,
    pub entries: Vec<Entry>,
    /// Browse 得到的完整节点树；分组视图切换时从这里重建。
    pub browse_entries: Vec<Entry>,
    /// 节点树当前浏览根（`o` 换根、`Backspace` 回退）。
    pub browse_root: BrowseRoot,
    /// 浏览根历史，栈顶是上一个根。
    pub browse_root_history: Vec<BrowseRoot>,
    /// 点位 NodeId → 订阅路径名；换根后树内名字变短，用它把实时值对上号。
    pub point_names: HashMap<NodeRef, String>,
    /// 节点树是否按分组显示（应用分组后自动开启）。
    pub group_view: bool,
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
    /// 连接/会话类错误导致未送达的写入；跨会话保留，重连后补发。
    pub write_queue: WriteQueue,
    /// 队首写入连续被阻塞时只记一次日志，成功或换会话后复位。
    pub write_queue_blocked: bool,
    /// 写入队列磁盘快照路径；None 表示不持久化（如 Server TUI）。
    pub write_queue_path: Option<PathBuf>,
    /// 已记录过写入队列落盘错误，成功后复位，避免每次补发重复刷日志。
    write_queue_persist_failed: bool,
    /// 当前 TUI 进程的 CPU/RSS 采样器与最近值。
    process_sampler: ProcessSampler,
    pub process_cpu: Option<f32>,
    pub process_rss: Option<u64>,
    /// 最近 60 个 CPU 采样，用于顶部一行的迷你曲线。
    pub process_cpu_history: VecDeque<f32>,
    /// 等待 y 确认的方法调用；`c` 后在无输入模式生效。
    pub pending_call: Option<PendingCall>,
    /// 最近一次发现摘要（局域网扫描或 mDNS 浏览）；按 `d`/`m` 触发，结果回填后展示。
    pub discovery_summary: Option<String>,
    /// 面板被用户收起（选定并连接后置位），但设备列表保留，`Tab` 可重新打开。
    pub discovery_dismissed: bool,
    /// 局域网扫描进行中（可与 mDNS 浏览并行）。
    pub scan_running: bool,
    /// mDNS 浏览进行中（可与局域网扫描并行）。
    pub mdns_running: bool,
    /// LDS 查询进行中（可与扫描/mDNS 并行）。
    pub lds_running: bool,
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
    /// 订阅范围：`true` 表示全量点位，`false` 表示只订阅启用的分组。
    pub subscribe_all: bool,
    /// 用户已清空当前 Server 的监听集合；优先级高于 subscribe_all/groups。
    pub watch_empty: bool,
    /// 会话内手工分组。
    pub groups: Vec<PointGroup>,
    /// 分组面板焦点：方向键/Enter 归面板使用。
    pub group_panel: bool,
    /// 分组面板当前行：0 为「All points」，其余对应 `groups[i-1]`。
    pub group_selected: usize,
    /// 正在往哪个分组里勾选点位（`None` 表示未在编辑）。
    pub active_group: Option<usize>,
    /// 批量读取面板是否打开。
    /// 结构点位写入的字段选择面板（模态）；第 0 行是整值 JSON，之后是各字段。
    pub struct_write_panel: bool,
    /// 字段面板选中行：0 = 整值 JSON，1..=N 对应 `struct_write_fields`。
    pub struct_write_selected: usize,
    /// 打开面板时记录的字段名（来自选中节点的结构 schema）。
    pub struct_write_fields: Vec<String>,
    pub batch_panel: bool,
    /// 面板打开时当前视图可读点位的快照。
    pub batch_points: Vec<(String, NodeRef)>,
    /// 已勾选的点位下标（指向 `batch_points`）。
    pub batch_selected: HashSet<usize>,
    /// 面板当前行。
    pub batch_cursor: usize,
    /// 最近一次成功应用的订阅范围；分组应用失败时回滚到这里。
    pub applied_scope: ScopeSnapshot,
    /// 分组范围下实际订阅成功的点位数（服务器缺失的点位不计入）；全量时为 None。
    pub scope_actual: Option<usize>,
    pub logs: Vec<String>,
    /// 日志缓冲最大条数；默认 120，Server TUI 可被 `active.toml` 的 `[tui].log_lines`（默认 20）覆盖。
    pub log_capacity: usize,
    /// 日志面板距最新一行的滚动偏移（0 = 跟随最新）。
    pub log_scroll: usize,
    /// UA 事件队列（新的在后）；超过容量时丢最旧，`events_dropped` 累计。
    pub events: VecDeque<EventItem>,
    pub events_dropped: u64,
    /// 未读事件数：Events 面板未聚焦时累加。
    pub unread_events: usize,
    /// Events 面板是否聚焦（方向键用于选择事件，树导航暂停）。
    pub event_focus: bool,
    /// Events 面板当前页签。
    pub event_tab: EventPaneTab,
    /// 事件列表选中下标，0 为最新一条。
    pub event_selected: usize,
    /// Server TUI 加载的原始 points.toml 快照（结构体未展开）；Client TUI 为 None。
    pub points_config: Option<PointsConfigSnapshot>,
    /// Point page（`i`）覆盖层状态。
    pub point_page: PointPageState,
    pub quit: bool,
}
impl App {
    pub fn new() -> Self {
        Self {
            connected: false,
            status: "Connecting".into(),
            tabs_line: None,
            browse_mode: BrowseMode::Objects,
            server_id: None,
            client_sessions: None,
            attempt: 0,
            server_monitor: false,
            server_page: ServerPage::Overview,
            view_editor: ViewEditorState::default(),
            active_view: None,
            applied_view: None,
            view_scope_names: None,
            view_scope_refresh_pending: false,
            objects_entries: Vec::new(),
            server_config: Vec::new(),
            peer_servers: Arc::new(Mutex::new(Vec::new())),
            lds_server_endpoint: None,
            lds_services: Arc::new(Mutex::new(LdsServicesSnapshot::default())),
            server_metrics: None,
            subscription: None,
            subscription_diagnostics: None,
            subscription_panel: SubscriptionPanelState::default(),
            freshness: FreshnessPolicy::DEFAULT,
            point_freshness: HashMap::new(),
            entries: vec![],
            browse_entries: vec![],
            browse_root: BrowseRoot::Standard(85),
            browse_root_history: Vec::new(),
            point_names: HashMap::new(),
            group_view: false,
            visible: vec![],
            collapsed: HashSet::new(),
            values: HashMap::new(),
            selected: 0,
            input: None,
            filter: None,
            pending_write: None,
            write_queue: WriteQueue::default(),
            write_queue_blocked: false,
            write_queue_path: None,
            write_queue_persist_failed: false,
            process_sampler: ProcessSampler::default(),
            process_cpu: None,
            process_rss: None,
            process_cpu_history: VecDeque::new(),
            pending_call: None,
            discovery_summary: None,
            discovery_dismissed: false,
            scan_running: false,
            mdns_running: false,
            lds_running: false,
            scan_error: None,
            discovery_focus: false,
            discovery_selected: 0,
            devices: Vec::new(),
            switch_endpoint: None,
            subscribe_all: true,
            watch_empty: false,
            groups: Vec::new(),
            group_panel: false,
            group_selected: 0,
            active_group: None,
            struct_write_panel: false,
            struct_write_selected: 0,
            struct_write_fields: Vec::new(),
            batch_panel: false,
            batch_points: Vec::new(),
            batch_selected: HashSet::new(),
            batch_cursor: 0,
            applied_scope: ScopeSnapshot {
                subscribe_all: true,
                watch_empty: false,
                group_enabled: Vec::new(),
            },
            scope_actual: None,
            logs: vec![],
            log_capacity: DEFAULT_LOG_CAPACITY,
            log_scroll: 0,
            events: VecDeque::new(),
            events_dropped: 0,
            unread_events: 0,
            event_focus: false,
            event_tab: EventPaneTab::Events,
            event_selected: 0,
            points_config: None,
            point_page: PointPageState::default(),
            quit: false,
        }
    }
    /// 追加一条 UA 事件；队列满时丢最旧并累计 dropped。
    pub fn push_event(&mut self, notification: EventNotification) {
        if self.events.len() >= EVENT_QUEUE_CAPACITY {
            self.events.pop_front();
            self.events_dropped = self.events_dropped.saturating_add(1);
        }
        self.events.push_back(EventItem {
            received_at: Instant::now(),
            notification,
        });
        if !self.event_focus {
            self.unread_events = self.unread_events.saturating_add(1);
        }
    }

    /// 当前选中的事件（0 为最新）；队列为空时返回 None。
    #[must_use]
    pub fn selected_event(&self) -> Option<&EventItem> {
        self.events.iter().rev().nth(self.event_selected)
    }

    /// 打开/关闭 Events 面板；打开即清除未读，关闭后树导航恢复。
    pub fn toggle_event_focus(&mut self) {
        self.event_focus = !self.event_focus;
        if self.event_focus {
            self.unread_events = 0;
            // Server TUI 默认停在运行日志；e 只聚焦当前页签，Tab 再切到 UA 事件。
            if !self.server_monitor || self.event_tab == EventPaneTab::Events {
                self.event_tab = EventPaneTab::Events;
            }
            self.event_selected = 0;
        }
        // 打开时从最新一行开始看；关闭时也回到最新，保证底部常驻日志面板继续自动跟随。
        self.log_scroll = 0;
    }

    /// 在 Events / Logs 两个页签之间切换。
    pub fn cycle_event_tab(&mut self) {
        self.event_tab = match self.event_tab {
            EventPaneTab::Events => {
                self.log_scroll = 0;
                EventPaneTab::Logs
            }
            EventPaneTab::Logs => EventPaneTab::Events,
        };
    }

    /// 切换 Server TUI 主页面（`F1` Overview / `F2` Views / `F3` ViewData）。
    ///
    /// Overview 复用事件面板的聚焦机制：日志占满主体、方向键直接滚动，因此强制
    /// `event_focus=true` 并停在 Logs 页签；Views/ViewData 恢复树导航（`event_focus=false`）。
    /// 切页同时关闭 Point page 等覆盖层，避免模态状态跨页残留。
    pub fn set_server_page(&mut self, page: ServerPage) {
        self.server_page = page;
        // 切页清空模态/输入态，避免覆盖层或半截输入跨页残留。
        self.point_page = PointPageState::default();
        self.batch_panel = false;
        self.struct_write_panel = false;
        self.group_panel = false;
        self.active_group = None;
        self.discovery_focus = false;
        self.input = None;
        self.pending_write = None;
        self.pending_call = None;
        match page {
            ServerPage::Overview => {
                self.event_focus = true;
                self.event_tab = EventPaneTab::Logs;
                self.unread_events = 0;
                self.event_selected = 0;
                self.log_scroll = 0;
            }
            ServerPage::Views | ServerPage::ViewData => {
                self.event_focus = false;
                // F2/F3 没有日志面板，清掉 F1 留下的滚动偏移，切回首页时从最新开始。
                self.log_scroll = 0;
            }
        }
    }

    /// 清空事件队列与 dropped 计数；只影响界面缓存，不影响服务端。
    pub fn clear_events(&mut self) {
        self.events.clear();
        self.events_dropped = 0;
        self.unread_events = 0;
        self.event_selected = 0;
    }

    /// 设置日志缓冲上限并立即裁剪已有日志；0 按 1 处理。
    pub fn set_log_capacity(&mut self, capacity: usize) {
        self.log_capacity = capacity.max(1);
        let excess = self.logs.len().saturating_sub(self.log_capacity);
        if excess > 0 {
            self.logs.drain(..excess);
        }
        self.clamp_log_scroll();
    }

    /// 从 `write_queue_path` 恢复上次进程未送达的写入队列。
    pub fn load_write_queue(&mut self) {
        let Some(path) = self.write_queue_path.clone() else {
            return;
        };
        match WriteQueue::load_from_path(&path) {
            Ok(queue) => {
                let count = queue.len();
                self.write_queue = queue;
                if count > 0 {
                    self.log(format!(
                        "Restored {count} queued write(s) from {}",
                        path.display()
                    ));
                }
            }
            Err(error) => {
                self.log(format!(
                    "Write queue load failed ({}): {error:#}; starting empty",
                    path.display()
                ));
            }
        }
    }

    /// 队列变更后落盘；未配置路径时不做任何事，连续失败只记一次日志。
    pub fn persist_write_queue(&mut self) {
        let Some(path) = self.write_queue_path.clone() else {
            return;
        };
        match self.write_queue.save_to_path(&path) {
            Ok(()) => {
                self.write_queue_persist_failed = false;
            }
            Err(error) => {
                if !self.write_queue_persist_failed {
                    self.write_queue_persist_failed = true;
                    self.log(format!(
                        "Write queue persist failed ({}): {error:#}",
                        path.display()
                    ));
                }
            }
        }
    }

    pub fn log(&mut self, text: impl Into<String>) {
        let capacity = self.log_capacity.max(1);
        let will_drop = self.logs.len() >= capacity;
        self.logs.push(text.into());
        if will_drop {
            self.logs.remove(0);
        }
        // 向上翻看历史时保持当前视窗内容不随新日志漂移：无论缓冲是否已满（满了会丢最旧），
        // 原有行距末尾的距离都会 +1，所以偏移同步 +1。
        if self.log_scroll > 0 {
            self.log_scroll += 1;
        }
        self.clamp_log_scroll();
    }

    /// 清空日志缓冲并回到最新位置。
    pub fn clear_logs(&mut self) {
        self.logs.clear();
        self.log_scroll = 0;
    }

    fn clamp_log_scroll(&mut self) {
        let max = self.logs.len().saturating_sub(1);
        self.log_scroll = self.log_scroll.min(max);
    }

    /// 向上（更早）滚动日志；`logs` 为空时不动作。
    pub fn scroll_logs_up(&mut self, lines: usize) {
        let max = self.logs.len().saturating_sub(1);
        self.log_scroll = self.log_scroll.saturating_add(lines).min(max);
    }

    /// 向下（更新）滚动日志；到达 0 后恢复跟随最新。
    pub fn scroll_logs_down(&mut self, lines: usize) {
        self.log_scroll = self.log_scroll.saturating_sub(lines);
    }

    /// 跳到最旧的日志。
    pub fn scroll_logs_top(&mut self) {
        self.log_scroll = self.logs.len().saturating_sub(1);
    }

    /// 回到最新日志（恢复自动跟随）。
    pub fn scroll_logs_bottom(&mut self) {
        self.log_scroll = 0;
    }

    /// 当前日志面板可见窗口 `[start, end)`；`rows` 为面板内部行数。
    /// 偏移超过顶部时钳到第一行；日志为空时返回 `(0, 0)`。
    #[must_use]
    pub fn log_window(&self, rows: usize) -> (usize, usize) {
        let total = self.logs.len();
        if total == 0 {
            return (0, 0);
        }
        let rows = rows.max(1);
        let offset = self.log_scroll.min(total.saturating_sub(1));
        // 偏移接近顶部时仍显示满一屏：end 至少为 min(rows, total)。
        let end = total.saturating_sub(offset).max(rows.min(total));
        let start = end.saturating_sub(rows);
        (start, end)
    }

    /// 采样当前进程的 CPU/RSS；保留最近 60 个 CPU 点用于顶部迷你曲线。
    pub fn sample_process(&mut self) {
        let Some(sample) = self.process_sampler.sample() else {
            return;
        };
        self.process_cpu = Some(sample.cpu_percent);
        self.process_rss = Some(sample.rss_bytes);
        if self.process_cpu_history.len() >= 60 {
            self.process_cpu_history.pop_front();
        }
        self.process_cpu_history.push_back(sample.cpu_percent);
    }
    /// 是否有任一发现任务在跑（面板高度/状态行共用）。
    pub fn discovery_running(&self) -> bool {
        self.scan_running || self.mdns_running || self.lds_running
    }

    /// 按节点树中的 `StaleAfterMs` 元数据重建服务端逐点陈旧策略表。
    ///
    /// 连接/重连时调用；没有该属性的点位（如外部 Server）不在表中，展示时回退客户端全局阈值。
    pub fn refresh_point_freshness(&mut self) {
        let mut policies = HashMap::new();
        collect_point_freshness(&self.browse_entries, &self.point_names, &mut policies);
        collect_point_freshness(&self.objects_entries, &self.point_names, &mut policies);
        self.point_freshness = policies;
    }

    /// 把当前节点树里新读到的 `StaleAfterMs` 合并进策略表（换浏览根/新 Browse 后调用，保留已有条目）。
    pub fn merge_point_freshness(&mut self) {
        let mut policies = std::mem::take(&mut self.point_freshness);
        collect_point_freshness(&self.browse_entries, &self.point_names, &mut policies);
        collect_point_freshness(&self.objects_entries, &self.point_names, &mut policies);
        collect_point_freshness(&self.entries, &self.point_names, &mut policies);
        self.point_freshness = policies;
    }

    /// 点位生效的陈旧策略：优先使用服务端逐点阈值，缺失时回退客户端全局阈值。
    #[must_use]
    pub fn freshness_for_point(&self, point_name: &str) -> FreshnessPolicy {
        self.point_freshness
            .get(point_name)
            .copied()
            .unwrap_or(self.freshness)
    }

    /// 节点条目的生效陈旧策略：条目自带服务端 `StaleAfterMs` 元数据时优先，否则回退全局策略。
    #[must_use]
    pub fn freshness_for_entry(&self, entry: &Entry) -> FreshnessPolicy {
        entry
            .metadata
            .stale_after_ms
            .and_then(FreshnessPolicy::from_millis)
            .unwrap_or(self.freshness)
    }

    /// 订阅/展示用的点位路径名。
    ///
    /// 当前树的名字随浏览根变化（`Process.Motor.Speed` 换根后只剩 `Speed`），
    /// 所以优先按 NodeId 反查连接时发现的路径；查不到再退回树内名字。
    #[must_use]
    pub fn point_name<'a>(&'a self, entry: &'a Entry) -> &'a str {
        self.point_names
            .get(&entry.node_id)
            .map_or(entry.name.as_str(), String::as_str)
    }

    /// 换根并记录历史（`o` 把选中节点设为浏览根）。
    pub fn push_browse_root(&mut self, root: BrowseRoot, entries: Vec<Entry>) {
        if self.browse_root != root {
            self.browse_root_history.push(self.browse_root.clone());
        }
        self.replace_browse_root(root, entries);
    }

    /// 直接落位浏览根，不写历史（`Backspace` 回退时用）。
    ///
    /// 换根后就离开了原树的层级和分组，折叠状态与分组视图都要重置；
    /// 订阅不受影响，点位发现仍按 Objects 下的全量树进行。
    pub fn replace_browse_root(&mut self, root: BrowseRoot, entries: Vec<Entry>) {
        self.browse_root = root;
        self.browse_entries = entries.clone();
        self.entries = entries;
        self.group_view = false;
        self.collapsed.clear();
        self.selected = 0;
        self.refresh_visible();
        self.merge_point_freshness();
    }

    /// 按分组重建节点树：每个启用分组变成顶层 `[组名]`，下面只挂组内点位。
    /// 关闭分组视图时恢复 Browse 的全量树。
    pub fn rebuild_view(&mut self) {
        if self.group_view {
            let mut entries = Vec::new();
            for group in self.groups.iter().filter(|group| group.enabled) {
                entries.push(Entry {
                    name: format!("[{}]", group.name),
                    depth: 0,
                    node_id: NodeRef::string(1, &format!("__group__{}", group.name)),
                    data_type: "Group".into(),
                    writable: false,
                    metadata: Default::default(),
                });
                let mut points: Vec<&Entry> = self
                    .browse_entries
                    .iter()
                    .filter(|entry| group.points.contains(&entry.name))
                    .collect();
                points.sort_by(|left, right| left.name.cmp(&right.name));
                for point in points {
                    let mut point = point.clone();
                    point.depth = 1;
                    entries.push(point);
                }
            }
            self.entries = entries;
        } else {
            self.entries = self.browse_entries.clone();
        }
        self.collapsed.clear();
        self.refresh_visible();
    }

    /// 切换浏览方式；Objects/Views 只改浏览根，Watch 打开监听视图面板。
    pub fn set_browse_mode(&mut self, mode: BrowseMode) {
        self.browse_mode = mode;
        match mode {
            BrowseMode::Watch => {
                self.group_panel = true;
                self.active_group = None;
            }
            BrowseMode::Objects | BrowseMode::Views => {
                self.group_panel = false;
                self.group_view = false;
                self.active_group = None;
            }
        }
    }

    /// 订阅范围应用成功后切换节点树：分组范围按组显示，全量范围恢复 Browse 树。
    pub fn show_scope_view(&mut self) {
        // Empty 仍保留完整 Browse 树，只是不订阅任何点位；不能把树也清空。
        self.group_view = !self.subscribe_all && !self.watch_empty;
        self.rebuild_view();
    }

    /// 记录当前范围选择；订阅建立/重建成功后调用。
    pub fn capture_scope(&mut self) {
        self.applied_scope = ScopeSnapshot {
            subscribe_all: self.subscribe_all,
            watch_empty: self.watch_empty,
            group_enabled: self.groups.iter().map(|group| group.enabled).collect(),
        };
    }

    /// 应用失败时回滚到最近一次成功应用的范围；快照后新建的分组视为停用。
    pub fn restore_applied_scope(&mut self) {
        self.subscribe_all = self.applied_scope.subscribe_all;
        self.watch_empty = self.applied_scope.watch_empty;
        for (index, group) in self.groups.iter_mut().enumerate() {
            group.enabled = self
                .applied_scope
                .group_enabled
                .get(index)
                .copied()
                .unwrap_or(false);
        }
    }

    /// 当前订阅范围：Server TUI 按当前服务端 View 收窄；Client TUI 使用 Watch 分组。
    /// `None` 表示全量，`Some` 为订阅点位路径名集合。
    pub fn subscription_filter(&self) -> Option<Vec<String>> {
        if self.server_monitor {
            return self.view_scope_names.clone();
        }
        if self.watch_empty {
            return Some(Vec::new());
        }
        if self.subscribe_all {
            return None;
        }
        let mut points = BTreeSet::new();
        for group in self.groups.iter().filter(|group| group.enabled) {
            points.extend(group.points.iter().cloned());
        }
        Some(points.into_iter().collect())
    }

    /// 头部摘要：`All points`、`Empty (0 pts)` 或 `Watch: 2/3 (5 pts)`。
    pub fn group_summary(&self) -> String {
        if self.watch_empty {
            return "Empty (0 pts)".into();
        }
        if self.subscribe_all {
            return "All points".into();
        }
        let enabled = self.groups.iter().filter(|group| group.enabled).count();
        let configured = self
            .subscription_filter()
            .map(|points| points.len())
            .unwrap_or(0);
        match self.scope_actual {
            // 实际订阅数与配置数不一致时（服务器缺部分点位）两者都显示。
            Some(actual) if actual != configured => format!(
                "Watch: {enabled}/{} ({actual}/{configured} pts)",
                self.groups.len()
            ),
            _ => format!("Watch: {enabled}/{} ({configured} pts)", self.groups.len()),
        }
    }

    /// 新建分组；空名、重名或超过 32 字符返回 `None`。新分组默认启用并成为编辑目标。
    pub fn create_group(&mut self, name: &str) -> Option<usize> {
        let name = name.trim();
        if name.is_empty()
            || name.chars().count() > 32
            || self.groups.iter().any(|group| group.name == name)
        {
            return None;
        }
        self.groups.push(PointGroup {
            name: name.to_owned(),
            enabled: true,
            points: BTreeSet::new(),
        });
        let index = self.groups.len() - 1;
        self.subscribe_all = false;
        self.watch_empty = false;
        self.active_group = Some(index);
        self.group_selected = index + 1;
        Some(index)
    }

    /// 清空当前 Server 的监听集合；保留 Browse 树、连接和命名 Watch View 定义。
    pub fn clear_watch(&mut self) {
        self.subscribe_all = false;
        self.watch_empty = true;
        for group in &mut self.groups {
            group.enabled = false;
        }
        self.active_group = None;
        self.group_panel = false;
        self.group_selected = 0;
        self.group_view = false;
        self.rebuild_view();
    }

    /// 恢复 All points 虚拟视图。
    pub fn restore_all_points(&mut self) {
        self.subscribe_all = true;
        self.watch_empty = false;
        self.active_group = None;
        self.group_panel = false;
        self.group_view = false;
        self.rebuild_view();
    }

    /// 把选中节点加入/移出当前编辑分组；对象节点连同其全部后代点位一起处理。
    /// 返回 `(是否新增, 涉及点位数)`。
    pub fn toggle_group_subtree(&mut self, entry_index: usize) -> Option<(bool, usize)> {
        let index = self.active_group?;
        let depth = self.entries.get(entry_index)?.depth;
        let mut points = Vec::new();
        for entry in self.entries.iter().skip(entry_index) {
            // 自身及更深节点属于该子树；遇到同级/更浅节点即结束。
            if entry.depth < depth {
                break;
            }
            if entry.depth == depth && entry.name != self.entries[entry_index].name {
                break;
            }
            // Method 不是可订阅点位，选择一个对象时不能把方法名当点位加进分组。
            if !matches!(entry.data_type.as_str(), "Object" | "Method") {
                points.push(entry.name.clone());
            }
        }
        if points.is_empty() {
            return None;
        }

        let group = self.groups.get_mut(index)?;
        let all_present = points.iter().all(|point| group.points.contains(point));
        let count = points.len();
        if all_present {
            for point in points {
                group.points.remove(&point);
            }
        } else {
            group.points.extend(points);
        }
        Some((!all_present, count))
    }

    pub fn selected_entry(&self) -> Option<&Entry> {
        self.visible.get(self.selected).map(|&i| &self.entries[i])
    }

    /// 当前视图里可批量读取的点位：排除对象/分组/方法，并按 NodeId 去重。
    ///
    /// 返回的是 `(显示名, NodeId)`，与单点读取写入 `values` 的键保持一致。
    /// 打开批量读取面板；当前视图没有可读点位时返回 `false`，不改变面板状态。
    pub fn open_batch_panel(&mut self) -> bool {
        let points = self.readable_visible();
        if points.is_empty() {
            return false;
        }
        self.batch_points = points;
        self.batch_selected = (0..self.batch_points.len()).collect();
        self.batch_cursor = 0;
        self.batch_panel = true;
        true
    }

    /// 面板勾选结果；按候选顺序返回，避免 HashSet 顺序漂移。
    pub fn batch_picks(&self) -> Vec<(String, NodeRef)> {
        self.batch_points
            .iter()
            .enumerate()
            .filter(|(index, _)| self.batch_selected.contains(index))
            .map(|(_, point)| point.clone())
            .collect()
    }

    pub fn readable_visible(&self) -> Vec<(String, NodeRef)> {
        let mut points: Vec<(String, NodeRef)> = Vec::new();
        for &index in &self.visible {
            let entry = &self.entries[index];
            if matches!(entry.data_type.as_str(), "Object" | "Group" | "Method") {
                continue;
            }
            if points.iter().any(|(_, id)| id == &entry.node_id) {
                continue;
            }
            points.push((entry.name.clone(), entry.node_id.clone()));
        }
        points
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
            if matches!(entry.data_type.as_str(), "Object" | "Group") {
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
            Some(entry) if matches!(entry.data_type.as_str(), "Object" | "Group") => {}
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
                node_id: NodeRef::string(1, name),
                data_type: "Double".into(),
                writable: true,
                metadata: Default::default(),
            })
            .collect();
        app.connected = true;
        app.browse_entries = app.entries.clone();
        app.refresh_visible();
        app
    }

    fn entry(name: &str, depth: usize, data_type: &str) -> Entry {
        Entry {
            name: name.into(),
            depth,
            node_id: NodeRef::string(1, name),
            data_type: data_type.into(),
            writable: true,
            metadata: Default::default(),
        }
    }

    #[test]
    fn readable_visible_skips_containers_methods_and_duplicates() {
        let mut app = App::new();
        app.entries = vec![
            entry("Process", 0, "Object"),
            entry("Process.Temperature", 1, "Double"),
            entry("Process.Reset", 1, "Method"),
            // 同一个节点被重复展开（例如别名）时只读一次。
            entry("Process.Temperature", 1, "Double"),
        ];
        app.browse_entries = app.entries.clone();
        app.refresh_visible();

        let points = app.readable_visible();
        assert_eq!(points.len(), 1);
        assert_eq!(points[0].0, "Process.Temperature");
    }

    fn event(severity: u16) -> EventNotification {
        EventNotification {
            event_id: "event-1".into(),
            event_id_bytes: Vec::new(),
            event_type: "BaseEventType".into(),
            source_name: "Process".into(),
            severity,
            time: None,
            receive_time: None,
            message: "Temperature high".into(),
            extra_fields: Vec::new(),
            raw_fields: Vec::new(),
        }
    }

    #[test]
    fn event_queue_drops_oldest_tracks_unread_and_clears_on_focus() {
        let mut app = App::new();
        for index in 0..=EVENT_QUEUE_CAPACITY {
            app.push_event(event(if index == EVENT_QUEUE_CAPACITY {
                900
            } else {
                600
            }));
        }
        assert_eq!(app.events.len(), EVENT_QUEUE_CAPACITY);
        assert_eq!(app.events_dropped, 1);
        assert_eq!(app.unread_events, EVENT_QUEUE_CAPACITY + 1);
        assert_eq!(
            app.selected_event().map(|item| item.notification.severity),
            Some(900)
        );

        app.toggle_event_focus();
        assert_eq!(app.unread_events, 0);
        assert!(app.event_focus);

        app.clear_events();
        assert!(app.events.is_empty());
        assert_eq!(app.events_dropped, 0);
        assert_eq!(app.event_selected, 0);
    }

    #[test]
    fn server_event_focus_keeps_default_log_tab() {
        let mut app = App::new();
        app.server_monitor = true;
        app.event_tab = EventPaneTab::Logs;
        app.toggle_event_focus();
        assert!(app.event_focus);
        assert_eq!(app.event_tab, EventPaneTab::Logs);

        app.cycle_event_tab();
        assert_eq!(app.event_tab, EventPaneTab::Events);
        app.toggle_event_focus();
        app.toggle_event_focus();
        assert_eq!(app.event_tab, EventPaneTab::Events);
    }

    #[test]
    fn event_storm_keeps_bounded_queue() {
        let mut app = App::new();
        for index in 0..10_000 {
            app.push_event(event(if index % 2 == 0 { 600 } else { 300 }));
        }
        assert_eq!(app.events.len(), EVENT_QUEUE_CAPACITY);
        assert_eq!(app.events_dropped, 10_000 - EVENT_QUEUE_CAPACITY as u64);
        assert_eq!(app.unread_events, 10_000);
    }

    #[test]
    fn live_value_keeps_source_time() {
        let source_time = SystemTime::now();
        let value = LiveValue::new(Some("25.000".into()), PointQuality::Good)
            .with_source_time(Some(source_time));

        assert_eq!(value.source_time, Some(source_time));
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
    fn server_point_stale_threshold_overrides_client_global_policy() {
        let mut app = App::new();
        app.freshness = FreshnessPolicy::from_millis(10_000).unwrap();
        let fast_node = NodeRef::string(2, "fast");
        let fallback_node = NodeRef::string(2, "fallback");
        let mut fast = entry("Fast", 0, "Double");
        fast.node_id = fast_node.clone();
        fast.metadata.stale_after_ms = Some(200);
        let mut fallback = entry("Fallback", 0, "Double");
        fallback.node_id = fallback_node.clone();
        app.entries = vec![fast.clone(), fallback.clone()];
        app.browse_entries = app.entries.clone();
        app.point_names
            .insert(fast_node.clone(), "Plant.Fast".into());
        app.point_names
            .insert(fallback_node.clone(), "Plant.Fallback".into());
        app.refresh_point_freshness();

        let fast_policy = app.freshness_for_entry(&fast);
        assert_eq!(fast_policy.stale_after(), Duration::from_millis(200));
        assert_eq!(app.freshness_for_point("Plant.Fast"), fast_policy);
        assert_eq!(
            app.freshness_for_entry(&fallback),
            app.freshness,
            "服务端未暴露 StaleAfterMs 的点位回退客户端全局策略"
        );
        assert_eq!(
            app.freshness_for_point("Plant.Unknown"),
            app.freshness,
            "未知点位同样回退客户端全局策略"
        );

        let now = Instant::now();
        let mut value = LiveValue::new(Some("1.0".into()), PointQuality::Good);
        value.updated_at = now - Duration::from_millis(500);
        assert!(
            value.is_stale(now, fast_policy),
            "服务端逐点 200ms 阈值应判陈旧"
        );
        assert_eq!(
            value.reported_quality(now, fast_policy),
            PointQuality::Uncertain
        );
        assert_eq!(
            value.reported_quality(now, app.freshness),
            PointQuality::Good,
            "对照组：客户端全局 10s 阈值此时仍应判新鲜"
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
    fn groups_filter_subscription_and_toggle_subtree() {
        let mut app = App::new();
        app.entries = vec![
            entry("Process", 0, "Object"),
            entry("Process.Motor", 1, "Object"),
            entry("Process.Motor.Speed", 2, "Double"),
            entry("Process.Temperature", 1, "Double"),
            entry("Server", 0, "Object"),
        ];
        app.connected = true;
        app.refresh_visible();

        assert!(app.subscription_filter().is_none(), "默认全量");
        let index = app.create_group("drive").expect("新建分组");
        assert!(!app.subscribe_all);
        assert_eq!(app.active_group, Some(index));

        // 选中 Process 对象：整棵子树里的变量一并加入。
        app.toggle_group_subtree(0).expect("子树应有点位");
        assert_eq!(app.groups[index].points.len(), 2);
        assert!(app.groups[index].points.contains("Process.Motor.Speed"));
        assert!(app.groups[index].points.contains("Process.Temperature"));
        assert_eq!(
            app.subscription_filter().unwrap(),
            vec![
                "Process.Motor.Speed".to_owned(),
                "Process.Temperature".to_owned()
            ]
        );

        // 再次切换同一子树 = 全部移出。
        app.toggle_group_subtree(0).expect("撤销子树");
        assert!(app.groups[index].points.is_empty());

        // 重名与空名拒绝。
        assert!(app.create_group("drive").is_none());
        assert!(app.create_group("  ").is_none());
    }

    #[test]
    fn clear_watch_keeps_browse_tree_and_restore_returns_all_points() {
        let mut app = App::new();
        app.browse_entries = vec![
            entry("Process", 0, "Object"),
            entry("Process.Temperature", 1, "Double"),
            entry("Process.Pressure", 1, "Double"),
        ];
        app.entries = app.browse_entries.clone();
        app.refresh_visible();

        // 默认 All points。
        assert!(app.subscription_filter().is_none());
        assert_eq!(app.group_summary(), "All points");

        app.clear_watch();
        assert!(app.watch_empty);
        assert_eq!(app.subscription_filter(), Some(Vec::new()));
        assert_eq!(app.group_summary(), "Empty (0 pts)");
        assert!(!app.group_view, "清空监听不应清空 Browse 树");
        assert_eq!(app.entries.len(), 3, "树仍可继续浏览和选点");

        // 清空监听只停用命名视图，不删除视图定义。
        let drive = app.create_group("drive").unwrap();
        app.clear_watch();
        assert_eq!(app.groups.len(), 1, "清空监听不应删除命名视图定义");
        assert!(!app.groups[drive].enabled);
        app.restore_all_points();

        // 新建命名视图会退出 Empty，回到按组订阅。
        let index = app.create_group("drive2").unwrap();
        assert!(!app.watch_empty);
        assert!(!app.subscribe_all);
        assert_eq!(app.active_group, Some(index));
        app.toggle_group_subtree(0).unwrap();

        // A 恢复 All points。
        app.restore_all_points();
        assert!(!app.watch_empty);
        assert!(app.subscribe_all);
        assert!(app.subscription_filter().is_none());
        assert_eq!(app.group_summary(), "All points");
    }

    #[test]
    fn browse_modes_switch_panel_and_tree_intent() {
        let mut app = App::new();
        assert_eq!(app.browse_mode, BrowseMode::Objects);

        app.set_browse_mode(BrowseMode::Views);
        assert_eq!(app.browse_mode, BrowseMode::Views);
        assert!(!app.group_panel);

        app.set_browse_mode(BrowseMode::Watch);
        assert_eq!(app.browse_mode, BrowseMode::Watch);
        assert!(app.group_panel);

        app.set_browse_mode(BrowseMode::Objects);
        assert!(!app.group_panel);
        assert!(!app.group_view);
    }

    #[test]
    fn grouped_view_only_shows_enabled_groups() {
        let mut app = App::new();
        app.entries = vec![
            entry("Process.Motor.Speed", 0, "Double"),
            entry("Process.Temperature", 0, "Double"),
        ];
        app.browse_entries = app.entries.clone();
        let first = app.create_group("drive").unwrap();
        app.groups[first]
            .points
            .insert("Process.Motor.Speed".into());
        let second = app.create_group("temperature").unwrap();
        app.groups[second]
            .points
            .insert("Process.Temperature".into());
        app.groups[second].enabled = false;

        app.group_view = true;
        app.rebuild_view();
        assert_eq!(app.entries.len(), 2, "停用分组不显示");
        assert_eq!(app.entries[0].name, "[drive]");
        assert_eq!(app.entries[0].data_type, "Group");
        assert_eq!(app.entries[1].name, "Process.Motor.Speed");
        assert_eq!(app.entries[1].depth, 1);

        // 组头是容器，Enter 应能折叠组内点位。
        app.group_view = true;
        app.rebuild_view();
        app.selected = 0;
        assert!(app.toggle_selected_collapse(), "组头应可折叠");
        assert_eq!(app.visible.len(), 1, "折叠后只保留组头");

        app.group_view = false;
        app.rebuild_view();
        assert_eq!(app.entries.len(), 2, "切回全量 Browse 树");
        assert!(app.entries.iter().all(|entry| entry.depth == 0));
    }

    #[test]
    fn group_name_length_is_limited() {
        let mut app = App::new();
        assert!(app.create_group(&"x".repeat(32)).is_some());
        assert!(app.create_group(&"y".repeat(33)).is_none());
    }

    #[test]
    fn failed_apply_restores_last_applied_scope() {
        let mut app = App::new();
        app.create_group("drive").unwrap();
        app.capture_scope(); // 成功应用：drive 启用

        // 用户在面板里改了选择：停用 drive、新建并启用 extra。
        app.groups[0].enabled = false;
        app.create_group("extra").unwrap();
        assert!(app.groups[1].enabled);

        // 订阅重建失败 → 回滚到快照：drive 恢复启用，extra 停用。
        app.restore_applied_scope();
        assert!(!app.subscribe_all);
        assert!(app.groups[0].enabled);
        assert!(!app.groups[1].enabled);
    }

    #[test]
    fn scope_summary_shows_actual_when_points_missing() {
        let mut app = App::new();
        app.create_group("drive").unwrap();
        app.groups[0].points.insert("A".into());
        app.groups[0].points.insert("B".into());
        app.scope_actual = Some(1);
        assert_eq!(app.group_summary(), "Watch: 1/1 (1/2 pts)");
        app.scope_actual = Some(2);
        assert_eq!(app.group_summary(), "Watch: 1/1 (2 pts)");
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

    #[test]
    fn browse_root_parses_cli_forms() {
        assert_eq!(parse_browse_root("objects"), Ok(BrowseRoot::Standard(85)));
        assert_eq!(parse_browse_root(" Views "), Ok(BrowseRoot::Standard(87)));
        assert_eq!(parse_browse_root("i=87"), Ok(BrowseRoot::Standard(87)));
        assert_eq!(parse_browse_root("87"), Ok(BrowseRoot::Standard(87)));
        assert_eq!(
            parse_browse_root("s=ProcessView"),
            Ok(BrowseRoot::Local("ProcessView".into()))
        );
        let node = parse_browse_root("n=ns=1;i=1234").expect("NodeId 根");
        assert_eq!(node.config_value(), "n=ns=1;i=1234");
        assert!(parse_browse_root("s=").is_err());
        assert!(parse_browse_root("not-a-root").is_err());
    }

    #[test]
    fn browse_root_resolves_local_ids_against_namespace() {
        let root = BrowseRoot::Local("ProcessView".into());
        assert_eq!(root.node_id(2), NodeRef::string(2, "ProcessView"));
        assert_eq!(BrowseRoot::Standard(87).node_id(2), NodeRef::numeric(0, 87));
        assert_eq!(BrowseRoot::Standard(85).label(), "Objects");
        assert_eq!(BrowseRoot::Standard(1234).label(), "i=1234");
    }

    #[test]
    fn browse_root_switch_records_history_and_resets_tree_state() {
        let mut app = app_with(&["Process.Temperature"]);
        app.collapsed.insert(0);
        app.group_view = true;
        app.selected = 0;

        let root = BrowseRoot::Node {
            node_id: NodeRef::string(2, "ProcessView"),
            label: "ProcessView".into(),
        };
        app.push_browse_root(root.clone(), Vec::new());

        assert_eq!(app.browse_root, root);
        assert_eq!(app.browse_root_history, vec![BrowseRoot::Standard(85)]);
        assert!(!app.group_view);
        assert!(app.collapsed.is_empty());
        assert!(app.entries.is_empty());

        // 回退：历史弹出，根落位，不再重复记录。
        let previous = app.browse_root_history.pop().unwrap();
        app.replace_browse_root(previous, Vec::new());
        assert_eq!(app.browse_root, BrowseRoot::Standard(85));
        assert!(app.browse_root_history.is_empty());
    }

    #[test]
    fn logs_default_capacity_and_set_capacity_truncates() {
        let mut app = App::new();
        assert_eq!(app.log_capacity, DEFAULT_LOG_CAPACITY);
        for i in 0..125 {
            app.log(format!("line-{i}"));
        }
        assert_eq!(app.logs.len(), DEFAULT_LOG_CAPACITY);
        assert_eq!(app.logs.first().unwrap(), "line-5");
        assert_eq!(app.logs.last().unwrap(), "line-124");

        // Server TUI 从 active.toml 注入 20 条上限；缩容时同步裁剪最旧日志。
        app.set_log_capacity(20);
        assert_eq!(app.logs.len(), 20);
        assert_eq!(app.logs.first().unwrap(), "line-105");
        assert_eq!(app.logs.last().unwrap(), "line-124");

        // 0 按 1 处理，避免缓冲清空或除零式死循环。
        app.set_log_capacity(0);
        assert_eq!(app.log_capacity, 1);
        assert_eq!(app.logs, vec!["line-124".to_owned()]);
    }

    #[test]
    fn log_scroll_window_and_anchor() {
        let mut app = App::new();
        app.set_log_capacity(20);
        for i in 0..20 {
            app.log(format!("line-{i}"));
        }
        // 无滚动时显示最新 6 行。
        assert_eq!(app.log_window(6), (14, 20));

        app.scroll_logs_up(1);
        assert_eq!(app.log_scroll, 1);
        assert_eq!(app.log_window(6), (13, 19));

        // 向上翻看时新日志到达：缓冲已满 → 丢掉最旧 line-0，偏移 +1 让视窗停在原内容
        // line-13..line-18（此时位于 logs[12..18]）。
        app.log("line-20");
        assert_eq!(app.logs.first().unwrap(), "line-1");
        assert_eq!(app.log_scroll, 2);
        assert_eq!(app.log_window(6), (12, 18));
        assert_eq!(app.logs[12], "line-13");
        assert_eq!(app.logs[17], "line-18");

        // 跳到最旧与回到最新。
        app.scroll_logs_top();
        assert_eq!(app.log_window(6), (0, 6));
        app.scroll_logs_bottom();
        assert_eq!(app.log_window(6), (14, 20));
        assert_eq!(app.logs[19], "line-20");
    }

    #[test]
    fn log_scroll_anchor_adjusts_while_buffer_not_full() {
        let mut app = App::new();
        for i in 0..10 {
            app.log(format!("line-{i}"));
        }
        app.scroll_logs_up(2);
        let before = app.log_window(4);
        app.log("line-10");
        assert_eq!(app.log_scroll, 3);
        assert_eq!(app.log_window(4), before);

        // 关闭/重新打开面板与清空后都回到跟随最新。
        app.toggle_event_focus();
        app.toggle_event_focus();
        assert_eq!(app.log_scroll, 0);
        app.scroll_logs_top();
        app.clear_logs();
        assert!(app.logs.is_empty());
        assert_eq!(app.log_scroll, 0);
        assert_eq!(app.log_window(4), (0, 0));
    }

    #[test]
    fn closing_log_focus_resets_scroll_and_follows_new_logs() {
        let mut app = App::new();
        app.set_log_capacity(20);
        for i in 0..20 {
            app.log(format!("line-{i}"));
        }

        app.toggle_event_focus();
        app.scroll_logs_up(5);
        assert_eq!(app.log_scroll, 5);

        // 关闭聚焦后底部常驻日志面板必须回到最新，并继续跟随新日志。
        app.toggle_event_focus();
        assert_eq!(app.log_scroll, 0);
        app.log("line-20");
        let (_, end) = app.log_window(4);
        assert_eq!(end, app.logs.len());
        assert_eq!(app.logs[end - 1], "line-20");
    }

    #[test]
    fn point_name_falls_back_to_node_id_mapping_after_reroot() {
        let mut app = app_with(&["Process.Motor.Speed"]);
        let node_id = app.entries[0].node_id.clone();
        app.point_names
            .insert(node_id, "Process.Motor.Speed".into());

        // 换根后树内只剩短名，实时值仍要按 NodeId 对上原路径。
        app.entries[0].name = "Speed".into();
        assert_eq!(app.point_name(&app.entries[0]), "Process.Motor.Speed");

        // 没有 NodeId 映射的节点（对象、视图等）退回树内名字。
        app.entries.push(Entry {
            name: "Motor".into(),
            depth: 0,
            node_id: NodeRef::string(1, "Motor"),
            data_type: "Object".into(),
            writable: false,
            metadata: Default::default(),
        });
        assert_eq!(app.point_name(&app.entries[1]), "Motor");
    }
    #[test]
    fn app_loads_and_persists_write_queue_snapshot() {
        let dir = std::env::temp_dir().join(format!(
            "opcua-client-write-queue-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let path = dir.join("write_queue_test.json");
        let entry = r#"{
            "label": "Process.Temperature = 42",
            "server": {"endpoint": "opc.tcp://127.0.0.1:4840", "application_uri": "urn:server:a", "server_certificate": null},
            "target": {"namespace_uri": "urn:opcua-lab:test", "identifier_type": "numeric", "identifier": "1001", "point_path": "Process.Temperature"},
            "reason": "连接中断",
            "created_at_unix_ms": 1700000000000,
            "state": "pending",
            "replay_policy": "idempotent",
            "cached_node_id": "ns=2;i=1001",
            "value": {"type": "double", "value": 42.0}
        }"#;
        let queue =
            WriteQueue::from_json(&format!(r#"{{"version":1,"items":[{entry}]}}"#)).unwrap();
        queue.save_to_path(&path).unwrap();

        let mut app = App::new();
        app.write_queue_path = Some(path.clone());
        app.load_write_queue();
        assert_eq!(app.write_queue.len(), 1);
        assert!(
            app.logs
                .iter()
                .any(|line| line.contains("Restored 1 queued write"))
        );

        // 清空并落盘后重启恢复为空队列。
        app.write_queue.clear();
        app.persist_write_queue();
        let mut restored = App::new();
        restored.write_queue_path = Some(path.clone());
        restored.load_write_queue();
        assert!(restored.write_queue.is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
