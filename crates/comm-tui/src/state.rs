use comm_core::PointQuality;
use open62541::ua;
use std::{
    collections::HashMap,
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

/// 一次订阅/读取得到的实时值及其新鲜度元数据。
#[derive(Clone)]
pub struct LiveValue {
    pub value: Option<String>,
    pub quality: PointQuality,
    pub updated_at: Instant,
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
    /// 同进程其他 Server 实例的状态汇总，由后台监控任务更新。
    pub peer_servers: Arc<Mutex<Vec<ServerSummary>>>,
    pub entries: Vec<Entry>,
    pub values: HashMap<String, LiveValue>,
    pub selected: usize,
    pub input: Option<String>,
    pub logs: Vec<String>,
    pub quit: bool,
}
impl App {
    pub fn new() -> Self {
        Self {
            connected: false,
            status: "Connecting".into(),
            client_sessions: None,
            peer_servers: Arc::new(Mutex::new(Vec::new())),
            entries: vec![],
            values: HashMap::new(),
            selected: 0,
            input: None,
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
        self.entries.get(self.selected)
    }
}

impl Default for App {
    fn default() -> Self {
        Self::new()
    }
}
