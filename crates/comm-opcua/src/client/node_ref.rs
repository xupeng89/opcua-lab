//! 协议无关的节点引用：包装 async-opcua `NodeId`，供上层状态与命令保存。
//!
//! 适配层内部使用 `opcua::types::NodeId`；本类型只负责跨层携带节点标识、
//! 文本解析/格式化与字符串 NodeId 提取，不引入协议句柄或借用生命周期。
//! 跨服务器长期标识应使用 `namespace_uri + identifier`（见 `NamespaceScope`），
//! 不应长期保存裸 NamespaceIndex。

use std::{
    fmt,
    hash::{Hash, Hasher},
    ops::Deref,
    str::FromStr,
};

use opcua::types::{Identifier, NodeId, UAString};

/// 稳定的 OPC UA 节点引用。
#[derive(Clone)]
pub struct NodeRef(NodeId);

impl NodeRef {
    /// 命名空间内的数值 NodeId。
    #[must_use]
    pub fn numeric(namespace_index: u16, identifier: u32) -> Self {
        Self(NodeId::new(namespace_index, identifier))
    }

    /// ns=0 的标准数值 NodeId。
    #[must_use]
    pub fn ns0(identifier: u32) -> Self {
        Self(NodeId::new(0, identifier))
    }

    /// 命名空间内的字符串 NodeId。
    #[must_use]
    pub fn string(namespace_index: u16, identifier: &str) -> Self {
        Self(NodeId::new(namespace_index, UAString::from(identifier)))
    }

    /// 命名空间内的 Guid NodeId。
    #[must_use]
    pub fn guid(namespace_index: u16, guid: opcua::types::Guid) -> Self {
        Self(NodeId::new(namespace_index, guid))
    }

    /// 命名空间内的 ByteString NodeId。
    #[must_use]
    pub fn byte_string(namespace_index: u16, bytes: Vec<u8>) -> Self {
        Self(NodeId::new(
            namespace_index,
            opcua::types::ByteString::from(bytes),
        ))
    }

    /// 当前会话的命名空间索引。
    #[must_use]
    pub fn namespace_index(&self) -> u16 {
        self.0.namespace
    }

    /// 标识符。
    #[must_use]
    pub fn identifier(&self) -> &Identifier {
        &self.0.identifier
    }

    /// 数值标识符（仅 Numeric）。
    #[must_use]
    pub fn as_numeric_id(&self) -> Option<u32> {
        match self.0.identifier {
            Identifier::Numeric(value) => Some(value),
            _ => None,
        }
    }

    /// 字符串标识符（不含命名空间索引）；非字符串 NodeId 返回 `None`。
    #[must_use]
    pub fn as_string_id(&self) -> Option<String> {
        match &self.0.identifier {
            Identifier::String(value) => Some(value.to_string()),
            _ => None,
        }
    }

    /// 转为适配层内部使用的 `opcua::types::NodeId`。
    #[must_use]
    pub fn to_ua_node_id(&self) -> NodeId {
        self.0.clone()
    }

    /// 借用内部 `NodeId` 给底层适配函数使用。
    #[must_use]
    pub fn as_ua_node_id(&self) -> &NodeId {
        &self.0
    }

    /// 按内置 DataType 映射展示名。
    #[must_use]
    pub fn data_type_name(&self) -> &'static str {
        crate::mapping::builtin_data_type_name(&self.0).unwrap_or("Unknown")
    }

    /// 是否为标准节点（ns=0）。
    #[must_use]
    pub fn is_standard(&self) -> bool {
        self.0.namespace == 0
    }
}

impl Deref for NodeRef {
    type Target = NodeId;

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

impl PartialEq<NodeId> for NodeRef {
    fn eq(&self, other: &NodeId) -> bool {
        &self.0 == other
    }
}

impl PartialEq<NodeRef> for NodeId {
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
        text.parse::<NodeId>()
            .map(Self)
            .map_err(|error| error.to_string())
    }
}

impl From<NodeId> for NodeRef {
    fn from(node_id: NodeId) -> Self {
        Self(node_id)
    }
}

impl From<&NodeId> for NodeRef {
    fn from(node_id: &NodeId) -> Self {
        Self(node_id.clone())
    }
}

impl From<&NodeRef> for NodeRef {
    fn from(node_ref: &NodeRef) -> Self {
        node_ref.clone()
    }
}

impl From<NodeRef> for NodeId {
    fn from(node_ref: NodeRef) -> Self {
        node_ref.0
    }
}
