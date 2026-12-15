//! 事件规则：点位阈值越限时由服务端触发 OPC UA Event。
//!
//! 事件不是点位，也不写入地址空间；它只引用一个已存在的事件源对象和一个数值点位。
//! 服务端按当前 PointStore 值做上升沿检测，避免阈值持续越限时每个采样周期都刷事件。

use serde::Deserialize;

/// 阈值方向；只支持数值点位的简单越限，复杂条件交给采集侧或后续版本。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EventCondition {
    /// 当前值 > threshold。
    Above,
    /// 当前值 < threshold。
    Below,
}

impl EventCondition {
    /// 判断数值是否满足条件；NaN 一律不触发。
    pub fn matches(self, value: f64, threshold: f64) -> bool {
        if value.is_nan() || threshold.is_nan() {
            return false;
        }
        match self {
            Self::Above => value > threshold,
            Self::Below => value < threshold,
        }
    }

    pub const fn label(self) -> &'static str {
        match self {
            Self::Above => "above",
            Self::Below => "below",
        }
    }
}

/// 一条事件规则，对应 `config/points.toml` 的 `[[events]]`。
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EventConfig {
    /// 规则 ID，用于日志与运行时去重；不注册成 UA 节点。
    pub id: String,
    /// 事件显示名，写入日志与 Event 的 SourceName 之外的辅助文本。
    pub display_name: String,
    /// 事件源对象 ID，必须是已配置的 Object；对象上会打开 EventNotifier。
    pub source: String,
    /// 触发条件引用的点位 ID；必须是标量数值点位。
    pub point: String,
    pub condition: EventCondition,
    pub threshold: f64,
    /// UA Severity，规范范围 1..=1000。
    #[serde(default = "default_severity")]
    pub severity: u16,
    /// 事件消息；缺省用 display_name + 当前值生成。
    #[serde(default)]
    pub message: Option<String>,
    /// 关闭后规则不参与运行，等价于删除但保留配置便于现场临时停用。
    #[serde(default = "default_enabled")]
    pub enabled: bool,
}

const fn default_severity() -> u16 {
    500
}

const fn default_enabled() -> bool {
    true
}

impl EventConfig {
    /// 事件消息；把当前值和阈值都写进去，客户端无需再关联点位配置。
    pub fn message(&self, value: f64) -> String {
        self.message.clone().unwrap_or_else(|| {
            format!(
                "{}: {}={} {} {}",
                self.display_name,
                self.point,
                format_number(value),
                self.condition.label(),
                format_number(self.threshold)
            )
        })
    }
}

/// 事件数值统一三位小数；整数点位也保持稳定格式，便于日志比对。
pub fn format_number(value: f64) -> String {
    format!("{value:.3}")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rule(condition: EventCondition, threshold: f64) -> EventConfig {
        EventConfig {
            id: "High".into(),
            display_name: "High".into(),
            source: "Process".into(),
            point: "Process.Value".into(),
            condition,
            threshold,
            severity: 500,
            message: None,
            enabled: true,
        }
    }

    #[test]
    fn condition_is_strict_and_nan_safe() {
        let above = rule(EventCondition::Above, 10.0);
        assert!(!above.condition.matches(10.0, above.threshold));
        assert!(above.condition.matches(10.1, above.threshold));
        assert!(!above.condition.matches(f64::NAN, above.threshold));

        let below = rule(EventCondition::Below, 10.0);
        assert!(below.condition.matches(9.9, below.threshold));
        assert!(!below.condition.matches(f64::NAN, below.threshold));
    }

    #[test]
    fn default_message_contains_value_and_threshold() {
        let rule = rule(EventCondition::Above, 10.0);
        let message = rule.message(12.3456);
        assert!(message.contains("12.346"));
        assert!(message.contains("above 10.000"));
    }
}
