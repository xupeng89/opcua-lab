//! 事件规则：点位阈值越限时由服务端触发 OPC UA Event。
//!
//! 事件不是点位，也不写入地址空间；它只引用一个已存在的事件源对象和一个数值点位。
//! 服务端按当前 PointStore 值做上升沿检测，避免阈值持续越限时每个采样周期都刷事件。

use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashSet};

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

/// 自定义事件字段支持的数据类型（标量与一维数值数组白名单）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EventFieldType {
    Boolean,
    Int32,
    Int64,
    Double,
    String,
    DoubleArray,
    Int32Array,
}

impl EventFieldType {
    /// 字段是否为数组（EventType 字段属性 valueRank = 1）。
    pub const fn is_array(self) -> bool {
        matches!(self, Self::DoubleArray | Self::Int32Array)
    }
}

/// 自定义事件类型下的一个字段声明。
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EventFieldConfig {
    pub name: String,
    pub data_type: EventFieldType,
    #[serde(default)]
    pub description: Option<String>,
}

/// 配置级自定义 EventType，对应 `config/points.toml` 的 `[[event_types]]`。
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EventTypeConfig {
    pub id: String,
    #[serde(default)]
    pub namespace: Option<String>,
    #[serde(default)]
    pub browse_name: Option<String>,
    pub display_name: String,
    #[serde(default)]
    pub description: Option<String>,
    /// 父类型 NodeId 文本或配置内另一个 EventType ID；缺省 BaseEventType（i=2041）。
    #[serde(default)]
    pub super_type: Option<String>,
    /// 本类型声明的字段；实例/规则可使用继承链上的全部字段。
    pub fields: Vec<EventFieldConfig>,
}

impl EventTypeConfig {
    /// BrowseName 缺省回退 id。
    pub fn browse_name(&self) -> &str {
        self.browse_name.as_deref().unwrap_or(&self.id)
    }

    /// 按字段名查找本类型自身声明的字段。
    pub fn field(&self, name: &str) -> Option<&EventFieldConfig> {
        self.fields.iter().find(|field| field.name == name)
    }
}

/// 按配置 ID 或字符串 NodeId 文本（如 `ns=2;s=ProcessAlarm`）查找配置内 EventType。
pub fn event_type_by_reference<'a>(
    types: &'a [EventTypeConfig],
    reference: &str,
) -> Option<&'a EventTypeConfig> {
    types.iter().find(|item| item.id == reference).or_else(|| {
        crate::points::node_id_string_identifier(reference)
            .and_then(|identifier| types.iter().find(|item| item.id == identifier))
    })
}

/// 汇总某个 EventType 的有效字段（父类型字段在前，自身字段在后）。
///
/// `super_type` 为配置内 EventType ID 或按标识符映射到配置内 EventType 的字符串 NodeId
/// 时递归继承；为外部 NodeId 文本时仅包含自身字段。遇到缺失父类型或循环引用时返回当前能
/// 收集到的字段，配置校验阶段会拦截非法继承链。
pub fn event_type_fields<'a>(
    types: &'a [EventTypeConfig],
    type_id: &str,
) -> Vec<&'a EventFieldConfig> {
    fn collect<'a>(
        types: &'a [EventTypeConfig],
        type_id: &str,
        visited: &mut HashSet<String>,
        out: &mut Vec<&'a EventFieldConfig>,
    ) {
        let Some(type_def) = event_type_by_reference(types, type_id) else {
            return;
        };
        if !visited.insert(type_def.id.clone()) {
            return;
        }
        if let Some(parent) = type_def
            .super_type
            .as_deref()
            .and_then(|super_type| event_type_by_reference(types, super_type))
        {
            collect(types, &parent.id, visited, out);
        }
        out.extend(type_def.fields.iter());
    }

    let mut fields = Vec::new();
    let mut visited = HashSet::new();
    collect(types, type_id, &mut visited, &mut fields);
    fields
}

/// 在 EventType 继承链上按字段名查找声明。
pub fn event_type_field<'a>(
    types: &'a [EventTypeConfig],
    type_id: &str,
    name: &str,
) -> Option<&'a EventFieldConfig> {
    event_type_fields(types, type_id)
        .into_iter()
        .find(|field| field.name == name)
}

/// 字段模板替换后的值；服务端按此编码为 UA Variant，并随事件历史持久化。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", content = "value", rename_all = "snake_case")]
pub enum EventFieldValue {
    Boolean(bool),
    Int32(i32),
    Int64(i64),
    Double(f64),
    String(String),
    DoubleArray(Vec<f64>),
    Int32Array(Vec<i32>),
}

/// 替换模板占位符：`{value}`（当前值三位小数）、`{threshold}`（阈值三位小数）、
/// `{point}`（点位 ID）、`{source}`（事件源对象 ID）。
pub fn expand_event_template(template: &str, rule: &EventConfig, value: f64) -> String {
    template
        .replace("{value}", &format_number(value))
        .replace("{threshold}", &format_number(rule.threshold))
        .replace("{point}", &rule.point)
        .replace("{source}", &rule.source)
}

/// 把规则的字段配置值解析为声明的字段类型。
///
/// `raw` 为 TOML 值：字符串按模板展开后再按类型解析；其他字面量直接按类型校验。
pub fn resolve_event_field(
    rule: &EventConfig,
    field: &EventFieldConfig,
    raw: &toml::Value,
    value: f64,
) -> anyhow::Result<EventFieldValue> {
    let text = match raw {
        toml::Value::String(template) => Some(expand_event_template(template, rule, value)),
        _ => None,
    };
    match field.data_type {
        EventFieldType::Boolean => {
            let flag = match raw {
                toml::Value::Boolean(flag) => *flag,
                toml::Value::String(_) => match text.as_deref().unwrap_or("").trim() {
                    "true" => true,
                    "false" => false,
                    other => anyhow::bail!(
                        "字段 {} 需要布尔值（true/false），实际为 \"{other}\"",
                        field.name
                    ),
                },
                _ => anyhow::bail!("字段 {} 需要布尔值", field.name),
            };
            Ok(EventFieldValue::Boolean(flag))
        }
        EventFieldType::Int32 => {
            let number = match raw {
                toml::Value::Integer(number) => i32::try_from(*number)
                    .map_err(|_| anyhow::anyhow!("字段 {} 超出 Int32 范围", field.name))?,
                toml::Value::String(_) => text
                    .as_deref()
                    .unwrap_or("")
                    .trim()
                    .parse::<i32>()
                    .map_err(|_| anyhow::anyhow!("字段 {} 无法解析为 Int32", field.name))?,
                _ => anyhow::bail!("字段 {} 需要 Int32 整数", field.name),
            };
            Ok(EventFieldValue::Int32(number))
        }
        EventFieldType::Int64 => {
            let number = match raw {
                toml::Value::Integer(number) => *number,
                toml::Value::String(_) => text
                    .as_deref()
                    .unwrap_or("")
                    .trim()
                    .parse::<i64>()
                    .map_err(|_| anyhow::anyhow!("字段 {} 无法解析为 Int64", field.name))?,
                _ => anyhow::bail!("字段 {} 需要 Int64 整数", field.name),
            };
            Ok(EventFieldValue::Int64(number))
        }
        EventFieldType::Double => {
            let number = match raw {
                toml::Value::Float(number) => *number,
                toml::Value::Integer(number) => *number as f64,
                toml::Value::String(_) => text
                    .as_deref()
                    .unwrap_or("")
                    .trim()
                    .parse::<f64>()
                    .map_err(|_| anyhow::anyhow!("字段 {} 无法解析为 Double", field.name))?,
                _ => anyhow::bail!("字段 {} 需要 Double 数值", field.name),
            };
            anyhow::ensure!(
                number.is_finite(),
                "字段 {} 的 Double 值必须是有限数",
                field.name
            );
            Ok(EventFieldValue::Double(number))
        }
        EventFieldType::String => match raw {
            toml::Value::String(_) => {
                let text = text.unwrap_or_default();
                anyhow::ensure!(
                    !text.contains('\0'),
                    "字段 {} 的字符串值不能包含 NUL 字符",
                    field.name
                );
                Ok(EventFieldValue::String(text))
            }
            _ => anyhow::bail!("字段 {} 需要字符串", field.name),
        },
        EventFieldType::DoubleArray => {
            let numbers = resolve_array_items(rule, field, raw, value, |item| {
                let number = item
                    .parse::<f64>()
                    .map_err(|_| anyhow::anyhow!("字段 {} 无法解析为 Double[]", field.name))?;
                anyhow::ensure!(
                    number.is_finite(),
                    "字段 {} 的 Double[] 元素必须是有限数",
                    field.name
                );
                Ok(number)
            })?;
            Ok(EventFieldValue::DoubleArray(numbers))
        }
        EventFieldType::Int32Array => {
            let numbers = resolve_array_items(rule, field, raw, value, |item| {
                item.parse::<i32>()
                    .map_err(|_| anyhow::anyhow!("字段 {} 无法解析为 Int32[]", field.name))
            })?;
            Ok(EventFieldValue::Int32Array(numbers))
        }
    }
}

/// 解析数组字段：支持 TOML 数组（元素可为字面量或模板字符串）与整段模板字符串
/// （如 `"[{value}, 1.0]"` 或 `"{value}, 1.0"`）。
fn resolve_array_items<T>(
    rule: &EventConfig,
    field: &EventFieldConfig,
    raw: &toml::Value,
    value: f64,
    parse: impl Fn(&str) -> anyhow::Result<T>,
) -> anyhow::Result<Vec<T>> {
    match raw {
        toml::Value::Array(items) => items
            .iter()
            .map(|item| {
                let text = match item {
                    toml::Value::String(template) => expand_event_template(template, rule, value),
                    toml::Value::Integer(number) => number.to_string(),
                    toml::Value::Float(number) => number.to_string(),
                    _ => anyhow::bail!("字段 {} 的数组元素必须是数值或模板字符串", field.name),
                };
                parse(text.trim())
            })
            .collect(),
        toml::Value::String(template) => {
            let expanded = expand_event_template(template, rule, value);
            let trimmed = expanded
                .trim()
                .trim_start_matches('[')
                .trim_end_matches(']')
                .trim();
            if trimmed.is_empty() {
                return Ok(Vec::new());
            }
            trimmed
                .split(',')
                .map(str::trim)
                .filter(|item| !item.is_empty())
                .map(parse)
                .collect()
        }
        _ => anyhow::bail!("字段 {} 需要数组或数组模板字符串", field.name),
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
    /// 自定义事件类型 ID（引用 `[[event_types]]`）；缺省为 BaseEventType。
    #[serde(default)]
    pub event_type: Option<String>,
    /// 自定义字段取值表；键必须是 `event_type` 声明的字段名。
    #[serde(default)]
    pub fields: BTreeMap<String, toml::Value>,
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
            event_type: None,
            fields: BTreeMap::new(),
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
    fn template_expansion_and_field_types() {
        let rule = rule(EventCondition::Above, 30.0);
        let field = |data_type| EventFieldConfig {
            name: "F".into(),
            data_type,
            description: None,
        };
        let raw = toml::Value::String("{point}={value}/{threshold}@{source}".into());
        assert_eq!(
            resolve_event_field(&rule, &field(EventFieldType::String), &raw, 35.5).unwrap(),
            EventFieldValue::String("Process.Value=35.500/30.000@Process".into())
        );
        assert_eq!(expand_event_template("{value}", &rule, 35.5), "35.500");
        let numeric = toml::Value::String("{value}".into());
        assert_eq!(
            resolve_event_field(&rule, &field(EventFieldType::Double), &numeric, 35.5).unwrap(),
            EventFieldValue::Double(35.5)
        );
        assert!(
            resolve_event_field(
                &rule,
                &field(EventFieldType::Int32),
                &toml::Value::String("{point}".into()),
                35.5
            )
            .is_err()
        );
        assert_eq!(
            resolve_event_field(
                &rule,
                &field(EventFieldType::Boolean),
                &toml::Value::Boolean(true),
                0.0
            )
            .unwrap(),
            EventFieldValue::Boolean(true)
        );
    }

    #[test]
    fn array_fields_resolve_literals_and_templates() {
        let rule = rule(EventCondition::Above, 30.0);
        let double_array = EventFieldConfig {
            name: "Samples".into(),
            data_type: EventFieldType::DoubleArray,
            description: None,
        };
        let raw = toml::Value::String("[{value}, 1.5]".into());
        assert_eq!(
            resolve_event_field(&rule, &double_array, &raw, 35.5).unwrap(),
            EventFieldValue::DoubleArray(vec![35.5, 1.5])
        );
        let raw = toml::Value::Array(vec![
            toml::Value::String("{value}".into()),
            toml::Value::Integer(2),
        ]);
        assert_eq!(
            resolve_event_field(&rule, &double_array, &raw, 35.5).unwrap(),
            EventFieldValue::DoubleArray(vec![35.5, 2.0])
        );
        let bad = toml::Value::String("[{value}, NaN]".into());
        assert!(resolve_event_field(&rule, &double_array, &bad, 35.5).is_err());

        let int_array = EventFieldConfig {
            name: "Ids".into(),
            data_type: EventFieldType::Int32Array,
            description: None,
        };
        let raw = toml::Value::String("[7, 2, 3]".into());
        assert_eq!(
            resolve_event_field(&rule, &int_array, &raw, 35.0).unwrap(),
            EventFieldValue::Int32Array(vec![7, 2, 3])
        );
        let bad = toml::Value::Array(vec![toml::Value::Integer(3_000_000_000)]);
        assert!(resolve_event_field(&rule, &int_array, &bad, 35.0).is_err());
    }

    #[test]
    fn default_message_contains_value_and_threshold() {
        let rule = rule(EventCondition::Above, 10.0);
        let message = rule.message(12.3456);
        assert!(message.contains("12.346"));
        assert!(message.contains("above 10.000"));
    }
}
