//! 服务端诊断指标的统一读取口径。
//!
//! 本仓库 Server 在 `ServerDiagnostics` 对象下暴露固定 NodeId 的指标节点；
//! 这里一次批量读取并解析成 [`ServerMetrics`]，TUI、脚本与后续诊断接口共用同一份
//! 字段定义，避免各自解析、口径漂移。外部 Server 缺少任一节点时返回 `None`。

use super::handle::ClientHandle;
use super::read::read_values;
use crate::{
    EVENT_TRIGGERS_NODE_ID, EXTERNAL_WRITES_NODE_ID, METHOD_CALLS_NODE_ID, METHOD_REJECTS_NODE_ID,
    POINT_COUNT_NODE_ID, SIMULATION_UPDATES_NODE_ID, UPTIME_NODE_ID, WRITE_REJECTS_NODE_ID,
};
use opcua::types::{NodeId, UAString};
use serde::Serialize;
use std::{
    sync::OnceLock,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

/// 服务端诊断指标快照。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ServerMetrics {
    pub uptime_seconds: u64,
    pub points: u64,
    pub simulation_updates: u64,
    pub external_writes: u64,
    pub write_rejects: u64,
    pub method_calls: u64,
    pub method_rejects: u64,
    pub event_triggers: u64,
}

/// 读取本仓库 Server 暴露的诊断指标；任一节点缺失或类型不可解析返回 `None`。
pub async fn read_server_metrics(
    client: &ClientHandle,
    ns: u16,
    timeout_duration: Duration,
) -> Option<ServerMetrics> {
    let nodes = [
        UPTIME_NODE_ID,
        POINT_COUNT_NODE_ID,
        SIMULATION_UPDATES_NODE_ID,
        EXTERNAL_WRITES_NODE_ID,
        WRITE_REJECTS_NODE_ID,
        METHOD_CALLS_NODE_ID,
        METHOD_REJECTS_NODE_ID,
        EVENT_TRIGGERS_NODE_ID,
    ]
    .map(|id| NodeId::new(ns, UAString::from(id)));
    let values = tokio::time::timeout(timeout_duration, read_values(client, &nodes))
        .await
        .ok()?
        .ok()?
        .iter()
        .map(|item| item.value.as_deref()?.parse().ok())
        .collect::<Option<Vec<u64>>>()?;
    let [
        uptime_seconds,
        points,
        simulation_updates,
        external_writes,
        write_rejects,
        method_calls,
        method_rejects,
        event_triggers,
    ] = <[u64; 8]>::try_from(values).ok()?;

    Some(ServerMetrics {
        uptime_seconds,
        points,
        simulation_updates,
        external_writes,
        write_rejects,
        method_calls,
        method_rejects,
        event_triggers,
    })
}

/// 订阅诊断快照（T7.1）。
///
/// 渲染线程只消费这份纯数据：全部为拥有所有权的字段，可跨线程传递，
/// 不包含协议库内部句柄或锁守卫。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SubscriptionDiagnosticsSnapshot {
    /// 会话/连接世代号；切换 Endpoint 或重连重建后递增，用于丢弃过期快照。
    pub session_generation: u64,
    /// 当前快照对应的 Server 身份摘要（复用 T1.1 的 endpoint / ApplicationUri）。
    pub server_endpoint: String,
    pub server_application_uri: Option<String>,
    /// 快照采集时间（单调时钟用于 UI 相对耗时，墙钟可选用于展示/导出）。
    pub captured_at_mono_ms: u64,
    pub captured_at_wall_rfc3339: Option<String>,
    /// 会话级能力声明（决定 TUI 按钮是否可点击及禁用原因）。
    pub capabilities: SubscriptionCapabilities,
    /// 聚合统计（与现有订阅统计对齐，便于顶部摘要栏）。
    pub totals: SubscriptionTotals,
    /// 会话级订阅/监控项错误（如创建订阅失败、未清理残留告警）。
    pub session_errors: Vec<DiagnosticError>,
    /// 当前 Session 下的 Subscription 列表。
    pub subscriptions: Vec<SubscriptionSnapshot>,
}

/// 会话级能力声明：UI 据此禁用不可操作的动作，不猜测、不放假按钮。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize)]
pub struct SubscriptionCapabilities {
    /// 是否支持读取 Lifetime / KeepAlive 协商值。
    pub exposes_timing_params: bool,
    /// 是否支持单个 MonitoredItem 暂停/恢复（如通过 SetMonitoringMode）。
    pub supports_set_monitoring_mode: bool,
    /// 是否支持移除单个 MonitoredItem。
    pub supports_delete_monitored_items: bool,
}

impl SubscriptionCapabilities {
    /// 当前 async-opcua 适配层实际具备的全部能力。
    pub const FULL: Self = Self {
        exposes_timing_params: true,
        supports_set_monitoring_mode: true,
        supports_delete_monitored_items: true,
    };
}

/// 订阅与监控项聚合统计。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize)]
pub struct SubscriptionTotals {
    pub subscription_count: usize,
    pub monitored_item_count: usize,
    pub active_item_count: usize,
    pub paused_item_count: usize,
    pub faulted_item_count: usize,
    pub total_notifications: u64,
}

/// 单个 Subscription 的快照。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SubscriptionSnapshot {
    /// OPC UA 服务端分配的 SubscriptionId（未就绪时可用本地占位 ID + pending 标记）。
    pub subscription_id: u32,
    pub publishing_interval_ms: u64,
    /// 底层 API 无法取得时为 None，TUI 显示 `-` 或 `N/A`。
    pub lifetime_count: Option<u32>,
    pub max_keep_alive_count: Option<u32>,
    pub publishing_enabled: bool,
    pub lifecycle_state: SubscriptionLifecycleState,
    pub notification_count: u64,
    pub dropped_notifications: u64,
    /// 最近一次收到通知的相对/绝对时间（未收到过为 None）。
    pub last_notification_elapsed_ms: Option<u64>,
    pub last_notification_wall_rfc3339: Option<String>,
    pub last_error: Option<DiagnosticError>,
    pub items: Vec<MonitoredItemSnapshot>,
}

impl SubscriptionSnapshot {
    /// 订阅级是否处于失败态（失败生命周期或带最后错误）。
    #[must_use]
    pub fn is_failed(&self) -> bool {
        self.last_error.is_some() || self.lifecycle_state == SubscriptionLifecycleState::Failed
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub enum SubscriptionLifecycleState {
    Creating,
    Active,
    Reattaching,
    Suspended,
    Closing,
    Closed,
    Failed,
}

/// 单个 MonitoredItem 的快照。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct MonitoredItemSnapshot {
    pub monitored_item_id: u32,
    /// 稳定身份与展示路径（对齐 T1.1/T1.2，避免 alias# 污染过滤）。
    pub node_id_text: String,
    pub namespace_uri: Option<String>,
    pub point_path: Option<String>,
    pub sampling_interval_ms: u64,
    pub queue_size: u32,
    pub monitoring_mode: MonitoringModeState,
    /// 最近一次数据变更或状态回调的 StatusCode 文本/数值。
    pub last_status_code: u32,
    pub last_status_name: String,
    pub notification_count: u64,
    pub last_error: Option<DiagnosticError>,
    /// T7.2 动作可用性由后端明确下发，UI 不自行猜测。
    pub actions: MonitoredItemActionAvailability,
}

impl MonitoredItemSnapshot {
    /// 监控项是否失败：有最后错误，或最近状态码为 Bad 严重级别。
    #[must_use]
    pub fn is_faulted(&self) -> bool {
        self.last_error.is_some() || status_code_is_bad(self.last_status_code)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub enum MonitoringModeState {
    Disabled,
    Sampling,
    Reporting,
    Unknown,
}

/// 单个动作的可用性：禁用时必须给出静态原因，供 UI 原样展示。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct ActionAvailability {
    pub enabled: bool,
    pub disabled_reason: Option<&'static str>,
}

impl ActionAvailability {
    #[must_use]
    pub const fn available() -> Self {
        Self {
            enabled: true,
            disabled_reason: None,
        }
    }

    #[must_use]
    pub const fn disabled(reason: &'static str) -> Self {
        Self {
            enabled: false,
            disabled_reason: Some(reason),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct MonitoredItemActionAvailability {
    pub toggle_pause: ActionAvailability,
    pub remove: ActionAvailability,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct DiagnosticError {
    pub code: Option<u32>,
    pub message: String,
    pub occurred_at_wall_rfc3339: Option<String>,
}

impl DiagnosticError {
    #[must_use]
    pub fn new(code: Option<u32>, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
            occurred_at_wall_rfc3339: wall_clock_rfc3339(),
        }
    }
}

/// 客户端侧订阅管理命令（T7.2）。
///
/// 每个命令都携带发起时的会话世代号；运行时必须先与当前世代比对，
/// 不匹配直接丢弃并记录诊断日志，避免重连竞态误操作新会话。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SubscriptionCommand {
    PauseItem {
        session_generation: u64,
        subscription_id: u32,
        monitored_item_id: u32,
    },
    ResumeItem {
        session_generation: u64,
        subscription_id: u32,
        monitored_item_id: u32,
    },
    RemoveItem {
        session_generation: u64,
        subscription_id: u32,
        monitored_item_id: u32,
    },
}

impl SubscriptionCommand {
    #[must_use]
    pub const fn session_generation(&self) -> u64 {
        match self {
            Self::PauseItem {
                session_generation, ..
            }
            | Self::ResumeItem {
                session_generation, ..
            }
            | Self::RemoveItem {
                session_generation, ..
            } => *session_generation,
        }
    }

    #[must_use]
    pub const fn subscription_id(&self) -> u32 {
        match self {
            Self::PauseItem {
                subscription_id, ..
            }
            | Self::ResumeItem {
                subscription_id, ..
            }
            | Self::RemoveItem {
                subscription_id, ..
            } => *subscription_id,
        }
    }

    #[must_use]
    pub const fn monitored_item_id(&self) -> u32 {
        match self {
            Self::PauseItem {
                monitored_item_id, ..
            }
            | Self::ResumeItem {
                monitored_item_id, ..
            }
            | Self::RemoveItem {
                monitored_item_id, ..
            } => *monitored_item_id,
        }
    }
}

/// OPC UA StatusCode 是否属于 Bad 严重级别（高两位为 `10`）。
#[must_use]
pub const fn status_code_is_bad(code: u32) -> bool {
    (code & 0xC000_0000) == 0x8000_0000
}

/// 进程级单调时钟（毫秒），用于快照时间与相对耗时。
#[must_use]
pub(crate) fn monotonic_now_ms() -> u64 {
    static START: OnceLock<Instant> = OnceLock::new();
    let elapsed = START.get_or_init(Instant::now).elapsed();
    u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX)
}

/// 快照采集时间戳：(monotonic ms, 可选墙钟 RFC3339)。
#[must_use]
pub fn snapshot_clock() -> (u64, Option<String>) {
    (monotonic_now_ms(), wall_clock_rfc3339())
}

/// 当前 UTC 墙钟时间（RFC3339，毫秒精度）。
#[must_use]
pub(crate) fn wall_clock_rfc3339() -> Option<String> {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()
        .map(|duration| {
            unix_millis_to_rfc3339(u64::try_from(duration.as_millis()).unwrap_or(u64::MAX))
        })
}

/// UNIX 毫秒 → UTC RFC3339 文本。
#[must_use]
pub(crate) fn unix_millis_to_rfc3339(unix_ms: u64) -> String {
    let total_secs = unix_ms / 1_000;
    let millis = unix_ms % 1_000;
    let days = i64::try_from(total_secs / 86_400).unwrap_or(0);
    let secs_of_day = total_secs % 86_400;
    let (hour, minute, second) = (
        secs_of_day / 3_600,
        (secs_of_day % 3_600) / 60,
        secs_of_day % 60,
    );
    let (year, month, day) = civil_from_unix_days(days);
    format!("{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}.{millis:03}Z")
}

/// 自 1970-01-01 起的天数 → (year, month, day)，Howard Hinnant 的 civil_from_days 算法。
fn civil_from_unix_days(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = u64::try_from(z - era * 146_097).unwrap_or(0);
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let year = i64::try_from(yoe).unwrap_or(0) + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = u32::try_from(doy - (153 * mp + 2) / 5 + 1).unwrap_or(1);
    let month = u32::try_from(if mp < 10 { mp + 3 } else { mp - 9 }).unwrap_or(1);
    (if month <= 2 { year + 1 } else { year }, month, day)
}

#[cfg(test)]
mod tests {
    use super::{
        ActionAvailability, DiagnosticError, MonitoredItemActionAvailability,
        MonitoredItemSnapshot, MonitoringModeState, ServerMetrics, SubscriptionCapabilities,
        SubscriptionDiagnosticsSnapshot, SubscriptionLifecycleState, SubscriptionSnapshot,
        SubscriptionTotals, status_code_is_bad, unix_millis_to_rfc3339,
    };

    #[test]
    fn metrics_default_is_zeroed() {
        let metrics = ServerMetrics::default();
        assert_eq!(metrics.uptime_seconds, 0);
        assert_eq!(metrics.points, 0);
        assert_eq!(metrics.simulation_updates, 0);
        assert_eq!(metrics.external_writes, 0);
        assert_eq!(metrics.write_rejects, 0);
        assert_eq!(metrics.method_calls, 0);
        assert_eq!(metrics.method_rejects, 0);
        assert_eq!(metrics.event_triggers, 0);
    }

    #[test]
    fn rfc3339_formats_epoch_and_known_timestamp() {
        assert_eq!(unix_millis_to_rfc3339(0), "1970-01-01T00:00:00.000Z");
        assert_eq!(
            unix_millis_to_rfc3339(1_000_000_000_250),
            "2001-09-09T01:46:40.250Z"
        );
    }

    #[test]
    fn snapshot_is_serializable_and_send_sync() {
        fn assert_send_sync<T: Send + Sync>() {}
        assert_send_sync::<SubscriptionDiagnosticsSnapshot>();

        let snapshot = SubscriptionDiagnosticsSnapshot {
            session_generation: 3,
            server_endpoint: "opc.tcp://127.0.0.1:4840".into(),
            server_application_uri: Some("urn:test".into()),
            captured_at_mono_ms: 1234,
            captured_at_wall_rfc3339: Some("2026-12-22T00:00:00.000Z".into()),
            capabilities: SubscriptionCapabilities::FULL,
            totals: SubscriptionTotals {
                subscription_count: 1,
                monitored_item_count: 1,
                active_item_count: 1,
                paused_item_count: 0,
                faulted_item_count: 0,
                total_notifications: 2,
            },
            session_errors: vec![DiagnosticError {
                code: Some(0x8000_0000),
                message: "test".into(),
                occurred_at_wall_rfc3339: None,
            }],
            subscriptions: vec![SubscriptionSnapshot {
                subscription_id: 7,
                publishing_interval_ms: 500,
                lifetime_count: Some(100),
                max_keep_alive_count: Some(10),
                publishing_enabled: true,
                lifecycle_state: SubscriptionLifecycleState::Active,
                notification_count: 2,
                dropped_notifications: 0,
                last_notification_elapsed_ms: Some(50),
                last_notification_wall_rfc3339: None,
                last_error: None,
                items: vec![MonitoredItemSnapshot {
                    monitored_item_id: 9,
                    node_id_text: "ns=2;s=Temperature".into(),
                    namespace_uri: None,
                    point_path: Some("Process.Temperature".into()),
                    sampling_interval_ms: 250,
                    queue_size: 1,
                    monitoring_mode: MonitoringModeState::Reporting,
                    last_status_code: 0,
                    last_status_name: "Good".into(),
                    notification_count: 2,
                    last_error: None,
                    actions: MonitoredItemActionAvailability {
                        toggle_pause: ActionAvailability::available(),
                        remove: ActionAvailability::disabled("subscription closing"),
                    },
                }],
            }],
        };
        let json = serde_json::to_value(&snapshot).unwrap();
        assert_eq!(json["session_generation"], 3);
        assert_eq!(
            json["subscriptions"][0]["items"][0]["actions"]["remove"]["disabled_reason"],
            "subscription closing"
        );
        assert!(!snapshot.subscriptions[0].items[0].is_faulted());
        assert!(!snapshot.subscriptions[0].is_failed());
    }

    #[test]
    fn status_code_severity_helpers() {
        assert!(!status_code_is_bad(0x0000_0000));
        assert!(status_code_is_bad(0x8034_0000));
        assert!(!status_code_is_bad(0x4000_0000));
    }
}
