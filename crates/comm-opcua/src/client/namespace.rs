//! 多命名空间会话上下文：URI、运行时索引与发现键别名的绑定。
//!
//! 索引只对当前会话有效；重连后必须重新解析。发现键里的 `alias#` 前缀只在
//! 一个端点声明了多个命名空间时添加，单命名空间保持旧键不变。

use anyhow::{Result, ensure};
use comm_config::OpcuaConfig;
use std::collections::{HashMap, HashSet};

/// 一个已解析的命名空间绑定。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NamespaceBinding {
    pub uri: String,
    pub index: u16,
    pub alias: String,
}

/// 客户端一次会话内使用的命名空间集合。
#[derive(Debug, Clone)]
pub struct NamespaceScope {
    bindings: Vec<NamespaceBinding>,
    primary_index: u16,
}

impl NamespaceScope {
    /// 单命名空间作用域；用于兼容只解析一个索引的旧调用。
    pub fn single(namespace_index: u16) -> Self {
        Self {
            bindings: vec![NamespaceBinding {
                uri: String::new(),
                index: namespace_index,
                alias: String::new(),
            }],
            primary_index: namespace_index,
        }
    }

    /// 按配置里的 URI 顺序与解析出的索引构造；别名缺省取 URI 末段。
    pub fn new(
        namespace_uris: &[String],
        indices: &[u16],
        aliases: &HashMap<String, String>,
    ) -> Result<Self> {
        ensure!(!namespace_uris.is_empty(), "命名空间 URI 列表不能为空");
        ensure!(
            namespace_uris.len() == indices.len(),
            "命名空间 URI 数量与解析出的索引数量不一致"
        );

        let mut seen_indices = HashSet::new();
        let mut bindings = Vec::with_capacity(namespace_uris.len());
        for (uri, index) in namespace_uris.iter().zip(indices) {
            ensure!(
                seen_indices.insert(*index),
                "多个命名空间解析到了同一个索引 {index}"
            );
            let alias = aliases
                .get(uri)
                .cloned()
                .unwrap_or_else(|| OpcuaConfig::default_namespace_alias(uri));
            bindings.push(NamespaceBinding {
                uri: uri.clone(),
                index: *index,
                alias,
            });
        }

        Ok(Self {
            primary_index: bindings[0].index,
            bindings,
        })
    }

    /// 从连接配置与解析结果构造。
    pub fn from_config(opcua: &OpcuaConfig, indices: &[u16]) -> Result<Self> {
        Self::new(&opcua.namespace_uris, indices, &opcua.namespace_aliases)
    }

    /// 主命名空间索引（`namespace_uris[0]`）。
    pub fn primary_index(&self) -> u16 {
        self.primary_index
    }

    /// 是否声明了多个命名空间；只有此时发现键才加 `alias#`。
    pub fn is_multi(&self) -> bool {
        self.bindings.len() > 1
    }

    pub fn bindings(&self) -> &[NamespaceBinding] {
        &self.bindings
    }

    pub fn contains(&self, index: u16) -> bool {
        self.bindings.iter().any(|binding| binding.index == index)
    }

    pub fn uri_of(&self, index: u16) -> Option<&str> {
        self.bindings
            .iter()
            .find(|binding| binding.index == index)
            .map(|binding| binding.uri.as_str())
    }

    /// 按 NamespaceUri 查当前会话的 NamespaceIndex；URI 不在本 scope 中时返回 None。
    pub fn index_of(&self, uri: &str) -> Option<u16> {
        self.bindings
            .iter()
            .find(|binding| binding.uri == uri)
            .map(|binding| binding.index)
    }

    pub fn alias_of(&self, index: u16) -> Option<&str> {
        self.bindings
            .iter()
            .find(|binding| binding.index == index)
            .map(|binding| binding.alias.as_str())
    }

    /// 去掉本 scope 已知的 `alias#` 前缀；未知前缀（如节点名自带 `#`）保持原样。
    ///
    /// 只有多命名空间的根层发现键才会带别名前缀，单 ns 一律不改写名称。
    pub fn strip_alias_prefix<'a>(&self, name: &'a str) -> &'a str {
        if !self.is_multi() {
            return name;
        }
        for binding in &self.bindings {
            if binding.alias.is_empty() {
                continue;
            }
            if let Some(rest) = name.strip_prefix(binding.alias.as_str())
                && let Some(rest) = rest.strip_prefix('#')
            {
                return rest;
            }
        }
        name
    }

    /// 树/发现键的展示名：剥掉 `N:` 索引前缀；根层节点在多 ns 时加 `alias#`。
    pub fn display_name(&self, index: u16, browse_name: &str, root_level: bool) -> Option<String> {
        let alias = self.alias_of(index)?;
        // 单命名空间保留原始 `N:Name`，与旧 browse_tree 返回值完全一致。
        if !self.is_multi() {
            return Some(browse_name.to_owned());
        }
        let name = strip_namespace_prefix(browse_name);
        if root_level {
            Some(format!("{alias}#{name}"))
        } else {
            Some(name.to_owned())
        }
    }
}

/// 去掉 BrowseName 文本里的 `N:` 命名空间索前缀。
pub fn strip_namespace_prefix(name: &str) -> &str {
    let Some((prefix, rest)) = name.split_once(':') else {
        return name;
    };
    if !prefix.is_empty() && prefix.chars().all(|ch| ch.is_ascii_digit()) {
        rest
    } else {
        name
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn aliases(entries: &[(&str, &str)]) -> HashMap<String, String> {
        entries
            .iter()
            .map(|(uri, alias)| ((*uri).to_owned(), (*alias).to_owned()))
            .collect()
    }

    #[test]
    fn default_alias_is_uri_tail() {
        assert_eq!(
            OpcuaConfig::default_namespace_alias("urn:dtsp:opcua:lab"),
            "lab"
        );
        assert_eq!(
            OpcuaConfig::default_namespace_alias("http://example.com/plant/"),
            "plant"
        );
    }

    #[test]
    fn single_namespace_keeps_unqualified_names() {
        let scope =
            NamespaceScope::new(&["urn:dtsp:opcua:lab".into()], &[2], &HashMap::new()).unwrap();

        assert!(!scope.is_multi());
        assert_eq!(
            scope.display_name(2, "2:Process", true).as_deref(),
            Some("2:Process")
        );
    }

    #[test]
    fn multi_namespace_qualifies_only_root_level() {
        let scope = NamespaceScope::new(
            &["urn:dtsp:opcua:lab".into(), "urn:dtsp:opcua:demo".into()],
            &[2, 3],
            &aliases(&[("urn:dtsp:opcua:demo", "demons")]),
        )
        .unwrap();

        assert_eq!(
            scope.display_name(3, "3:Process", true).as_deref(),
            Some("demons#Process")
        );
        assert_eq!(
            scope.display_name(3, "3:Temperature", false).as_deref(),
            Some("Temperature")
        );
    }

    #[test]
    fn strip_alias_prefix_only_matches_declared_aliases() {
        let multi = NamespaceScope::new(
            &["urn:dtsp:opcua:lab".into(), "urn:dtsp:opcua:demo".into()],
            &[2, 3],
            &HashMap::new(),
        )
        .unwrap();
        assert_eq!(
            multi.strip_alias_prefix("lab#Process.Temperature"),
            "Process.Temperature"
        );
        assert_eq!(multi.strip_alias_prefix("demo#Temperature"), "Temperature");
        assert_eq!(
            multi.strip_alias_prefix("Process#Temperature"),
            "Process#Temperature"
        );
        assert_eq!(multi.strip_alias_prefix("Temperature"), "Temperature");

        let single =
            NamespaceScope::new(&["urn:dtsp:opcua:lab".into()], &[2], &HashMap::new()).unwrap();
        assert_eq!(
            single.strip_alias_prefix("lab#Temperature"),
            "lab#Temperature"
        );
    }

    #[test]
    fn index_of_maps_uri_to_current_index() {
        let scope = NamespaceScope::new(
            &["urn:dtsp:opcua:lab".into(), "urn:dtsp:opcua:demo".into()],
            &[3, 2],
            &HashMap::new(),
        )
        .unwrap();
        assert_eq!(scope.index_of("urn:dtsp:opcua:lab"), Some(3));
        assert_eq!(scope.index_of("urn:dtsp:opcua:demo"), Some(2));
        assert_eq!(scope.index_of("urn:missing"), None);
    }

    #[test]
    fn duplicate_runtime_index_is_rejected() {
        let error =
            NamespaceScope::new(&["urn:a".into(), "urn:b".into()], &[2, 2], &HashMap::new())
                .unwrap_err();

        assert!(error.to_string().contains("同一个索引"));
    }
}
