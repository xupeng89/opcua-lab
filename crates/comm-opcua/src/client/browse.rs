//! 地址空间浏览与点位发现。

use anyhow::{Context, Result};
use opcua::types::{
    BrowseDescription, BrowseDirection, ExpandedNodeId, Identifier, NodeClass as UaNodeClass,
    NodeId, ReferenceDescription, ReferenceTypeId,
};
use std::collections::{HashMap, HashSet};

use crate::client::attributes::{
    PointMetadata, read_access_level, read_data_type, read_point_metadata_with_data_type,
    read_user_access_level, read_value_rank,
};
use crate::client::handle::ClientHandle;
use crate::client::namespace::{NamespaceScope, strip_namespace_prefix};
use crate::client::node_ref::NodeRef;

/// 地址空间浏览的最大深度。
pub const MAX_BROWSE_DEPTH: usize = 10;

/// 协议无关的节点类别。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NodeClass {
    Unspecified,
    Object,
    Variable,
    Method,
    ObjectType,
    VariableType,
    ReferenceType,
    DataType,
    View,
}

impl NodeClass {
    fn from_ua(class: UaNodeClass) -> Self {
        match class {
            UaNodeClass::Object => Self::Object,
            UaNodeClass::Variable => Self::Variable,
            UaNodeClass::Method => Self::Method,
            UaNodeClass::ObjectType => Self::ObjectType,
            UaNodeClass::VariableType => Self::VariableType,
            UaNodeClass::ReferenceType => Self::ReferenceType,
            UaNodeClass::DataType => Self::DataType,
            UaNodeClass::View => Self::View,
            _ => Self::Unspecified,
        }
    }

    #[must_use]
    pub fn is_method(self) -> bool {
        self == Self::Method
    }

    #[must_use]
    pub fn is_variable(self) -> bool {
        self == Self::Variable
    }
}

/// 浏览树中的一个节点。
#[derive(Debug, Clone)]
pub struct BrowseNode {
    pub node_id: NodeRef,
    pub browse_name: String,
    pub node_class: NodeClass,
    pub data_type: Option<NodeRef>,
    pub children: Vec<BrowseNode>,
    pub access_level: Option<u8>,
    pub user_access_level: Option<u8>,
    pub value_rank: Option<i32>,
    pub metadata: Option<PointMetadata>,
}

impl BrowseNode {
    #[must_use]
    pub fn is_method(&self) -> bool {
        self.node_class.is_method()
    }

    #[must_use]
    pub fn is_variable(&self) -> bool {
        self.node_class.is_variable()
    }
}

pub async fn browse_objects(client: &ClientHandle, ns: u16) -> Result<HashMap<String, NodeRef>> {
    let scope = NamespaceScope::single(ns);
    browse_objects_scoped(client, &scope).await
}

pub async fn browse_objects_scoped(
    client: &ClientHandle,
    scope: &NamespaceScope,
) -> Result<HashMap<String, NodeRef>> {
    let tree = browse_tree_scoped(client, NodeRef::ns0(85), scope, MAX_BROWSE_DEPTH).await?;
    let mut discovered = HashMap::new();
    collect_variables(&tree, "", &mut discovered);
    Ok(discovered)
}

fn collect_variables(
    nodes: &[BrowseNode],
    prefix: &str,
    discovered: &mut HashMap<String, NodeRef>,
) {
    for node in nodes {
        let name = strip_namespace_prefix(&node.browse_name);
        let path = if prefix.is_empty() {
            name.to_owned()
        } else {
            format!("{prefix}.{name}")
        };
        if node.is_variable() {
            if node
                .user_access_level
                .is_some_and(|level| level & 0x01 != 0)
            {
                discovered.insert(path, node.node_id.clone());
            }
        } else {
            collect_variables(&node.children, &path, discovered);
        }
    }
}

async fn browse_all(client: &ClientHandle, node_id: &NodeId) -> Result<Vec<ReferenceDescription>> {
    let description = BrowseDescription {
        node_id: node_id.clone(),
        browse_direction: BrowseDirection::Both,
        reference_type_id: ReferenceTypeId::References.into(),
        include_subtypes: true,
        node_class_mask: 0,
        result_mask: 0x3f,
    };
    let mut results = client
        .session()
        .browse(&[description], 0, None)
        .await
        .context("Browse 请求失败")?;
    let mut result = results.pop().context("Browse 未返回结果")?;
    if result.status_code.is_bad() {
        anyhow::bail!("Browse 返回 {}", result.status_code);
    }
    let mut references = result.references.take().unwrap_or_default();
    let mut point = result.continuation_point;
    while !point.is_null() {
        let mut next = client
            .session()
            .browse_next(false, &[point])
            .await
            .context("BrowseNext 请求失败")?;
        let mut next_result = next.pop().context("BrowseNext 未返回结果")?;
        if next_result.status_code.is_bad() {
            anyhow::bail!("BrowseNext 返回 {}", next_result.status_code);
        }
        references.extend(next_result.references.take().unwrap_or_default());
        point = next_result.continuation_point;
    }
    Ok(references)
}

/// 从给定根节点按 `a.b.c` 路径逐段匹配 BrowseName，返回唯一命中的节点。
///
/// 用于写队列重放前核对业务点位路径与稳定 NodeId 是否仍指向同一节点；
/// 某段未命中返回 `None`，命中多个节点返回错误。
pub(crate) async fn resolve_path_scoped(
    client: &ClientHandle,
    root: impl Into<NodeRef>,
    scope: &NamespaceScope,
    path: &str,
) -> Result<Option<NodeRef>> {
    let segments = path.split('.').collect::<Vec<_>>();
    if segments.is_empty() || segments.iter().any(|segment| segment.trim().is_empty()) {
        return Ok(None);
    }
    let mut current = root.into();
    for segment in segments {
        let mut found = Vec::new();
        for reference in browse_all(client, current.as_ua_node_id()).await? {
            if !reference.is_forward {
                continue;
            }
            let reference_type = &reference.reference_type_id;
            if reference_type.namespace == 0
                && reference_type.identifier
                    == Identifier::Numeric(ReferenceTypeId::HasProperty as u32)
            {
                continue;
            }
            let expanded: &ExpandedNodeId = &reference.node_id;
            if expanded.server_index != 0 || !expanded.namespace_uri.is_null() {
                continue;
            }
            let child_id = expanded.node_id.clone();
            if !scope.contains(child_id.namespace)
                || child_id == NodeId::new(scope.primary_index(), crate::DIAGNOSTICS_OBJECT_ID)
            {
                continue;
            }
            let raw_name: &str = reference.browse_name.name.as_ref();
            let stripped = strip_namespace_prefix(raw_name);
            if stripped == segment || raw_name == segment {
                let node = NodeRef::from(child_id);
                if !found.contains(&node) {
                    found.push(node);
                }
            }
        }
        match found.len() {
            0 => return Ok(None),
            1 => current = found.remove(0),
            _ => anyhow::bail!("点位路径段 {segment} 匹配到多个节点"),
        }
    }
    Ok(Some(current))
}

pub async fn browse_tree(
    client: &ClientHandle,
    root: impl Into<NodeRef>,
    namespace_index: u16,
    max_depth: usize,
) -> Result<Vec<BrowseNode>> {
    let scope = NamespaceScope::single(namespace_index);
    browse_tree_scoped(client, root, &scope, max_depth).await
}

pub async fn browse_tree_scoped(
    client: &ClientHandle,
    root: impl Into<NodeRef>,
    scope: &NamespaceScope,
    max_depth: usize,
) -> Result<Vec<BrowseNode>> {
    let root = root.into();
    let mut stack = vec![(root.to_ua_node_id(), Vec::<usize>::new(), 0usize)];
    let mut roots = Vec::<BrowseNode>::new();
    let mut visited = HashSet::new();

    while let Some((node_id, parent_path, depth)) = stack.pop() {
        if !visited.insert(node_id.clone()) || depth >= max_depth {
            continue;
        }
        let references = browse_all(client, &node_id).await?;
        let mut children = &mut roots;
        for &index in &parent_path {
            children = &mut children[index].children;
        }
        let mut pending = Vec::new();
        for reference in references {
            let reference_type = &reference.reference_type_id;
            if reference_type.namespace == 0
                && reference_type.identifier
                    == Identifier::Numeric(ReferenceTypeId::HasProperty as u32)
            {
                continue;
            }
            if !reference.is_forward {
                continue;
            }
            let expanded: &ExpandedNodeId = &reference.node_id;
            if expanded.server_index != 0 || !expanded.namespace_uri.is_null() {
                continue;
            }
            let child_id = expanded.node_id.clone();
            if !scope.contains(child_id.namespace) {
                continue;
            }
            if child_id == NodeId::new(scope.primary_index(), crate::DIAGNOSTICS_OBJECT_ID) {
                continue;
            }
            let node_class = NodeClass::from_ua(reference.node_class);
            let index = children.len();
            let root_level = depth == 0 && parent_path.is_empty();

            let data_type = if node_class.is_variable() {
                read_data_type(client, &child_id).await.ok()
            } else {
                None
            };
            let access_level = if node_class.is_variable() {
                read_access_level(client, &child_id).await.ok()
            } else {
                None
            };
            let user_access_level = if node_class.is_variable() {
                read_user_access_level(client, &child_id).await.ok()
            } else {
                None
            };
            let value_rank = if node_class.is_variable() {
                read_value_rank(client, &child_id).await.ok()
            } else {
                None
            };
            let metadata = if node_class.is_variable() {
                read_point_metadata_with_data_type(client, &child_id, data_type.as_ref())
                    .await
                    .ok()
            } else {
                None
            };
            let raw_name: &str = reference.browse_name.name.as_ref();
            let browse_name = scope
                .display_name(child_id.namespace, raw_name, root_level)
                .unwrap_or_else(|| strip_namespace_prefix(raw_name).to_owned());

            children.push(BrowseNode {
                node_id: NodeRef::from(child_id.clone()),
                browse_name,
                node_class,
                data_type,
                children: Vec::new(),
                access_level,
                user_access_level,
                value_rank,
                metadata,
            });
            if matches!(node_class, NodeClass::Object | NodeClass::View) {
                let mut path = parent_path.clone();
                path.push(index);
                pending.push((child_id, path, depth + 1));
            }
        }
        stack.extend(pending.into_iter().rev());
    }
    Ok(roots)
}
