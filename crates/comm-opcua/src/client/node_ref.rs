//! 协议无关的节点引用：包装 open62541 `NodeId`，供上层状态与命令保存。
//!
//! 适配层内部仍直接使用 `ua::NodeId`；本类型只负责跨层携带节点标识、
//! 文本解析/格式化与字符串 NodeId 提取，不引入额外句柄或借用生命周期。

use std::{
    fmt,
    hash::{Hash, Hasher},
    ops::Deref,
    str::FromStr,
};

use open62541::ua;

/// 稳定的 OPC UA 节点引用；`Display` / `FromStr` 与 `ua::NodeId` 保持一致的文本格式。
#[derive(Clone)]
pub struct NodeRef(ua::NodeId);

impl NodeRef {
    /// 命名空间内的数值 NodeId。
    #[must_use]
    pub fn numeric(namespace_index: u16, identifier: u32) -> Self {
        Self(ua::NodeId::numeric(namespace_index, identifier))
    }

    /// ns=0 的标准数值 NodeId。
    #[must_use]
    pub fn ns0(identifier: u32) -> Self {
        Self(ua::NodeId::ns0(identifier))
    }

    /// 命名空间内的字符串 NodeId。
    #[must_use]
    pub fn string(namespace_index: u16, identifier: &str) -> Self {
        Self(ua::NodeId::string(namespace_index, identifier))
    }

    /// 当前会话的命名空间索引。
    #[must_use]
    pub fn namespace_index(&self) -> u16 {
        self.0.namespace_index()
    }

    /// 字符串标识符（不含命名空间索引）；非字符串 NodeId 返回 `None`。
    #[must_use]
    pub fn as_string_id(&self) -> Option<String> {
        self.0
            .as_string()
            .and_then(|(_, value)| value.as_str().map(str::to_owned))
    }

    /// 转为适配层内部使用的 `ua::NodeId`。
    #[must_use]
    pub fn to_ua_node_id(&self) -> ua::NodeId {
        self.0.clone()
    }

    /// 借用内部 `ua::NodeId` 给底层适配函数使用。
    #[must_use]
    pub fn as_ua_node_id(&self) -> &ua::NodeId {
        &self.0
    }

    /// 按内置 DataType 映射展示名，规则与原 `data_type_name` 保持一致。
    #[must_use]
    pub fn data_type_name(&self) -> &'static str {
        crate::common::conversion::data_type_name(&self.0)
    }
}

impl Deref for NodeRef {
    type Target = ua::NodeId;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl PartialEq for NodeRef {
    fn eq(&self, other: &Self) -> bool {
        self.0 == other.0
    }
}

impl Eq for NodeRef {}

impl PartialEq<ua::NodeId> for NodeRef {
    fn eq(&self, other: &ua::NodeId) -> bool {
        &self.0 == other
    }
}

impl PartialEq<NodeRef> for ua::NodeId {
    fn eq(&self, other: &NodeRef) -> bool {
        self == other.as_ua_node_id()
    }
}

impl Hash for NodeRef {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.0.hash(state);
    }
}

impl fmt::Display for NodeRef {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}

impl fmt::Debug for NodeRef {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Debug::fmt(&self.0, f)
    }
}

impl FromStr for NodeRef {
    type Err = String;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        text.parse::<ua::NodeId>()
            .map(Self)
            .map_err(|error| error.to_string())
    }
}

impl From<ua::NodeId> for NodeRef {
    fn from(node_id: ua::NodeId) -> Self {
        Self(node_id)
    }
}

impl From<&ua::NodeId> for NodeRef {
    fn from(node_id: &ua::NodeId) -> Self {
        Self(node_id.clone())
    }
}

impl From<&NodeRef> for NodeRef {
    fn from(node_ref: &NodeRef) -> Self {
        node_ref.clone()
    }
}

impl From<NodeRef> for ua::NodeId {
    fn from(node_ref: NodeRef) -> Self {
        node_ref.0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trips_text_and_extracts_string_identifier() {
        let text = NodeRef::string(2, "Process.Temperature");
        assert_eq!(text.to_string(), "ns=2;s=Process.Temperature");
        assert_eq!(text.as_string_id().as_deref(), Some("Process.Temperature"));
        assert_eq!(
            "ns=2;s=Process.Temperature".parse::<NodeRef>().unwrap(),
            text
        );

        let numeric = NodeRef::ns0(2259);
        assert_eq!(numeric.to_string(), "i=2259");
        assert_eq!(numeric.namespace_index(), 0);
        assert!(numeric.as_string_id().is_none());
        assert_eq!(
            "ns=3;i=42".parse::<NodeRef>().unwrap(),
            NodeRef::numeric(3, 42)
        );
        assert!("not-a-node".parse::<NodeRef>().is_err());
    }

    #[test]
    fn preserves_ua_equality_and_hash_semantics() {
        use std::collections::HashSet;

        let node = NodeRef::string(2, "Process.A");
        let raw = ua::NodeId::string(2, "Process.A");
        assert_eq!(node, raw);
        assert_eq!(node.to_ua_node_id(), raw);
        let mut set = HashSet::new();
        set.insert(node.clone());
        assert!(set.contains(&NodeRef::from(raw)));
    }
}
