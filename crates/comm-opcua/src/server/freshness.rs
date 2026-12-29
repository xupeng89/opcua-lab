//! 服务端逐点陈旧策略与订阅上报质量跟踪。
//!
//! 旧 open62541 实现把策略表放在数据源里；async-opcua 的 `InMemoryNodeManager`
//! 不主动周期采样自定义节点，因此这里统一持有：
//! - 按 `点位 stale_after_ms > 数据源 stale_after_ms > 全局 reliability.stale_after_ms`
//!   解析出的逐点 [`FreshnessPolicy`]（支持阈值热更新时原地刷新）；
//! - 各点位最近一次已上报的上报质量，供后台陈旧清扫在 `Good ↔ Uncertain`
//!   转换时只发一次订阅通知，避免重复/漏通知。
//!
//! 判定统一复用 [`comm_core::PointState::reported_quality_at`]，基于本地单调接收时刻
//! 而不是设备 `SourceTimestamp`，因此设备时钟偏移/回拨不会误判陈旧。

use std::{collections::HashMap, sync::RwLock, time::Instant};

use comm_core::{FreshnessPolicy, PointQuality, PointState};
use comm_points::{PointConfig, PointsConfig};

/// 策略的毫秒表示；与 `FreshnessPolicy` 的毫秒配置语义一致。
pub(crate) fn policy_stale_after_ms(policy: FreshnessPolicy) -> u64 {
    u64::try_from(policy.stale_after().as_millis()).unwrap_or(u64::MAX)
}

/// 计算单个点位的有效策略；点位级阈值优先于数据源级，再回退全局阈值。
pub(crate) fn policy_for_point(point: &PointConfig, global: FreshnessPolicy) -> FreshnessPolicy {
    let global_ms = policy_stale_after_ms(global);
    let stale_after_ms = point.resolve_stale_after_ms(Some(global_ms));
    FreshnessPolicy::from_millis(stale_after_ms).unwrap_or(global)
}

/// 构建逐点策略表（结构体点位已由加载器展开为独立点位）。
pub(crate) fn build_freshness_map(
    points: &PointsConfig,
    global: FreshnessPolicy,
) -> HashMap<String, FreshnessPolicy> {
    points
        .points
        .iter()
        .map(|point| (point.id.clone(), policy_for_point(point, global)))
        .collect()
}

/// 单个 Server 实例共享的陈旧策略与上报跟踪状态。
pub(crate) struct FreshnessState {
    global: FreshnessPolicy,
    policies: RwLock<HashMap<String, FreshnessPolicy>>,
    reported: RwLock<HashMap<String, PointQuality>>,
}

impl FreshnessState {
    pub(crate) fn new(global: FreshnessPolicy) -> Self {
        Self {
            global,
            policies: RwLock::new(HashMap::new()),
            reported: RwLock::new(HashMap::new()),
        }
    }

    /// 启动或阈值热更新时重建逐点策略；不触碰 `reported`，由后台清扫根据新策略
    /// 与上次已上报质量比较后补发 `Good → Uncertain` / 阈值放宽后的恢复通知。
    pub(crate) fn refresh(&self, points: &PointsConfig) {
        let next = build_freshness_map(points, self.global);
        *self.policies.write().unwrap_or_else(|e| e.into_inner()) = next;
    }

    pub(crate) fn policy_for(&self, point_id: &str) -> FreshnessPolicy {
        self.policies
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .get(point_id)
            .copied()
            .unwrap_or(self.global)
    }

    /// 当前解析后的逐点有效陈旧阈值（毫秒），供地址空间 `StaleAfterMs` 属性与热更新使用。
    pub(crate) fn stale_after_ms_for(&self, point_id: &str) -> u64 {
        policy_stale_after_ms(self.policy_for(point_id))
    }

    /// 按本地单调接收时刻计算点位当前应上报的质量（仅 `Good → Uncertain`）。
    pub(crate) fn effective_quality(
        &self,
        point_id: &str,
        state: &PointState,
        now: Instant,
    ) -> PointQuality {
        state.reported_quality_at(now, self.policy_for(point_id))
    }

    /// 记录一次已经发出的上报质量（新样本通知或外部写入通知）。
    pub(crate) fn note_reported(&self, point_id: &str, quality: PointQuality) {
        self.reported
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .insert(point_id.to_owned(), quality);
    }

    /// 后台清扫调用：仅在生效质量相对上次已上报质量变化时返回新质量。
    ///
    /// 首次观察若已陈旧（`Good → Uncertain`）同样返回，确保极小阈值下先建立订阅、
    /// 后首次清扫的客户端也能收到陈旧通知；若首次观察未变化则只记录基线。
    pub(crate) fn take_transition(
        &self,
        point_id: &str,
        state: &PointState,
        now: Instant,
    ) -> Option<PointQuality> {
        let quality = self.effective_quality(point_id, state, now);
        let mut reported = self.reported.write().unwrap_or_else(|e| e.into_inner());
        let transition = match reported.get(point_id).copied() {
            None => (quality != state.quality).then_some(quality),
            Some(previous) if previous != quality => Some(quality),
            Some(_) => None,
        };
        reported.insert(point_id.to_owned(), quality);
        transition
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use comm_core::PointState;
    use std::time::{Duration, SystemTime};

    fn point(id: &str, point_stale: Option<u64>, dtsp_stale: Option<u64>) -> PointConfig {
        let mut point: PointConfig = toml::from_str(&format!(
            r#"id = "{id}"
parent = "Plant"
browse_name = "{id}"
display_name = "{id}"
data_type = "double"
initial_value = 0.0
access = "read_only"
"#
        ))
        .expect("point config");
        point.stale_after_ms = point_stale;
        point.dtsp = dtsp_stale.map(|stale_after_ms| comm_points::DtspPointConfig {
            id: format!("dtsp.{id}"),
            stale_after_ms: Some(stale_after_ms),
        });
        point
    }

    fn points(points: Vec<PointConfig>) -> PointsConfig {
        let mut config: PointsConfig = toml::from_str("").expect("empty points config");
        config.points = points;
        config
    }

    fn state(quality: PointQuality, received: Instant) -> PointState {
        PointState {
            id: "p".into(),
            value: comm_core::PointValue::Double(1.0),
            quality,
            timestamp: SystemTime::now(),
            received_at_mono: received,
            received_at_wall: SystemTime::now(),
            revision: 1,
        }
    }

    #[test]
    fn policy_priority_point_over_source_over_global() {
        let global = FreshnessPolicy::from_millis(10_000).unwrap();
        let config = points(vec![
            point("point", Some(2_000), Some(3_000)),
            point("source", None, Some(4_000)),
            point("global", None, None),
        ]);
        let freshness = FreshnessState::new(global);
        freshness.refresh(&config);
        assert_eq!(
            freshness.policy_for("point").stale_after(),
            Duration::from_millis(2_000)
        );
        assert_eq!(
            freshness.policy_for("source").stale_after(),
            Duration::from_millis(4_000)
        );
        assert_eq!(
            freshness.policy_for("global").stale_after(),
            Duration::from_millis(10_000)
        );
        assert_eq!(
            freshness.policy_for("unknown").stale_after(),
            Duration::from_millis(10_000),
            "未命中逐点表时回退全局策略"
        );
    }

    #[test]
    fn take_transition_embraces_threshold_refresh_and_avoids_duplicates() {
        let global = FreshnessPolicy::DEFAULT;
        let freshness = FreshnessState::new(global);
        let mut config = points(vec![point("p", Some(60_000), None)]);
        freshness.refresh(&config);
        let received = Instant::now();
        let point_state = state(PointQuality::Good, received);

        assert_eq!(freshness.take_transition("p", &point_state, received), None);
        // 收紧阈值到 500ms：超时后上报 Uncertain 一次。
        config.points[0].stale_after_ms = Some(500);
        freshness.refresh(&config);
        let later = received + Duration::from_millis(600);
        assert_eq!(
            freshness.take_transition("p", &point_state, later),
            Some(PointQuality::Uncertain)
        );
        assert_eq!(
            freshness.take_transition("p", &point_state, later),
            None,
            "相同生效质量不应重复通知"
        );
        // 放宽阈值回 60s：即使没有新样本也恢复 Good 并通知一次。
        config.points[0].stale_after_ms = Some(60_000);
        freshness.refresh(&config);
        assert_eq!(
            freshness.take_transition("p", &point_state, later),
            Some(PointQuality::Good)
        );
        assert_eq!(freshness.take_transition("p", &point_state, later), None);
        // Bad 不因陈旧改判，阈值放宽后也不会误发 Good。
        let bad = state(PointQuality::Bad, received);
        freshness.note_reported("p", PointQuality::Bad);
        config.points[0].stale_after_ms = Some(100);
        freshness.refresh(&config);
        assert_eq!(
            freshness.take_transition("p", &bad, received + Duration::from_secs(1)),
            None
        );
    }

    #[test]
    fn first_observation_already_stale_returns_transition() {
        let freshness = FreshnessState::new(FreshnessPolicy::DEFAULT);
        let mut config = points(vec![point("p", None, None)]);
        config.points[0].stale_after_ms = Some(100);
        freshness.refresh(&config);
        let received = Instant::now();
        let point_state = state(PointQuality::Good, received);
        assert_eq!(
            freshness.take_transition("p", &point_state, received + Duration::from_millis(200)),
            Some(PointQuality::Uncertain),
            "首次发现已陈旧时，先建好的订阅也必须能收到降级通知"
        );
        assert_eq!(
            freshness.take_transition("p", &point_state, received + Duration::from_millis(300)),
            None
        );
    }
}
