//! 远程节点 ↔ 内部点位的映射层。
//!
//! 职责边界：本模块只做 **`ua::NodeId` → [`ExternalIdentity`] 的身份换算**，
//! 不发起网络请求、不写 `PointStore`；双向映射表由
//! [`comm_core::PointRegistry`] 提供，可与其它协议共用。
//! 连接建立后先解析出目标命名空间的运行时索引，再用它构造 [`NodeMapper`]；
//! 发现/订阅回调据此把 `ua::NodeId` 转成 [`ExternalIdentity`]，再反查本地点位。
//!
//! identifier 规范形式（与 OPC UA 文本格式一致，bytes 用 hex 便于排障）：
//!
//! | NodeId 类型 | identifier |
//! | --- | --- |
//! | Numeric | `i=1001` |
//! | String | `s=Temperature` |
//! | Guid | `g=xxxxxxxx-xxxx-xxxx-xxxx-xxxxxxxxxxxx` |
//! | ByteString | `b=<小写 hex>` |
//!
//! 这里**不写 `ns=N;` 前缀**：命名空间由 [`ExternalIdentity::namespace_uri`] 表达，
//! 索引只是当前会话的运行时下标。

use anyhow::{Context, Result};
use comm_core::{ExternalIdentity, RemotePointMapping};
use open62541::ua;
use std::collections::HashMap;

use crate::client::NamespaceScope;

/// 把 `ua::NodeId` 的标识符部分规范化为字符串（不含 `ns=N;` 前缀）。
pub fn identifier_of(node_id: &ua::NodeId) -> Result<String> {
    if let Some((_, numeric)) = node_id.as_numeric() {
        return Ok(format!("i={numeric}"));
    }

    if let Some((_, value)) = node_id.as_string() {
        let value = value.as_str().context("字符串 NodeId 内容不可读")?;
        return Ok(format!("s={value}"));
    }

    if let Some((_, guid)) = node_id.as_guid() {
        let data4 = guid.data4();
        return Ok(format!(
            "g={:08x}-{:04x}-{:04x}-{:02x}{:02x}-{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}",
            guid.data1(),
            guid.data2(),
            guid.data3(),
            data4[0],
            data4[1],
            data4[2],
            data4[3],
            data4[4],
            data4[5],
            data4[6],
            data4[7],
        ));
    }

    if let Some((_, bytes)) = node_id.as_byte_string() {
        let bytes = bytes.as_bytes().context("ByteString NodeId 内容不可读")?;
        let mut hex = String::with_capacity(bytes.len() * 2);
        for byte in bytes {
            hex.push_str(&format!("{byte:02x}"));
        }
        return Ok(format!("b={hex}"));
    }

    anyhow::bail!("不支持的 NodeId 类型: {node_id}")
}

/// 会话级 NodeId 转换器：绑定"目标 endpoint + 命名空间索引→URI 映射"。
///
/// 索引来自连接后的 NamespaceArray 解析结果，因此本类型不应跨会话复用——
/// 远端 Server 重启或调换命名空间顺序后索引可能变化，必须重新解析。
pub struct NodeMapper {
    endpoint: String,
    namespaces: HashMap<u16, String>,
    primary_index: u16,
}

impl NodeMapper {
    /// 单命名空间兼容构造：保留旧调用与单 ns 行为。
    pub fn new(
        endpoint: impl Into<String>,
        namespace_uri: impl Into<String>,
        namespace_index: u16,
    ) -> Self {
        let endpoint = endpoint.into();
        let namespace_uri = namespace_uri.into();
        Self {
            endpoint,
            namespaces: HashMap::from([(namespace_index, namespace_uri)]),
            primary_index: namespace_index,
        }
    }

    /// 由已解析的多命名空间作用域构造。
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

    /// 主命名空间索引。
    pub fn namespace_index(&self) -> u16 {
        self.primary_index
    }

    /// 当前会话声明的全部命名空间。
    pub fn namespaces(&self) -> &HashMap<u16, String> {
        &self.namespaces
    }

    /// 把节点转成外部身份；节点若不在已声明命名空间则报错（防止误映射到 ns=0 的标准节点）。
    pub fn identity(&self, node_id: &ua::NodeId) -> Result<ExternalIdentity> {
        let index = node_id.namespace_index();
        let namespace_uri = self.namespaces.get(&index).with_context(|| {
            format!("节点 {node_id} 不属于命名空间（当前索引 {index} 未在已声明命名空间中）")
        })?;

        ExternalIdentity::new(&self.endpoint, Some(namespace_uri), identifier_of(node_id)?)
            .context("构造外部身份失败")
    }

    /// 建立"本地点位 → 远程节点"映射。
    pub fn mapping(
        &self,
        local_id: impl Into<String>,
        node_id: &ua::NodeId,
    ) -> Result<RemotePointMapping> {
        RemotePointMapping::new(local_id, self.identity(node_id)?).context("建立点位映射失败")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use comm_core::PointRegistry;

    fn mapper() -> NodeMapper {
        NodeMapper::new("opc.tcp://127.0.0.1:4840", "urn:dtsp:opcua:lab", 2)
    }

    #[test]
    fn identifier_covers_all_node_id_types() {
        assert_eq!(
            identifier_of(&ua::NodeId::numeric(2, 1001)).unwrap(),
            "i=1001"
        );
        assert_eq!(
            identifier_of(&ua::NodeId::string(2, "Temperature")).unwrap(),
            "s=Temperature"
        );

        let guid = ua::NodeId::guid(
            2,
            ua::Guid::new(0x1234_5678, 0x9abc, 0xdef0, [1, 2, 3, 4, 5, 6, 7, 8]),
        );
        assert_eq!(
            identifier_of(&guid).unwrap(),
            "g=12345678-9abc-def0-0102-030405060708"
        );

        let bytes = ua::NodeId::byte_string(2, &[0x0a, 0xff]);
        assert_eq!(identifier_of(&bytes).unwrap(), "b=0aff");
    }

    #[test]
    fn identifier_has_no_namespace_prefix() {
        let id = identifier_of(&ua::NodeId::string(7, "Speed")).unwrap();

        assert_eq!(id, "s=Speed");
        assert!(!id.contains("ns="));
    }

    #[test]
    fn rejects_node_from_other_namespace() {
        let error = mapper().identity(&ua::NodeId::ns0(2255)).unwrap_err();

        assert!(error.to_string().contains("不属于命名空间"));
    }

    #[test]
    fn maps_each_declared_namespace_to_its_uri() {
        let scope = NamespaceScope::new(
            &["urn:dtsp:opcua:lab".into(), "urn:dtsp:opcua:demo".into()],
            &[2, 5],
            &HashMap::new(),
        )
        .unwrap();
        let mapper = NodeMapper::from_scope("opc.tcp://127.0.0.1:4840", &scope);

        let lab = mapper
            .identity(&ua::NodeId::string(2, "Temperature"))
            .unwrap();
        let demo = mapper
            .identity(&ua::NodeId::string(5, "Temperature"))
            .unwrap();

        assert_eq!(lab.namespace_uri(), Some("urn:dtsp:opcua:lab"));
        assert_eq!(demo.namespace_uri(), Some("urn:dtsp:opcua:demo"));
    }

    #[test]
    fn builds_identity_and_mapping() {
        let identity = mapper()
            .identity(&ua::NodeId::string(2, "Temperature"))
            .unwrap();

        assert_eq!(identity.endpoint(), "opc.tcp://127.0.0.1:4840");
        assert_eq!(identity.namespace_uri(), Some("urn:dtsp:opcua:lab"));
        assert_eq!(identity.identifier(), "s=Temperature");

        let mapping = mapper()
            .mapping("temperature", &ua::NodeId::numeric(2, 1001))
            .unwrap();
        assert_eq!(mapping.local_id(), "temperature");
        assert_eq!(mapping.external().identifier(), "i=1001");
    }

    #[test]
    fn reverse_lookup_by_external_identity() {
        let mapper = mapper();
        let mut mapping = PointRegistry::new();
        mapping
            .insert(
                mapper
                    .mapping("temperature", &ua::NodeId::string(2, "Temperature"))
                    .unwrap(),
            )
            .unwrap();

        let probe = mapper
            .identity(&ua::NodeId::string(2, "Temperature"))
            .unwrap();

        assert_eq!(mapping.local_for(&probe), Some("temperature"));
        assert_eq!(
            mapping.external_for("temperature").map(|e| e.identifier()),
            Some("s=Temperature")
        );
        assert!(
            mapping
                .local_for(&mapper.identity(&ua::NodeId::string(2, "Pressure")).unwrap())
                .is_none()
        );
        assert_eq!(mapping.len(), 1);
        assert!(!mapping.is_empty());
    }

    #[test]
    fn rejects_duplicate_local_mapping() {
        let mapper = mapper();
        let mut mapping = PointRegistry::new();
        let temperature = mapper
            .mapping("temperature", &ua::NodeId::string(2, "Temperature"))
            .unwrap();
        mapping.insert(temperature).unwrap();

        // 同一本地点位映射到第二个远端节点。
        let duplicate_local = mapper
            .mapping("temperature", &ua::NodeId::string(2, "Speed"))
            .unwrap();
        assert!(mapping.insert(duplicate_local).is_err());

        // 同一远端节点映射到第二个本地点位。
        let duplicate_external = mapper
            .mapping("temp_alias", &ua::NodeId::string(2, "Temperature"))
            .unwrap();
        assert!(mapping.insert(duplicate_external).is_err());

        // 冲突被拒绝后，原映射仍然可用。
        assert_eq!(mapping.len(), 1);
        assert_eq!(
            mapping.external_for("temperature").map(|e| e.identifier()),
            Some("s=Temperature")
        );
    }
}
