//! 数据新鲜度：把「距上次更新过了多久」变成可判定的质量视图。
//!
//! 与 OPC UA 的质量语义对齐：
//! - **陈旧（Stale）**：值仍是最后一次有效值，但已超过时效，只能报 Uncertain，
//!   不能继续报 Good——否则上层会把旧值当实时值做控制决策；
//! - **断线（Bad）**：链路不可用，由协议层在通信中断时直接上报 BadCommunication，
//!   本模块不负责，也不应把 Bad 再"升级"回 Uncertain。
//!
//! 判据只依赖「更新时刻 + 当前时刻 + 策略」，不感知协议，Server 与 Client 可共用。

use std::time::{Duration, Instant, SystemTime};

use super::model::{PointQuality, PointState};

/// 陈旧判定策略：超过 `stale_after` 没有新值即视为陈旧。
///
/// 取值应覆盖「采样周期 + 发布间隔 + 心电心跳」中最长的一环，否则正常刷新会被误判。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FreshnessPolicy {
    stale_after: Duration,
}

impl FreshnessPolicy {
    /// 默认时效 10s：覆盖常见 1s 采样 / 500ms 发布 / 6–8s 心跳。
    pub const DEFAULT: Self = Self {
        stale_after: Duration::from_secs(10),
    };

    /// 构建策略；零时长没有意义（任何值在更新瞬间即陈旧），返回 `None`。
    pub fn new(stale_after: Duration) -> Option<Self> {
        (!stale_after.is_zero()).then_some(Self { stale_after })
    }

    /// 按毫秒构建，供配置层直接透传。
    pub fn from_millis(stale_after_ms: u64) -> Option<Self> {
        Self::new(Duration::from_millis(stale_after_ms))
    }

    pub fn stale_after(&self) -> Duration {
        self.stale_after
    }

    /// 用绝对时刻判定。时间戳来自未来（时钟回拨/跨机偏差）按 Fresh 处理，不误判为陈旧。
    pub fn classify(&self, updated_at: SystemTime, now: SystemTime) -> DataFreshness {
        let elapsed = now.duration_since(updated_at).unwrap_or(Duration::ZERO);
        self.classify_elapsed(elapsed)
    }

    /// 用「已过去多久」判定，供持有 [`Instant`](std::time::Instant) 的界面侧使用。
    pub fn classify_elapsed(&self, elapsed: Duration) -> DataFreshness {
        if elapsed > self.stale_after {
            DataFreshness::Stale
        } else {
            DataFreshness::Fresh
        }
    }
}

impl Default for FreshnessPolicy {
    fn default() -> Self {
        Self::DEFAULT
    }
}

/// 单次判定结果。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DataFreshness {
    Fresh,
    Stale,
}

impl DataFreshness {
    pub const fn is_stale(self) -> bool {
        matches!(self, Self::Stale)
    }

    /// 陈旧值只降一档：Good → Uncertain；已经是 Uncertain/Bad 的保持原状。
    pub const fn degrade(self, quality: PointQuality) -> PointQuality {
        match (self, quality) {
            (Self::Stale, PointQuality::Good) => PointQuality::Uncertain,
            (_, quality) => quality,
        }
    }
}

impl PointState {
    /// 按策略判定该点的数据新鲜度。
    pub fn freshness(&self, now: SystemTime, policy: FreshnessPolicy) -> DataFreshness {
        policy.classify(self.timestamp, now)
    }

    /// 对外上报时应使用的质量：把新鲜度折进原始质量。
    pub fn reported_quality(&self, now: SystemTime, policy: FreshnessPolicy) -> PointQuality {
        self.freshness(now, policy).degrade(self.quality)
    }

    /// 按本地单调接收时刻判定新鲜度。
    ///
    /// Server 端 Read / Subscription 与客户端均使用采集接收时刻而非设备时间戳；
    /// `now` 早于接收时刻（单调时钟回拨/测试注入）按零耗时处理，不误判陈旧。
    pub fn reported_quality_at(&self, now: Instant, policy: FreshnessPolicy) -> PointQuality {
        let elapsed = now.saturating_duration_since(self.received_at_mono);
        policy.classify_elapsed(elapsed).degrade(self.quality)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn state(quality: PointQuality, updated_at: SystemTime) -> PointState {
        PointState {
            id: "Temperature".into(),
            value: super::super::model::PointValue::Double(25.0),
            quality,
            timestamp: updated_at,
            received_at_mono: std::time::Instant::now(),
            received_at_wall: updated_at,
            revision: 0,
        }
    }

    #[test]
    fn zero_policy_is_rejected() {
        assert!(FreshnessPolicy::new(Duration::ZERO).is_none());
        assert!(FreshnessPolicy::from_millis(0).is_none());
        assert_eq!(
            FreshnessPolicy::from_millis(1_000).unwrap().stale_after(),
            Duration::from_millis(1_000)
        );
    }

    #[test]
    fn boundary_is_strictly_greater_than_stale_after() {
        let policy = FreshnessPolicy::from_millis(1_000).unwrap();
        assert_eq!(
            policy.classify_elapsed(Duration::from_millis(1_000)),
            DataFreshness::Fresh,
            "恰好等于阈值不应判陈旧"
        );
        assert_eq!(
            policy.classify_elapsed(Duration::from_millis(1_001)),
            DataFreshness::Stale
        );
    }

    #[test]
    fn future_timestamp_is_not_stale() {
        let policy = FreshnessPolicy::DEFAULT;
        let now = SystemTime::now();
        let updated_at = now + Duration::from_secs(5);
        assert_eq!(policy.classify(updated_at, now), DataFreshness::Fresh);
    }

    #[test]
    fn stale_only_degrades_good_quality() {
        assert_eq!(
            DataFreshness::Stale.degrade(PointQuality::Good),
            PointQuality::Uncertain
        );
        assert_eq!(
            DataFreshness::Stale.degrade(PointQuality::Uncertain),
            PointQuality::Uncertain
        );
        assert_eq!(
            DataFreshness::Stale.degrade(PointQuality::Bad),
            PointQuality::Bad,
            "断线已经是 Bad，不能被陈旧判定改回 Uncertain"
        );
        assert_eq!(
            DataFreshness::Fresh.degrade(PointQuality::Bad),
            PointQuality::Bad
        );
    }

    #[test]
    fn sampling_period_near_threshold_and_device_clock_skew_preserve_quality_boundary() {
        let policy = FreshnessPolicy::from_millis(1_000).unwrap();
        let now = SystemTime::now();

        // 采样周期接近阈值：恰等于阈值仍 Fresh，超过 1ms 才 Stale。
        let at_boundary = state(PointQuality::Good, now - Duration::from_millis(1_000));
        assert_eq!(
            at_boundary.reported_quality(now, policy),
            PointQuality::Good
        );
        let past_boundary = state(PointQuality::Good, now - Duration::from_millis(1_001));
        assert_eq!(
            past_boundary.reported_quality(now, policy),
            PointQuality::Uncertain
        );

        // 设备时间超前/落后不单独改变质量视图：未来时间不判陈旧，旧 Bad 不会因时间流逝恢复。
        let future = state(PointQuality::Good, now + Duration::from_secs(3_600));
        assert_eq!(future.reported_quality(now, policy), PointQuality::Good);
        let old_bad = state(PointQuality::Bad, now - Duration::from_secs(3_600));
        assert_eq!(old_bad.reported_quality(now, policy), PointQuality::Bad);
    }

    #[test]
    fn reported_quality_turns_old_good_value_into_uncertain() {
        let policy = FreshnessPolicy::DEFAULT;
        let now = SystemTime::now();
        let fresh = state(PointQuality::Good, now);
        let old = state(PointQuality::Good, now - Duration::from_secs(30));

        assert_eq!(fresh.reported_quality(now, policy), PointQuality::Good);
        assert_eq!(old.reported_quality(now, policy), PointQuality::Uncertain);
        assert!(old.freshness(now, policy).is_stale());
        assert_eq!(
            state(PointQuality::Bad, now - Duration::from_secs(30)).reported_quality(now, policy),
            PointQuality::Bad
        );
    }
    #[test]
    fn reported_quality_at_uses_monotonic_receive_time_and_degrades_only_good() {
        let policy = FreshnessPolicy::from_millis(1_000).unwrap();
        let received = Instant::now();
        let mut point = state(PointQuality::Good, SystemTime::now());
        point.received_at_mono = received;

        // 设备时间戳即使比本地早一天，也按本地接收时刻判定为 Fresh。
        point.timestamp = SystemTime::now() - Duration::from_secs(86_400);
        assert_eq!(
            point.reported_quality_at(received + Duration::from_millis(1_000), policy),
            PointQuality::Good
        );
        assert_eq!(
            point.reported_quality_at(received + Duration::from_millis(1_001), policy),
            PointQuality::Uncertain
        );
        // 注入 now 早于接收时刻（时钟回拨）按 Fresh，不误判。
        assert_eq!(
            point.reported_quality_at(received - Duration::from_millis(50), policy),
            PointQuality::Good
        );

        point.quality = PointQuality::Bad;
        assert_eq!(
            point.reported_quality_at(received + Duration::from_secs(5), policy),
            PointQuality::Bad,
            "Bad 不得被陈旧降级覆盖"
        );
        point.quality = PointQuality::Uncertain;
        assert_eq!(
            point.reported_quality_at(received + Duration::from_secs(5), policy),
            PointQuality::Uncertain
        );
    }
}
