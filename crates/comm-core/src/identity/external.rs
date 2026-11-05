//! 外部系统点位身份。
//!
//! 远程 OPC UA / MQTT 等外部系统中的节点身份，与 DTSP 内部点位 ID 是两套身份：
//! 内部 ID 是稳定的业务标识（如 `Temperature`），外部身份描述
//! "这个点位在哪个远端地址空间的哪个节点"。
//!
//! 三条约定：
//!
//! 1. `namespace_uri` 保存**命名空间 URI**，不保存 namespace index。
//!    远端 Server 重启或重建地址空间后索引可能变化，连接建立后需重新读取
//!    NamespaceArray 再解析。
//! 2. `identifier` 由协议层产出**规范形式**（如 OPC UA 的 `i=1001` / `s=Temperature`）。
//!    本模块不做任何协议解析，只做非空校验与首尾空白裁剪。
//! 3. 同一组 `(endpoint, namespace_uri, identifier)` 唯一定位一个外部节点；
//!    该类型实现 `Eq + Hash`，可直接作为 `HashMap` 的键反查本地点位。

use crate::error::PointError;

/// 外部系统中的一个节点身份。
///
/// 字段私有：只能经 [`ExternalIdentity::new`] 构造，保证"三段都不为空"这一不变量。
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct ExternalIdentity {
    endpoint: String,
    namespace_uri: Option<String>,
    identifier: String,
}

impl ExternalIdentity {
    /// 构造外部身份；`namespace_uri` 传 `None` 表示该外部系统不区分命名空间。
    ///
    /// 三段中的字符串会做首尾空白裁剪，裁剪后为空则返回
    /// [`PointError::InvalidValue`]——空身份无法定位任何节点。
    pub fn new(
        endpoint: impl Into<String>,
        namespace_uri: Option<impl Into<String>>,
        identifier: impl Into<String>,
    ) -> Result<Self, PointError> {
        let endpoint = trimmed_non_empty("endpoint", endpoint.into())?;
        let identifier = trimmed_non_empty("identifier", identifier.into())?;
        let namespace_uri = namespace_uri
            .map(|uri| trimmed_non_empty("namespace_uri", uri.into()))
            .transpose()?;

        Ok(Self {
            endpoint,
            namespace_uri,
            identifier,
        })
    }

    /// 外部系统地址，如 `opc.tcp://192.168.1.10:4840`。
    pub fn endpoint(&self) -> &str {
        &self.endpoint
    }

    /// 命名空间 URI，如 `urn:example:plant`；不区分命名空间时为 `None`。
    pub fn namespace_uri(&self) -> Option<&str> {
        self.namespace_uri.as_deref()
    }

    /// 外部节点标识符的规范形式，如 `i=1001`、`s=Temperature`。
    pub fn identifier(&self) -> &str {
        &self.identifier
    }
}

impl std::fmt::Display for ExternalIdentity {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match &self.namespace_uri {
            Some(uri) => write!(f, "{}[{}]{}", self.endpoint, uri, self.identifier),
            None => write!(f, "{}{}", self.endpoint, self.identifier),
        }
    }
}

/// 本地点位 ↔ 外部节点的一对一映射。
///
/// 由客户端发现/配置阶段产生，订阅回调据此把远端通知写回本地 `PointStore`。
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct RemotePointMapping {
    local_id: String,
    external: ExternalIdentity,
}

impl RemotePointMapping {
    /// 建立映射；`local_id` 不能为空。
    pub fn new(
        local_id: impl Into<String>,
        external: ExternalIdentity,
    ) -> Result<Self, PointError> {
        let local_id = trimmed_non_empty("local_id", local_id.into())?;

        Ok(Self { local_id, external })
    }

    /// DTSP 内部点位 ID。
    pub fn local_id(&self) -> &str {
        &self.local_id
    }

    /// 对应的外部节点身份。
    pub fn external(&self) -> &ExternalIdentity {
        &self.external
    }
}

fn trimmed_non_empty(field: &str, value: String) -> Result<String, PointError> {
    let value = value.trim();

    if value.is_empty() {
        return Err(PointError::InvalidValue(format!("{field} 不能为空")));
    }

    Ok(value.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    fn identity(identifier: &str) -> ExternalIdentity {
        ExternalIdentity::new(
            "opc.tcp://192.168.1.10:4840",
            Some("urn:example:plant"),
            identifier,
        )
        .expect("合法身份")
    }

    #[test]
    fn rejects_empty_parts() {
        assert!(ExternalIdentity::new(" ", Some("urn:a"), "s=A").is_err());
        assert!(ExternalIdentity::new("opc.tcp://a", Some("urn:a"), "  ").is_err());
        assert!(ExternalIdentity::new("opc.tcp://a", Some(" "), "i=1").is_err());
        assert!(RemotePointMapping::new("", identity("s=A")).is_err());
    }

    #[test]
    fn trims_and_keeps_uri_not_index() {
        let id = ExternalIdentity::new(" opc.tcp://a ", Some(" urn:a "), " s=A ").unwrap();

        assert_eq!(id.endpoint(), "opc.tcp://a");
        assert_eq!(id.namespace_uri(), Some("urn:a"));
        assert_eq!(id.identifier(), "s=A");
        // 索引是运行时下标，不属于身份。
        assert!(!id.to_string().contains("ns="));
    }

    #[test]
    fn namespace_is_optional() {
        let id = ExternalIdentity::new("mqtt://broker:1883", None::<String>, "plant/line1/temp")
            .unwrap();

        assert_eq!(id.namespace_uri(), None);
        assert_eq!(id.to_string(), "mqtt://broker:1883plant/line1/temp");
    }

    #[test]
    fn identity_is_hashable_for_reverse_lookup() {
        let mut by_external = HashMap::new();
        by_external.insert(identity("s=A"), "point-a");
        by_external.insert(identity("i=1001"), "point-b");

        assert_eq!(by_external.get(&identity("s=A")), Some(&"point-a"));
        assert_eq!(by_external.get(&identity("s=B")), None);
    }

    #[test]
    fn mapping_exposes_both_sides() {
        let mapping = RemotePointMapping::new(" Temperature ", identity("s=Temperature")).unwrap();

        assert_eq!(mapping.local_id(), "Temperature");
        assert_eq!(mapping.external().identifier(), "s=Temperature");
    }
}
