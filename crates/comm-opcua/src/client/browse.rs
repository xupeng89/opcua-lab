//! 地址空间浏览与点位发现。

use anyhow::{Context, Result};
use open62541::{DataType as _, ua};
use open62541_sys::{UA_NS0ID_HASPROPERTY, UA_NS0ID_HIERARCHICALREFERENCES};
use std::collections::{HashMap, HashSet};

use crate::client::attributes::{
    PointMetadata, read_access_level, read_data_type, read_point_metadata_with_data_type,
    read_user_access_level, read_value_rank,
};
use crate::client::handle::ClientHandle;
use crate::client::namespace::{NamespaceScope, strip_namespace_prefix};
use crate::client::node_ref::NodeRef;

/// 地址空间浏览的最大深度。
///
/// 点位发现与 TUI 树必须使用同一个上限：否则深于上限的点位会出现
/// 「能订阅、但界面树里看不到」的不一致。
pub const MAX_BROWSE_DEPTH: usize = 10;

/// 协议无关的节点类别（对应 OPC UA `NodeClass`），供展示层与上层逻辑使用。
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
    fn from_ua(class: &ua::NodeClass) -> Self {
        if *class == ua::NodeClass::OBJECT {
            Self::Object
        } else if *class == ua::NodeClass::VARIABLE {
            Self::Variable
        } else if *class == ua::NodeClass::METHOD {
            Self::Method
        } else if *class == ua::NodeClass::OBJECTTYPE {
            Self::ObjectType
        } else if *class == ua::NodeClass::VARIABLETYPE {
            Self::VariableType
        } else if *class == ua::NodeClass::REFERENCETYPE {
            Self::ReferenceType
        } else if *class == ua::NodeClass::DATATYPE {
            Self::DataType
        } else if *class == ua::NodeClass::VIEW {
            Self::View
        } else {
            Self::Unspecified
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

/// 浏览树中的一个节点；与 `data_source`/TUI 共享的数据结构。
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
    /// 点位元数据（Description / EngineeringUnits / PointKind / IoType + ns 索引）；仅变量有。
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

/// 递归发现 ObjectsFolder 下本命名空间内所有可读变量。
///
/// 返回「层级路径 → NodeId」，例如 `Plant.Line1.Temperature`；
/// 路径保证不同分支的同名点位不会互相覆盖。
pub async fn browse_objects(client: &ClientHandle, ns: u16) -> Result<HashMap<String, NodeRef>> {
    let scope = NamespaceScope::single(ns);
    browse_objects_scoped(client, &scope).await
}

/// 多命名空间发现：根层对象带 `alias#` 前缀，子层只拼普通名称。
pub async fn browse_objects_scoped(
    client: &ClientHandle,
    scope: &NamespaceScope,
) -> Result<HashMap<String, NodeRef>> {
    // 服务端业务对象层级上限按配置校验保证无环，这里用统一深度上限防御异常 Server。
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
            // 过滤当前用户不可读的节点：否则订阅会因 BadUserAccessDenied 整体失败。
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

async fn browse_all(
    client: &ClientHandle,
    node_id: &ua::NodeId,
) -> Result<Vec<ua::ReferenceDescription>> {
    let description = ua::BrowseDescription::default().with_node_id(node_id);

    let (mut references, mut continuation_point) = client.raw().browse(&description).await?;

    while let Some(point) = continuation_point {
        let mut results = client.raw().browse_next(&[point]).await?;

        let result = results.pop().context("BrowseNext 没有返回结果")?;

        let (next_references, next_point) = result?;

        references.extend(next_references);
        continuation_point = next_point;
    }

    Ok(references)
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

/// 多命名空间浏览：只保留 scope 声明的命名空间；根层节点按 `alias#` 命名。
pub async fn browse_tree_scoped(
    client: &ClientHandle,
    root: impl Into<NodeRef>,
    scope: &NamespaceScope,
    max_depth: usize,
) -> Result<Vec<BrowseNode>> {
    let root = root.into();
    // 保存待处理节点及其在树中的路径
    let mut stack = vec![(root.to_ua_node_id(), Vec::<usize>::new(), 0usize)];
    let mut roots = Vec::<BrowseNode>::new();
    let mut visited = HashSet::new();

    while let Some((node_id, parent_path, depth)) = stack.pop() {
        if !visited.insert(node_id.clone()) {
            continue;
        }

        if depth >= max_depth {
            continue;
        }

        let references = browse_all(client, &node_id).await?;

        // 找到当前父节点对应的 children
        let mut children = &mut roots;

        for &index in &parent_path {
            children = &mut children[index].children;
        }

        let mut pending = Vec::new();

        for reference in references {
            // HasProperty 是层级引用的子类型，默认 Browse 会把它带出来。Description /
            // EngineeringUnits / PointKind / IoType 等属性是点位附加信息（由 read_point_metadata
            // 单独读取），不是业务点位，不能进入发现树污染点位列表与订阅。
            if reference.reference_type_id() == &ua::NodeId::ns0(UA_NS0ID_HASPROPERTY) {
                continue;
            }

            let expanded = reference.node_id();

            if expanded.server_index() != 0 || !expanded.namespace_uri().is_null() {
                continue;
            }

            let child_id = expanded.node_id().clone();

            if !scope.contains(child_id.namespace_index()) {
                continue;
            }

            // 诊断子树通过固定 NodeId 读取，不进入业务点位发现/订阅。
            if child_id == ua::NodeId::string(scope.primary_index(), crate::DIAGNOSTICS_OBJECT_ID) {
                continue;
            }

            let node_class = NodeClass::from_ua(reference.node_class());

            let index = children.len();
            let root_level = depth == 0 && parent_path.is_empty();

            let data_type = if node_class.is_variable() {
                Some(read_data_type(client, &child_id).await?)
            } else {
                None
            };

            let access_level = if node_class.is_variable() {
                Some(read_access_level(client, &child_id).await?)
            } else {
                None
            };
            let user_access_level = if node_class.is_variable() {
                Some(read_user_access_level(client, &child_id).await?)
            } else {
                None
            };

            let value_rank = if node_class.is_variable() {
                Some(read_value_rank(client, &child_id).await?)
            } else {
                None
            };

            // 元数据是可选增强：读不到不影响节点发现本身。
            let metadata = if node_class.is_variable() {
                read_point_metadata_with_data_type(client, &child_id, data_type.as_ref())
                    .await
                    .ok()
            } else {
                None
            };

            let browse_name = scope
                .display_name(
                    child_id.namespace_index(),
                    &reference.browse_name().to_string(),
                    root_level,
                )
                .unwrap_or_else(|| {
                    strip_namespace_prefix(&reference.browse_name().to_string()).to_owned()
                });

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

            // View 也是浏览根：它的子节点由 Organizes 引用给出，必须继续下钻。
            if matches!(node_class, NodeClass::Object | NodeClass::View) {
                let mut path = parent_path.clone();
                path.push(index);

                pending.push((child_id, path, depth + 1));
            }
        }

        // 反向压栈，保持遍历顺序
        stack.extend(pending.into_iter().rev());
    }

    Ok(roots)
}

/// 层级路径解析结果：唯一命中，或服务可达但路径不存在/不唯一。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum PathResolution {
    Found(NodeRef),
    NotFound(String),
}

/// 通过 `TranslateBrowsePathsToNodeIds` 从 Objects 根按 `A.B.C` 路径解析唯一目标。
///
/// 服务调用本身失败（如断线）返回 `Err`；服务返回非 Good、无目标、多目标或远端目标
/// 归一为 [`PathResolution::NotFound`]，由调用方决定是否回退 Browse。
pub(crate) async fn translate_path(
    client: &ClientHandle,
    namespace_index: u16,
    segments: &[&str],
) -> Result<PathResolution> {
    if segments.is_empty() || segments.iter().any(|segment| segment.is_empty()) {
        return Ok(PathResolution::NotFound("路径为空或包含空段".into()));
    }
    if segments.len() > MAX_BROWSE_DEPTH {
        return Ok(PathResolution::NotFound(format!(
            "路径深度 {} 超过浏览上限 {MAX_BROWSE_DEPTH}",
            segments.len()
        )));
    }

    let elements = segments
        .iter()
        .map(|name| {
            ua::RelativePathElement::init()
                .with_reference_type_id(&ua::NodeId::ns0(UA_NS0ID_HIERARCHICALREFERENCES))
                .with_include_subtypes(true)
                .with_is_inverse(false)
                .with_target_name(&ua::QualifiedName::new(namespace_index, name))
        })
        .collect::<Vec<_>>();
    let relative_path = ua::RelativePath::init().with_elements(&elements);
    let browse_path = ua::BrowsePath::init()
        .with_starting_node(&ua::NodeId::numeric(0, 85))
        .with_relative_path(&relative_path);

    let mut results = client
        .raw()
        .translate_browse_paths_to_node_ids(&[browse_path])
        .await?;
    let Some(result) = results.pop() else {
        return Ok(PathResolution::NotFound(
            "TranslateBrowsePaths 未返回结果".into(),
        ));
    };
    if !result.status_code().is_good() {
        return Ok(PathResolution::NotFound(format!(
            "TranslateBrowsePaths 状态 {:?}",
            result.status_code()
        )));
    }
    let Some(targets) = result.targets() else {
        return Ok(PathResolution::NotFound(
            "TranslateBrowsePaths 未返回目标".into(),
        ));
    };
    let mut iter = targets.iter();
    let Some(target) = iter.next() else {
        return Ok(PathResolution::NotFound(
            "TranslateBrowsePaths 未返回目标".into(),
        ));
    };
    if iter.next().is_some() {
        return Ok(PathResolution::NotFound(
            "TranslateBrowsePaths 返回多个目标，无法唯一解析".into(),
        ));
    }
    let expanded = target.target_id();
    if expanded.server_index() != 0 || !expanded.namespace_uri().is_null() {
        return Ok(PathResolution::NotFound(
            "TranslateBrowsePaths 返回远端或带 URI 的目标".into(),
        ));
    }
    let node_id = expanded.node_id().clone();
    if node_id.namespace_index() != namespace_index {
        return Ok(PathResolution::NotFound(format!(
            "TranslateBrowsePaths 目标命名空间索引 {} 与期望 {namespace_index} 不一致",
            node_id.namespace_index()
        )));
    }
    Ok(PathResolution::Found(NodeRef::from(node_id)))
}

/// 回退 Browse：从 Objects 根逐层匹配 `A.B.C`，必须唯一命中。
///
/// 服务调用失败返回 `Err`；无匹配或多于一个匹配返回 [`PathResolution::NotFound`]。
pub(crate) async fn browse_path(
    client: &ClientHandle,
    namespace_index: u16,
    segments: &[&str],
) -> Result<PathResolution> {
    if segments.is_empty() || segments.iter().any(|segment| segment.is_empty()) {
        return Ok(PathResolution::NotFound("路径为空或包含空段".into()));
    }
    if segments.len() > MAX_BROWSE_DEPTH {
        return Ok(PathResolution::NotFound(format!(
            "路径深度 {} 超过浏览上限 {MAX_BROWSE_DEPTH}",
            segments.len()
        )));
    }

    let mut current = vec![ua::NodeId::numeric(0, 85)];
    for (depth, segment) in segments.iter().enumerate() {
        let mut next = HashSet::new();
        for parent in &current {
            for reference in browse_all(client, parent).await? {
                if reference.reference_type_id() == &ua::NodeId::ns0(UA_NS0ID_HASPROPERTY) {
                    continue;
                }
                let expanded = reference.node_id();
                if expanded.server_index() != 0 || !expanded.namespace_uri().is_null() {
                    continue;
                }
                let child_id = expanded.node_id().clone();
                if child_id.namespace_index() != namespace_index {
                    continue;
                }
                if strip_namespace_prefix(&reference.browse_name().to_string()) != *segment {
                    continue;
                }
                next.insert(child_id);
            }
        }
        if next.is_empty() {
            return Ok(PathResolution::NotFound(format!(
                "Browse 在第 {} 段未找到 {segment}",
                depth + 1
            )));
        }
        current = next.into_iter().collect();
    }

    if current.len() != 1 {
        return Ok(PathResolution::NotFound(format!(
            "Browse 返回 {} 个匹配节点，无法唯一解析",
            current.len()
        )));
    }
    match current.pop() {
        Some(node_id) => Ok(PathResolution::Found(NodeRef::from(node_id))),
        None => Ok(PathResolution::NotFound("Browse 未找到匹配节点".into())),
    }
}
