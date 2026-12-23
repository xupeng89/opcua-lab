//! 远程节点 ↔ 内部点位的映射层（async-opcua `NodeId` 版）。

use anyhow::{Context, Result};
use comm_core::{ExternalIdentity, RemotePointMapping};
use opcua::types::{Identifier, NodeId};
use std::collections::HashMap;

use crate::client::NamespaceScope;

/// 把 `NodeId` 的标识符部分规范化为字符串（不含 `ns=N;` 前缀）。
pub fn identifier_of(node_id: &NodeId) -> Result<String> {
    match &node_id.identifier {
        Identifier::Numeric(value) => Ok(format!("i={value}")),
        Identifier::String(value) => Ok(format!("s={value}")),
        Identifier::Guid(guid) => Ok(format!("g={guid}")),
        Identifier::ByteString(bytes) => {
            let bytes = bytes.as_ref();
            let mut hex = String::with_capacity(bytes.len() * 2);
            for byte in bytes {
                hex.push_str(&format!("{byte:02x}"));
            }
            Ok(format!("b={hex}"))
        }
    }
}

/// 会话级 NodeId 转换器：绑定「目标 endpoint + 命名空间索引→URI 映射」。
pub struct NodeMapper {
    endpoint: String,
    namespaces: HashMap<u16, String>,
    primary_index: u16,
}

impl NodeMapper {
    pub fn new(
        endpoint: impl Into<String>,
        namespace_uri: impl Into<String>,
        namespace_index: u16,
    ) -> Self {
        Self {
            endpoint: endpoint.into(),
            namespaces: HashMap::from([(namespace_index, namespace_uri.into())]),
            primary_index: namespace_index,
        }
    }

    pub fn from_scope(endpoint: impl Into<String>, scope: &NamespaceScope) -> Self {
        let namespaces = scope
            .bindings()
            .iter()
            .map(|binding| (binding.index, binding.uri.clone()))
            .collect();
        Self {
            endpoint: endpoint.into(),
            namespaces,
            primary_index: scope.primary_index(),
        }
    }

    pub fn namespace_index(&self) -> u16 {
        self.primary_index
    }

    pub fn namespaces(&self) -> &HashMap<u16, String> {
        &self.namespaces
    }

    pub fn identity(&self, node_id: &NodeId) -> Result<ExternalIdentity> {
        let index = node_id.namespace;
        let namespace_uri = self.namespaces.get(&index).with_context(|| {
            format!("节点 {node_id} 不属于命名空间（当前索引 {index} 未在已声明命名空间中）")
        })?;
        ExternalIdentity::new(&self.endpoint, Some(namespace_uri), identifier_of(node_id)?)
            .context("构造外部身份失败")
    }

    pub fn mapping(
        &self,
        local_id: impl Into<String>,
        node_id: &NodeId,
    ) -> Result<RemotePointMapping> {
        RemotePointMapping::new(local_id, self.identity(node_id)?).context("建立点位映射失败")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use opcua::types::{ByteString, Guid, UAString};

    fn mapper() -> NodeMapper {
        NodeMapper::new("opc.tcp://127.0.0.1:4840", "urn:test:ns", 2)
    }

    #[test]
    fn identifiers_cover_numeric_string_guid_and_bytes() {
        assert_eq!(identifier_of(&NodeId::new(2, 1001u32)).unwrap(), "i=1001");
        assert_eq!(
            identifier_of(&NodeId::new(2, UAString::from("Temperature"))).unwrap(),
            "s=Temperature"
        );
        let guid: Guid = "12345678-9abc-def0-0102-030405060708".parse().unwrap();
        assert_eq!(
            identifier_of(&NodeId::new(2, guid)).unwrap(),
            "g=12345678-9abc-def0-0102-030405060708"
        );
        assert_eq!(
            identifier_of(&NodeId::new(2, ByteString::from(vec![0x0a, 0xff]))).unwrap(),
            "b=0aff"
        );
    }

    #[test]
    fn identity_maps_namespace_uri_and_rejects_standard_nodes() {
        let mapper = mapper();
        let identity = mapper.identity(&NodeId::new(2, 1001u32)).unwrap();
        assert_eq!(identity.namespace_uri(), Some("urn:test:ns"));
        assert_eq!(identity.identifier(), "i=1001");
        assert!(mapper.identity(&NodeId::new(0, 2255u32)).is_err());
    }

    #[test]
    fn mapping_pairs_local_id_with_identity() {
        let mapping = mapper()
            .mapping("Temperature", &NodeId::new(2, 1001u32))
            .unwrap();
        assert_eq!(mapping.local_id(), "Temperature");
        assert_eq!(mapping.external().identifier(), "i=1001");
    }
}
