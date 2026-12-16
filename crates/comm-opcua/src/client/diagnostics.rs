//! 服务端诊断指标的统一读取口径。
//!
//! 本仓库 Server 在 `ServerDiagnostics` 对象下暴露固定 NodeId 的指标节点；
//! 这里一次批量读取并解析成 [`ServerMetrics`]，TUI、脚本与后续诊断接口共用同一份
//! 字段定义，避免各自解析、口径漂移。外部 Server 缺少任一节点时返回 `None`。

use super::read::read_values;
use crate::{
    EVENT_TRIGGERS_NODE_ID, EXTERNAL_WRITES_NODE_ID, METHOD_CALLS_NODE_ID, METHOD_REJECTS_NODE_ID,
    POINT_COUNT_NODE_ID, SIMULATION_UPDATES_NODE_ID, UPTIME_NODE_ID, WRITE_REJECTS_NODE_ID,
};
use open62541::{AsyncClient, ua};
use std::time::Duration;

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
    client: &AsyncClient,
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
    .map(|id| ua::NodeId::string(ns, id));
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

#[cfg(test)]
mod tests {
    use super::ServerMetrics;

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
}
