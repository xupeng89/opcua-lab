//! 跨协议点位映射表。
//!
//! OPC UA 用 `NodeId`、MQTT 用 topic、Modbus 用寄存器地址，但落到内部都是
//! “外部身份 ↔ 本地点位 ID”的一对一关系。本表只做索引与冲突判定，
//! 不解析任何协议格式，也不发起 IO，因此可以被各协议客户端共用。
//!
//! 两条不变量：
//! - 同一个外部节点不能映射到两个本地点位（回调不知道写哪个）；
//! - 同一个本地点位不能映射到两个外部节点（读值来源不唯一）。

use crate::{ExternalIdentity, PointError, RemotePointMapping};
use std::collections::HashMap;

/// 双向索引：本地点位 ↔ 外部节点。
#[derive(Debug, Default)]
pub struct PointRegistry {
    by_local: HashMap<String, RemotePointMapping>,
    by_external: HashMap<ExternalIdentity, String>,
}

impl PointRegistry {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// 插入映射；`local_id` 或外部身份重复时返回错误且不修改已有内容。
    pub fn insert(&mut self, mapping: RemotePointMapping) -> Result<(), PointError> {
        if let Some(existing) = self.by_local.get(mapping.local_id()) {
            return Err(PointError::MappingConflict(format!(
                "本地点位 {} 已映射到 {}，不能重复映射到 {}",
                mapping.local_id(),
                existing.external(),
                mapping.external(),
            )));
        }

        if let Some(existing) = self.by_external.get(mapping.external()) {
            return Err(PointError::MappingConflict(format!(
                "外部节点 {} 已映射到本地点位 {}，不能重复映射到 {}",
                mapping.external(),
                existing,
                mapping.local_id(),
            )));
        }

        self.by_external
            .insert(mapping.external().clone(), mapping.local_id().to_owned());
        self.by_local.insert(mapping.local_id().to_owned(), mapping);

        Ok(())
    }

    /// 订阅/发布回调使用：按外部身份反查本地点位 ID。
    #[must_use]
    pub fn local_for(&self, external: &ExternalIdentity) -> Option<&str> {
        self.by_external.get(external).map(String::as_str)
    }

    /// 按本地点位 ID 取外部身份（写入时定位目标节点）。
    #[must_use]
    pub fn external_for(&self, local_id: &str) -> Option<&ExternalIdentity> {
        self.by_local
            .get(local_id)
            .map(RemotePointMapping::external)
    }

    /// 遍历全部映射；协议层重建连接或批量发布时使用。
    pub fn mappings(&self) -> impl Iterator<Item = &RemotePointMapping> {
        self.by_local.values()
    }

    #[must_use]
    pub fn len(&self) -> usize {
        self.by_local.len()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.by_local.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn identity(identifier: &str) -> ExternalIdentity {
        ExternalIdentity::new("opc.tcp://127.0.0.1:4840", Some("urn:test"), identifier).unwrap()
    }

    #[test]
    fn reverse_lookup_by_external_identity() {
        let mut registry = PointRegistry::new();
        registry
            .insert(RemotePointMapping::new("temperature", identity("s=Temperature")).unwrap())
            .unwrap();

        assert_eq!(
            registry.local_for(&identity("s=Temperature")),
            Some("temperature")
        );
        assert_eq!(
            registry
                .external_for("temperature")
                .map(ExternalIdentity::identifier),
            Some("s=Temperature")
        );
        assert!(registry.local_for(&identity("s=Pressure")).is_none());
        assert_eq!(registry.mappings().count(), 1);
    }

    #[test]
    fn rejects_conflicting_mappings_without_partial_write() {
        let mut registry = PointRegistry::new();
        registry
            .insert(RemotePointMapping::new("temperature", identity("s=Temperature")).unwrap())
            .unwrap();

        let duplicate_local = RemotePointMapping::new("temperature", identity("s=Speed")).unwrap();
        assert!(matches!(
            registry.insert(duplicate_local),
            Err(PointError::MappingConflict(_))
        ));

        let duplicate_external =
            RemotePointMapping::new("temp_alias", identity("s=Temperature")).unwrap();
        assert!(matches!(
            registry.insert(duplicate_external),
            Err(PointError::MappingConflict(_))
        ));

        assert_eq!(registry.len(), 1);
        assert_eq!(
            registry
                .external_for("temperature")
                .map(ExternalIdentity::identifier),
            Some("s=Temperature")
        );
    }

    #[test]
    fn non_opcua_endpoint_and_missing_namespace_are_supported() {
        let mqtt = ExternalIdentity::new("mqtt://broker:1883", None::<String>, "plant/line1/temp")
            .unwrap();
        let mut registry = PointRegistry::new();
        registry
            .insert(RemotePointMapping::new("temp", mqtt.clone()).unwrap())
            .unwrap();
        assert_eq!(registry.local_for(&mqtt), Some("temp"));
    }
}
