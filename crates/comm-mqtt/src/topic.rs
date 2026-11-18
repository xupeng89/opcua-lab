//! Topic 映射：本地点位 ID ↔ MQTT topic。
//!
//! 约定（`<prefix>` 由配置的 `topic_prefix` 给出，自动去掉尾部 `/`）：
//!
//! - 上行（点位值）：`<prefix>/points/<point_id>`
//! - 下行（写入指令）：`<prefix>/set/<point_id>`
//!
//! 上行与下行分在不同子树，订阅 `<prefix>/set/+` 做写入时不会把上行值也收进来。
//! 点位 ID 不允许含 `/`、`+`、`#`：含 `/` 会把单层 `+` 通配符打散成多层，
//! 含通配符会让订阅语义被污染。

use anyhow::{Result, bail};

/// 点位 ID 是否可安全用于 MQTT topic 层级。
pub fn validate_point_id(point_id: &str) -> Result<()> {
    if point_id.trim().is_empty() {
        bail!("点位 ID 不能为空");
    }
    if point_id.contains('/') {
        bail!("点位 ID 不能包含 '/'（会破坏 topic 层级）: {point_id}");
    }
    if point_id.contains('+') || point_id.contains('#') {
        bail!("点位 ID 不能包含 MQTT 通配符: {point_id}");
    }
    Ok(())
}

/// 固定前缀下的 topic 映射。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TopicMap {
    prefix: String,
}

impl TopicMap {
    /// 构造映射；前缀为空白或含通配符时拒绝（发布前缀带通配符没有意义）。
    pub fn new(prefix: &str) -> Result<Self> {
        let prefix = prefix.trim().trim_end_matches('/');
        if prefix.is_empty() {
            bail!("MQTT topic_prefix 不能为空");
        }
        if prefix.contains('+') || prefix.contains('#') {
            bail!("MQTT topic_prefix 不能包含通配符: {prefix}");
        }
        Ok(Self {
            prefix: prefix.to_owned(),
        })
    }

    pub fn prefix(&self) -> &str {
        &self.prefix
    }

    /// 上行点位值 topic。
    pub fn point(&self, point_id: &str) -> Result<String> {
        validate_point_id(point_id)?;
        Ok(format!("{}/points/{point_id}", self.prefix))
    }

    /// 下行写入 topic。
    pub fn set(&self, point_id: &str) -> Result<String> {
        validate_point_id(point_id)?;
        Ok(format!("{}/set/{point_id}", self.prefix))
    }

    /// 下行订阅过滤器（单层通配，点位 ID 不含 `/` 因此正好匹配）。
    pub fn set_filter(&self) -> String {
        format!("{}/set/+", self.prefix)
    }

    /// 从下行 topic 解析点位 ID；不属于本前缀的 topic 返回 `None`。
    pub fn parse_set<'a>(&self, topic: &'a str) -> Option<&'a str> {
        topic
            .strip_prefix(self.prefix.as_str())?
            .strip_prefix("/set/")
            .filter(|id| !id.is_empty())
    }
}

#[cfg(test)]
mod tests {
    use super::{TopicMap, validate_point_id};

    #[test]
    fn prefix_is_trimmed_and_topics_are_separated() {
        let map = TopicMap::new(" dtsp/opcua/ ").expect("前缀应合法");
        assert_eq!(map.prefix(), "dtsp/opcua");
        assert_eq!(
            map.point("Process.Pressure").unwrap(),
            "dtsp/opcua/points/Process.Pressure"
        );
        assert_eq!(
            map.set("Process.Pressure").unwrap(),
            "dtsp/opcua/set/Process.Pressure"
        );
        assert_eq!(map.set_filter(), "dtsp/opcua/set/+");
    }

    #[test]
    fn parse_set_extracts_point_id_and_ignores_other_subtrees() {
        let map = TopicMap::new("dtsp/opcua").unwrap();
        assert_eq!(
            map.parse_set("dtsp/opcua/set/Process.Pressure"),
            Some("Process.Pressure")
        );
        // 上行值 topic 不能被当成写入指令。
        assert_eq!(map.parse_set("dtsp/opcua/points/Process.Pressure"), None);
        // 其他前缀/无 ID 都不匹配。
        assert_eq!(map.parse_set("other/set/X"), None);
        assert_eq!(map.parse_set("dtsp/opcua/set/"), None);
    }

    #[test]
    fn invalid_prefix_and_point_ids_are_rejected() {
        assert!(TopicMap::new("").is_err());
        assert!(TopicMap::new("a/+/b").is_err());
        assert!(TopicMap::new("a/#").is_err());
        assert!(TopicMap::new("ok").unwrap().point("A/B").is_err());
        assert!(validate_point_id("A+").is_err());
        assert!(validate_point_id("A#").is_err());
        assert!(validate_point_id("  ").is_err());
        assert!(validate_point_id("Process.Motor.Speed").is_ok());
    }
}
