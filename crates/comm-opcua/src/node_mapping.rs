//! 远程节点 ↔ 内部点位的映射层。
//!
//! 职责边界：本模块只做**身份换算与查表**，不发起网络请求、不写 `PointStore`。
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

/// 会话级 NodeId 转换器：绑定"目标 endpoint + 命名空间 URI + 运行时索引"。
///
/// 索引来自连接后的 NamespaceArray 解析结果，因此本类型不应跨会话复用——
/// 远端 Server 重启后索引可能变化。
pub struct NodeMapper {
    endpoint: String,
    namespace_uri: String,
    namespace_index: u16,
}

impl NodeMapper {
    pub fn new(
        endpoint: impl Into<String>,
        namespace_uri: impl Into<String>,
        namespace_index: u16,
    ) -> Self {
        Self {
            endpoint: endpoint.into(),
            namespace_uri: namespace_uri.into(),
            namespace_index,
        }
    }

    /// 本会话解析出的命名空间索引。
    pub fn namespace_index(&self) -> u16 {
        self.namespace_index
    }

    /// 把节点转成外部身份；节点若不在目标命名空间则报错（防止误映射到 ns=0 的标准节点）。
    pub fn identity(&self, node_id: &ua::NodeId) -> Result<ExternalIdentity> {
        anyhow::ensure!(
            node_id.namespace_index() == self.namespace_index,
            "节点 {node_id} 不属于命名空间 {}（当前索引 {}）",
            self.namespace_uri,
            self.namespace_index,
        );

        ExternalIdentity::new(
            &self.endpoint,
            Some(&self.namespace_uri),
            identifier_of(node_id)?,
        )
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

/// 映射表：双向索引，插入时拒绝冲突。
///
/// - 同一个外部节点不能映射到两个本地点位（订阅回调会不知该写哪个）；
/// - 同一个本地点位也不能映射到两个外部节点（读值来源不唯一）。
#[derive(Debug, Default)]
pub struct NodeMapping {
    by_local: HashMap<String, RemotePointMapping>,
    by_external: HashMap<ExternalIdentity, String>,
}

impl NodeMapping {
    pub fn new() -> Self {
        Self::default()
    }

    /// 插入映射；`local_id` 或外部身份重复时返回错误且不修改已有内容。
    pub fn insert(&mut self, mapping: RemotePointMapping) -> Result<()> {
        if let Some(existing) = self.by_local.get(mapping.local_id()) {
            anyhow::bail!(
                "本地点位 {} 已映射到 {}，不能重复映射到 {}",
                mapping.local_id(),
                existing.external(),
                mapping.external(),
            );
        }

        if let Some(existing) = self.by_external.get(mapping.external()) {
            anyhow::bail!(
                "外部节点 {} 已映射到本地点位 {}，不能重复映射到 {}",
                mapping.external(),
                existing,
                mapping.local_id(),
            );
        }

        self.by_external
            .insert(mapping.external().clone(), mapping.local_id().to_owned());
        self.by_local.insert(mapping.local_id().to_owned(), mapping);

        Ok(())
    }

    /// 订阅回调使用：按远端身份反查本地点位 ID。
    pub fn local_for(&self, external: &ExternalIdentity) -> Option<&str> {
        self.by_external.get(external).map(String::as_str)
    }

    /// 按本地点位 ID 取远端身份（写入/发布时定位目标节点）。
    pub fn external_for(&self, local_id: &str) -> Option<&ExternalIdentity> {
        self.by_local
            .get(local_id)
            .map(RemotePointMapping::external)
    }

    pub fn len(&self) -> usize {
        self.by_local.len()
    }

    pub fn is_empty(&self) -> bool {
        self.by_local.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
        let mut mapping = NodeMapping::new();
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
    fn rejects_conflicting_mappings() {
        let mapper = mapper();
        let mut mapping = NodeMapping::new();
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
