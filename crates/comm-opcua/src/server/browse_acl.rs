//! 服务端 Browse / BrowseNext 按会话角色裁剪受限节点引用。
//!
//! async-opcua 默认的 [`InMemoryNodeManager`] 在 `browse` 中直接遍历地址空间引用，
//! 不会按 `AuthManager::effective_user_access_level` 过滤。这里用自定义
//! [`NodeManager`] 包装 `InMemoryNodeManager`：除 `browse` 外的服务全部转发给上游，
//! `browse` 复用同一个 `AddressSpace`，先校验被浏览节点的可见性，再对每条引用目标
//! 调用 `effective_user_access_level(CURRENT_READ)` 逐条过滤。续页由自定义
//! continuation point 保存已过滤的引用队列，因此 BrowseNext 的每一页同样不会泄露
//! 受限节点的 NodeId / BrowseName。
//!
//! 不使用上游 [`BrowseNode`] 的 `references` 字段做后置过滤：该字段不对外暴露删除
//! 或遍历接口，无法在公开 API 下安全裁剪已加入的引用；因此在包装层自行生成引用描述
//! 并通过公开的 `BrowseNode::add` / `add_unchecked` / continuation point API 输出。

use std::{
    collections::{HashSet, VecDeque},
    sync::Arc,
};

use async_trait::async_trait;
use opcua::{
    core::sync::RwLock as UaRwLock,
    nodes::{DefaultTypeTree, TypeTree},
    server::{
        CreateMonitoredItem,
        address_space::{AccessLevel, AddressSpace, NodeType, ReferenceDirection},
        diagnostics::NamespaceMetadata,
        node_manager::{
            AddNodeItem, AddReferenceItem, AddReferenceResult, BrowseNode, BrowsePathItem,
            DeleteNodeItem, DeleteReferenceItem, DynNodeManager, ExternalReference,
            ExternalReferenceRequest, HistoryNode, HistoryUpdateNode, MethodCall, MonitoredItemRef,
            MonitoredItemUpdateRef, NodeManager, NodeManagerBuilder, QueryRequest, ReadNode,
            RegisterNodeItem, RequestContext, ServerContext, WriteNode,
            memory::InMemoryNodeManagerBuilder,
        },
    },
    types::{
        BrowseDescriptionResultMask, BrowseDirection, ExpandedNodeId, MonitoringMode, NodeClass,
        NodeId, ReadAnnotationDataDetails, ReadAtTimeDetails, ReadEventDetails,
        ReadProcessedDetails, ReadRawModifiedDetails, ReferenceDescription, ReferenceTypeId,
        StatusCode, TimestampsToReturn,
    },
};

use crate::server::node_manager::{LabNodeManager, LabNodeManagerBuilder};

/// 单个 Browse 请求中被过滤后尚未输出的引用队列。
///
/// 引用在首次 Browse 时已经按会话角色筛选过，续页只需按 `requested_max_references`
/// 逐条弹出，不会再次接触受限节点。
#[derive(Default)]
struct RoleBrowseContinuationPoint {
    nodes: VecDeque<ReferenceDescription>,
}

/// 包装 `InMemoryNodeManager`，在公开 `NodeManager` 扩展点上实现 Browse ACL。
pub(crate) struct RoleFilteredNodeManager {
    inner: Arc<LabNodeManager>,
    address_space: Arc<UaRwLock<AddressSpace>>,
    namespaces: HashSet<u16>,
}

impl RoleFilteredNodeManager {
    /// 返回被包装的 `InMemoryNodeManager`，供生命周期层填充地址空间与热更新属性。
    pub(crate) fn in_memory(&self) -> Arc<LabNodeManager> {
        self.inner.clone()
    }

    fn can_browse_node(context: &RequestContext, node_id: &NodeId) -> bool {
        context
            .authenticator
            .effective_user_access_level(&context.token, AccessLevel::CURRENT_READ, node_id)
            .contains(AccessLevel::CURRENT_READ)
    }

    fn reference_description(
        space: &AddressSpace,
        type_tree: &dyn TypeTree,
        target_node: &NodeType,
        result_mask: BrowseDescriptionResultMask,
        reference_type: &NodeId,
        direction: ReferenceDirection,
    ) -> ReferenceDescription {
        let node_ref = target_node.as_node();
        let target_node_id = node_ref.node_id().clone();
        let type_definition =
            if result_mask.contains(BrowseDescriptionResultMask::RESULT_MASK_TYPE_DEFINITION) {
                match node_ref.node_class() {
                    NodeClass::Object | NodeClass::Variable => {
                        let mut type_defs = space.find_references(
                            &target_node_id,
                            Some((ReferenceTypeId::HasTypeDefinition, false)),
                            type_tree,
                            BrowseDirection::Forward,
                        );
                        type_defs
                            .next()
                            .map(|reference| ExpandedNodeId::new(reference.target_node.clone()))
                            .unwrap_or_else(ExpandedNodeId::null)
                    }
                    _ => ExpandedNodeId::null(),
                }
            } else {
                ExpandedNodeId::null()
            };

        ReferenceDescription {
            reference_type_id: reference_type.clone(),
            is_forward: matches!(direction, ReferenceDirection::Forward),
            node_id: ExpandedNodeId::new(target_node_id),
            browse_name: node_ref.browse_name().clone(),
            display_name: node_ref.display_name().clone(),
            node_class: node_ref.node_class(),
            type_definition,
        }
    }

    fn translate_browse_paths(
        address_space: &AddressSpace,
        type_tree: &dyn TypeTree,
        context: &RequestContext,
        namespaces: &HashSet<u16>,
        item: &mut BrowsePathItem,
    ) {
        if !Self::can_browse_node(context, item.node_id()) {
            item.set_status(StatusCode::BadUserAccessDenied);
            return;
        }
        if let Some(name) = item.unmatched_browse_name() {
            let is_full_match = address_space
                .find_node(item.node_id())
                .is_some_and(|node| name.is_null() || node.as_node().browse_name() == name);
            if !is_full_match {
                return;
            }
            item.set_browse_name_matched(context.current_node_manager_index);
        }

        let mut matching_nodes = HashSet::new();
        matching_nodes.insert(item.node_id());
        let mut next_matching_nodes = HashSet::new();
        let mut results = Vec::new();

        let mut depth = 0;
        for element in item.path() {
            depth += 1;
            for node_id in matching_nodes.drain() {
                let reference_filter = if element.reference_type_id.is_null() {
                    None
                } else {
                    Some((element.reference_type_id.clone(), element.include_subtypes))
                };

                for reference in address_space.find_references(
                    node_id,
                    reference_filter,
                    type_tree,
                    if element.is_inverse {
                        BrowseDirection::Inverse
                    } else {
                        BrowseDirection::Forward
                    },
                ) {
                    if !Self::can_browse_node(context, reference.target_node) {
                        continue;
                    }
                    if next_matching_nodes.contains(reference.target_node) {
                        continue;
                    }
                    let Some(target_node) = address_space.find_node(reference.target_node) else {
                        if !namespaces.contains(&reference.target_node.namespace) {
                            results.push((
                                reference.target_node,
                                depth,
                                Some(element.target_name.clone()),
                            ));
                        }
                        continue;
                    };
                    if element.target_name.is_null()
                        || target_node.as_node().browse_name() == &element.target_name
                    {
                        next_matching_nodes.insert(reference.target_node);
                        results.push((reference.target_node, depth, None));
                    }
                }
            }
            std::mem::swap(&mut matching_nodes, &mut next_matching_nodes);
        }

        for result in results {
            item.add_element(result.0.clone(), result.1, result.2);
        }
    }

    fn browse_node(
        address_space: &AddressSpace,
        type_tree: &dyn TypeTree,
        context: &RequestContext,
        node: &mut BrowseNode,
        namespaces: &HashSet<u16>,
    ) {
        let reference_type_id = if node.reference_type_id().is_null() {
            None
        } else if let Ok(reference_type_id) = node.reference_type_id().as_reference_type_id() {
            Some((reference_type_id, node.include_subtypes()))
        } else {
            None
        };

        let mut continuation_point = RoleBrowseContinuationPoint::default();
        let source_node_id = node.node_id().clone();

        for reference in address_space.find_references(
            &source_node_id,
            reference_type_id,
            type_tree,
            node.browse_direction(),
        ) {
            if reference.target_node.is_null() {
                continue;
            }
            let Some(target_node) = address_space.find_node(reference.target_node) else {
                if namespaces.contains(&reference.target_node.namespace) {
                    continue;
                }
                if Self::can_browse_node(context, reference.target_node) {
                    node.push_external_reference(ExternalReference::new(
                        ExpandedNodeId::new(reference.target_node.clone()),
                        reference.reference_type.clone(),
                        reference.direction,
                    ));
                }
                continue;
            };

            let target_node_id = target_node.as_node().node_id();
            if !Self::can_browse_node(context, target_node_id) {
                continue;
            }
            let reference_description = Self::reference_description(
                address_space,
                type_tree,
                target_node,
                node.result_mask(),
                reference.reference_type,
                reference.direction,
            );
            if let AddReferenceResult::Full(overflow) = node.add(type_tree, reference_description) {
                continuation_point.nodes.push_back(overflow);
            }
        }

        if !continuation_point.nodes.is_empty() {
            node.set_next_continuation_point(Box::new(continuation_point));
        }
    }
}

#[async_trait]
impl NodeManager for RoleFilteredNodeManager {
    fn owns_node(&self, id: &NodeId) -> bool {
        self.inner.owns_node(id)
    }

    fn name(&self) -> &str {
        self.inner.name()
    }

    fn owns_server_events(&self) -> bool {
        self.inner.owns_server_events()
    }

    fn handle_new_node(&self, parent_id: &ExpandedNodeId) -> bool {
        self.inner.handle_new_node(parent_id)
    }

    fn namespaces_for_user(&self, context: &RequestContext) -> Vec<NamespaceMetadata> {
        self.inner.namespaces_for_user(context)
    }

    async fn init(&self, type_tree: &mut DefaultTypeTree, context: ServerContext) {
        self.inner.init(type_tree, context).await;
    }

    async fn resolve_external_references(
        &self,
        context: &RequestContext,
        items: &mut [&mut ExternalReferenceRequest],
    ) {
        self.inner.resolve_external_references(context, items).await;
    }

    async fn read(
        &self,
        context: &RequestContext,
        max_age: f64,
        timestamps_to_return: TimestampsToReturn,
        nodes_to_read: &mut [&mut ReadNode],
    ) -> Result<(), StatusCode> {
        self.inner
            .read(context, max_age, timestamps_to_return, nodes_to_read)
            .await
    }

    async fn history_read_raw_modified(
        &self,
        context: &RequestContext,
        details: &ReadRawModifiedDetails,
        nodes: &mut [&mut HistoryNode],
        timestamps_to_return: TimestampsToReturn,
    ) -> Result<(), StatusCode> {
        self.inner
            .history_read_raw_modified(context, details, nodes, timestamps_to_return)
            .await
    }

    async fn history_read_processed(
        &self,
        context: &RequestContext,
        details: &ReadProcessedDetails,
        nodes: &mut [&mut HistoryNode],
        timestamps_to_return: TimestampsToReturn,
    ) -> Result<(), StatusCode> {
        self.inner
            .history_read_processed(context, details, nodes, timestamps_to_return)
            .await
    }

    async fn history_read_at_time(
        &self,
        context: &RequestContext,
        details: &ReadAtTimeDetails,
        nodes: &mut [&mut HistoryNode],
        timestamps_to_return: TimestampsToReturn,
    ) -> Result<(), StatusCode> {
        self.inner
            .history_read_at_time(context, details, nodes, timestamps_to_return)
            .await
    }

    async fn history_read_events(
        &self,
        context: &RequestContext,
        details: &ReadEventDetails,
        nodes: &mut [&mut HistoryNode],
        timestamps_to_return: TimestampsToReturn,
    ) -> Result<(), StatusCode> {
        self.inner
            .history_read_events(context, details, nodes, timestamps_to_return)
            .await
    }

    async fn history_read_annotations(
        &self,
        context: &RequestContext,
        details: &ReadAnnotationDataDetails,
        nodes: &mut [&mut HistoryNode],
        timestamps_to_return: TimestampsToReturn,
    ) -> Result<(), StatusCode> {
        self.inner
            .history_read_annotations(context, details, nodes, timestamps_to_return)
            .await
    }

    async fn write(
        &self,
        context: &RequestContext,
        nodes_to_write: &mut [&mut WriteNode],
    ) -> Result<(), StatusCode> {
        self.inner.write(context, nodes_to_write).await
    }

    async fn history_update(
        &self,
        context: &RequestContext,
        nodes: &mut [&mut HistoryUpdateNode],
    ) -> Result<(), StatusCode> {
        self.inner.history_update(context, nodes).await
    }

    async fn browse(
        &self,
        context: &RequestContext,
        nodes_to_browse: &mut [BrowseNode],
    ) -> Result<(), StatusCode> {
        let address_space = self.address_space.read();
        let type_tree = context.type_tree.read();

        for node in nodes_to_browse.iter_mut() {
            if node.node_id().is_null() {
                continue;
            }

            if let Some(mut point) = node.take_continuation_point::<RoleBrowseContinuationPoint>() {
                node.set_status(StatusCode::Good);
                while node.remaining() > 0 {
                    let Some(reference) = point.nodes.pop_front() else {
                        break;
                    };
                    node.add_unchecked(reference);
                }
                if !point.nodes.is_empty() {
                    node.set_next_continuation_point(point);
                }
                continue;
            }

            let source_node_id = node.node_id().clone();
            if address_space.node_exists(&source_node_id) {
                if !Self::can_browse_node(context, &source_node_id) {
                    node.set_status(StatusCode::BadUserAccessDenied);
                    continue;
                }
                node.set_status(StatusCode::Good);
            }
            Self::browse_node(&address_space, &*type_tree, context, node, &self.namespaces);
        }

        Ok(())
    }

    async fn translate_browse_paths_to_node_ids(
        &self,
        context: &RequestContext,
        nodes: &mut [&mut BrowsePathItem],
    ) -> Result<(), StatusCode> {
        let address_space = self.address_space.read();
        let type_tree = context.type_tree.read();
        for node in nodes {
            Self::translate_browse_paths(
                &address_space,
                &*type_tree,
                context,
                &self.namespaces,
                node,
            );
        }
        Ok(())
    }

    async fn register_nodes(
        &self,
        context: &RequestContext,
        nodes: &mut [&mut RegisterNodeItem],
    ) -> Result<(), StatusCode> {
        self.inner.register_nodes(context, nodes).await
    }

    async fn unregister_nodes(
        &self,
        context: &RequestContext,
        nodes: &[&NodeId],
    ) -> Result<(), StatusCode> {
        self.inner.unregister_nodes(context, nodes).await
    }

    async fn create_monitored_items(
        &self,
        context: &RequestContext,
        items: &mut [&mut CreateMonitoredItem],
    ) -> Result<(), StatusCode> {
        self.inner.create_monitored_items(context, items).await
    }

    async fn modify_monitored_items(
        &self,
        context: &RequestContext,
        items: &[&MonitoredItemUpdateRef],
    ) {
        self.inner.modify_monitored_items(context, items).await;
    }

    async fn set_monitoring_mode(
        &self,
        context: &RequestContext,
        mode: MonitoringMode,
        items: &[&MonitoredItemRef],
    ) {
        self.inner.set_monitoring_mode(context, mode, items).await;
    }

    async fn delete_monitored_items(&self, context: &RequestContext, items: &[&MonitoredItemRef]) {
        self.inner.delete_monitored_items(context, items).await;
    }

    async fn query(
        &self,
        context: &RequestContext,
        request: &mut QueryRequest,
    ) -> Result<(), StatusCode> {
        self.inner.query(context, request).await
    }

    async fn call(
        &self,
        context: &RequestContext,
        methods_to_call: &mut [&mut MethodCall],
    ) -> Result<(), StatusCode> {
        self.inner.call(context, methods_to_call).await
    }

    async fn add_nodes(
        &self,
        context: &RequestContext,
        nodes_to_add: &mut [&mut AddNodeItem],
    ) -> Result<(), StatusCode> {
        self.inner.add_nodes(context, nodes_to_add).await
    }

    async fn add_references(
        &self,
        context: &RequestContext,
        references_to_add: &mut [&mut AddReferenceItem],
    ) -> Result<(), StatusCode> {
        self.inner.add_references(context, references_to_add).await
    }

    async fn delete_nodes(
        &self,
        context: &RequestContext,
        nodes_to_delete: &mut [&mut DeleteNodeItem],
    ) -> Result<(), StatusCode> {
        self.inner.delete_nodes(context, nodes_to_delete).await
    }

    async fn delete_node_references(
        &self,
        context: &RequestContext,
        to_delete: &[&DeleteNodeItem],
    ) {
        self.inner.delete_node_references(context, to_delete).await;
    }

    async fn delete_references(
        &self,
        context: &RequestContext,
        references_to_delete: &mut [&mut DeleteReferenceItem],
    ) -> Result<(), StatusCode> {
        self.inner
            .delete_references(context, references_to_delete)
            .await
    }
}

/// 构造按角色裁剪 Browse 引用的 NodeManager。
pub(crate) struct RoleFilteredNodeManagerBuilder {
    inner: LabNodeManagerBuilder,
}

impl RoleFilteredNodeManagerBuilder {
    pub(crate) fn new(inner: LabNodeManagerBuilder) -> Self {
        Self { inner }
    }
}

impl NodeManagerBuilder for RoleFilteredNodeManagerBuilder {
    fn build(self: Box<Self>, context: ServerContext) -> Arc<DynNodeManager> {
        let inner = Box::new(InMemoryNodeManagerBuilder::new(self.inner)).build(context);
        let in_memory = inner
            .into_any_arc()
            .downcast::<LabNodeManager>()
            .expect("LabNodeManagerBuilder 应构造 InMemoryNodeManager<LabNodeManagerImpl>");
        let address_space = in_memory.address_space().clone();
        let namespaces = in_memory.namespaces().keys().copied().collect();
        Arc::new(RoleFilteredNodeManager {
            inner: in_memory,
            address_space,
            namespaces,
        })
    }
}
#[cfg(test)]
mod tests {
    use std::{
        collections::HashMap,
        fs,
        path::{Path, PathBuf},
        time::Duration,
    };

    use comm_config::{OpcuaConfig, SecurityConfig, UserConfig};
    use comm_core::PointStore;
    use comm_points::PointsConfig;
    use opcua::{
        client::Session,
        types::{
            AttributeId, BrowseDescription, BrowseDirection, BrowsePath, NodeId, QualifiedName,
            ReadValueId, ReferenceTypeId, RelativePath, RelativePathElement, StatusCode,
            TimestampsToReturn,
        },
    };
    use tokio_util::sync::CancellationToken;

    use crate::{
        client::ClientHandle,
        security::{CertificateSpec, SecuritySettings, generate_self_signed, write_generated},
        server::{start_server_instance, sync_points_to_store},
    };

    const NAMESPACE_URI: &str = "urn:opcua-lab:acl-test";
    const ACL_POINTS: &str = r#"
[[objects]]
id = "Process"
browse_name = "Process"
display_name = "ACL Process"

[[points]]
id = "Temp"
parent = "Process"
browse_name = "Temperature"
display_name = "Temperature"
data_type = "double"
initial_value = 20.5
access = "read_write"
read_roles = ["viewer", "operator", "writer"]

[[points]]
id = "Humidity"
parent = "Process"
browse_name = "Humidity"
display_name = "Humidity"
data_type = "double"
initial_value = 40.0
access = "read_only"
read_roles = ["viewer", "operator", "writer"]

[[points]]
id = "Pressure"
parent = "Process"
browse_name = "Pressure"
display_name = "Pressure"
data_type = "double"
initial_value = 1.2
access = "read_only"
read_roles = ["operator"]

[[points]]
id = "AdminOnly"
parent = "Process"
browse_name = "AdminOnly"
display_name = "AdminOnly"
data_type = "double"
initial_value = 7.5
access = "read_only"
read_roles = ["maintenance"]
"#;

    fn free_port() -> u16 {
        std::net::TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port()
    }

    fn temp_root(tag: &str) -> PathBuf {
        let root = std::env::temp_dir().join(format!(
            "opcua-lab-browse-acl-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&root).unwrap();
        root
    }

    fn config(port: u16, application_uri: &str, security: SecurityConfig) -> OpcuaConfig {
        OpcuaConfig {
            endpoint: format!("opc.tcp://127.0.0.1:{port}/opcua-lab"),
            application_uri: application_uri.to_owned(),
            namespace_uris: vec![NAMESPACE_URI.to_owned()],
            namespace_aliases: HashMap::new(),
            security_policy: "Basic256Sha256".to_owned(),
            security_mode: "SignAndEncrypt".to_owned(),
            subscription: None,
            reliability: None,
            security: Some(security),
            discovery: None,
            events: None,
            lds_server: None,
            mapping_cache_path: None,
        }
    }

    struct SecureDirs {
        server_cert: PathBuf,
        server_key: PathBuf,
        server_trust: PathBuf,
        client_cert: PathBuf,
        client_key: PathBuf,
        client_trust: PathBuf,
    }

    fn prepare_secure_dirs(root: &Path, endpoint: &str, server_uri: &str) -> SecureDirs {
        let client_uri = "urn:opcua-lab:acl-client";
        let server_dir = root.join("server");
        let client_dir = root.join("client");
        let server_trust = root.join("server-trust");
        let client_trust = root.join("client-trust");
        for dir in [&server_dir, &client_dir, &server_trust, &client_trust] {
            fs::create_dir_all(dir).unwrap();
        }
        let server_cert = server_dir.join("server.der");
        let server_key = server_dir.join("server.key");
        let server_generated =
            generate_self_signed(&CertificateSpec::for_server(endpoint, server_uri).unwrap())
                .unwrap();
        write_generated(&server_cert, &server_key, &server_generated, false).unwrap();
        let client_cert = client_dir.join("client.der");
        let client_key = client_dir.join("client.key");
        let client_generated =
            generate_self_signed(&CertificateSpec::for_client(client_uri)).unwrap();
        write_generated(&client_cert, &client_key, &client_generated, false).unwrap();
        fs::write(
            server_trust.join("client.der"),
            &client_generated.certificate_der,
        )
        .unwrap();
        fs::write(
            client_trust.join("server.der"),
            &server_generated.certificate_der,
        )
        .unwrap();
        SecureDirs {
            server_cert,
            server_key,
            server_trust,
            client_cert,
            client_key,
            client_trust,
        }
    }

    fn security_for(cert: &Path, key: &Path, trust: &Path) -> SecurityConfig {
        SecurityConfig {
            certificate: Some(cert.display().to_string()),
            private_key: Some(key.display().to_string()),
            certificate_groups: Vec::new(),
            active_certificate_group: None,
            trust_list: Some(trust.display().to_string()),
            crl_list: None,
            rejected_dir: None,
            accept_all: false,
            username: None,
            password: None,
            users: Vec::new(),
            allow_none_sessions: false,
        }
    }

    async fn connect_role(
        port: u16,
        dirs: &SecureDirs,
        username: &str,
        password: &str,
    ) -> ClientHandle {
        let mut security = security_for(&dirs.client_cert, &dirs.client_key, &dirs.client_trust);
        security.username = Some(username.to_owned());
        security.password = Some(password.to_owned());
        let config = config(port, "urn:opcua-lab:acl-client", security);
        let settings = SecuritySettings::from_config(&config).unwrap();
        ClientHandle::connect(&config, &settings)
            .await
            .expect("connect acl client")
    }

    async fn browse_all_pages(
        session: &Session,
        node_id: &NodeId,
        max_references_per_node: u32,
    ) -> Result<(Vec<NodeId>, usize, usize), StatusCode> {
        let description = BrowseDescription {
            node_id: node_id.clone(),
            browse_direction: BrowseDirection::Forward,
            reference_type_id: ReferenceTypeId::References.into(),
            include_subtypes: true,
            node_class_mask: 0,
            result_mask: 0x3f,
        };
        let mut results = session
            .browse(&[description], max_references_per_node, None)
            .await
            .map_err(|error| error.status())?;
        let mut first = results.pop().ok_or(StatusCode::BadUnexpectedError)?;
        if first.status_code.is_bad() {
            return Err(first.status_code);
        }
        let mut references = first.references.take().unwrap_or_default();
        let mut continuation = first.continuation_point;
        let mut pages = 1;
        let mut continuation_pages = 0;
        while !continuation.is_null() {
            if pages >= 32 {
                return Err(StatusCode::BadUnexpectedError);
            }
            let mut next = session
                .browse_next(false, &[continuation])
                .await
                .map_err(|error| error.status())?;
            let mut result = next.pop().ok_or(StatusCode::BadUnexpectedError)?;
            if result.status_code.is_bad() {
                return Err(result.status_code);
            }
            references.extend(result.references.take().unwrap_or_default());
            continuation = result.continuation_point;
            pages += 1;
            continuation_pages += 1;
        }
        Ok((
            references
                .into_iter()
                .map(|reference| reference.node_id.node_id)
                .collect(),
            pages,
            continuation_pages,
        ))
    }

    async fn direct_browse_status(session: &Session, node_id: &NodeId) -> StatusCode {
        let description = BrowseDescription {
            node_id: node_id.clone(),
            browse_direction: BrowseDirection::Forward,
            reference_type_id: ReferenceTypeId::References.into(),
            include_subtypes: true,
            node_class_mask: 0,
            result_mask: 0x3f,
        };
        match session.browse(&[description], 0, None).await {
            Ok(mut results) => results
                .pop()
                .map(|result| result.status_code)
                .unwrap_or(StatusCode::BadUnexpectedError),
            Err(error) => error.status(),
        }
    }

    async fn read_attribute_status(
        session: &Session,
        node_id: &NodeId,
        attribute_id: AttributeId,
    ) -> Option<StatusCode> {
        let mut values = session
            .read(
                &[ReadValueId {
                    node_id: node_id.clone(),
                    attribute_id: attribute_id as u32,
                    ..Default::default()
                }],
                TimestampsToReturn::Both,
                0.0,
            )
            .await
            .expect("raw read");
        values.pop().and_then(|value| value.status)
    }

    async fn translate_child(
        session: &Session,
        parent: &NodeId,
        browse_name: &str,
    ) -> (StatusCode, Vec<NodeId>) {
        let path = BrowsePath {
            starting_node: parent.clone(),
            relative_path: RelativePath {
                elements: Some(vec![RelativePathElement {
                    reference_type_id: NodeId::new(0, 33u32),
                    is_inverse: false,
                    include_subtypes: true,
                    target_name: QualifiedName::from(browse_name),
                }]),
            },
        };
        let mut results = session
            .translate_browse_paths_to_node_ids(&[path])
            .await
            .expect("TranslateBrowsePaths");
        let result = results.pop().expect("TranslateBrowsePaths 缺少结果");
        let targets = result
            .targets
            .unwrap_or_default()
            .into_iter()
            .map(|target| target.target_id.node_id)
            .collect();
        (result.status_code, targets)
    }

    fn point_ids(ns: u16) -> HashMap<&'static str, NodeId> {
        [
            ("process", "Process"),
            ("temp", "Temp"),
            ("humidity", "Humidity"),
            ("pressure", "Pressure"),
            ("admin_only", "AdminOnly"),
        ]
        .into_iter()
        .map(|(key, id)| (key, NodeId::new(ns, id)))
        .collect()
    }

    fn assert_visible_set(actual: &[NodeId], expected: &[&NodeId]) {
        assert_eq!(
            actual.len(),
            expected.len(),
            "引用数量不符: actual={actual:?}, expected={expected:?}"
        );
        for node_id in expected {
            assert!(
                actual.contains(node_id),
                "缺少允许节点 {node_id}: actual={actual:?}"
            );
        }
    }

    #[tokio::test]
    async fn browse_acl_filters_restricted_children_per_role_and_page() {
        let root = temp_root("roles");
        let server_uri = "urn:opcua-lab:acl-server";
        let port = free_port();
        let endpoint = format!("opc.tcp://127.0.0.1:{port}/opcua-lab");
        let dirs = prepare_secure_dirs(&root, &endpoint, server_uri);

        let users = [
            ("viewer", "viewer-password", "viewer"),
            ("operator", "operator-password", "operator"),
            ("writer", "writer-password", "writer"),
            ("root", "root-password", "admin"),
        ];
        let mut server_security =
            security_for(&dirs.server_cert, &dirs.server_key, &dirs.server_trust);
        server_security.users = users
            .iter()
            .map(|(username, password, role)| UserConfig {
                username: (*username).to_owned(),
                password: (*password).to_owned(),
                role: (*role).to_owned(),
            })
            .collect();
        let server_config = config(port, server_uri, server_security);
        let points: PointsConfig = toml::from_str(ACL_POINTS).unwrap();
        let store = PointStore::new(64);
        sync_points_to_store(&store, &points).unwrap();
        let cancel = CancellationToken::new();
        let server =
            start_server_instance(&server_config, &points, store.clone(), cancel.child_token())
                .await
                .expect("start acl server");
        tokio::time::sleep(Duration::from_millis(300)).await;
        let ns = *server
            .shared()
            .namespaces
            .read()
            .unwrap()
            .get(NAMESPACE_URI)
            .unwrap();
        let ids = point_ids(ns);

        struct RoleCase {
            username: &'static str,
            password: &'static str,
            allowed: &'static [&'static str],
            denied: &'static [&'static str],
        }
        let cases = [
            RoleCase {
                username: "viewer",
                password: "viewer-password",
                allowed: &["temp", "humidity"],
                denied: &["pressure", "admin_only"],
            },
            RoleCase {
                username: "operator",
                password: "operator-password",
                allowed: &["temp", "humidity", "pressure"],
                denied: &["admin_only"],
            },
            RoleCase {
                username: "writer",
                password: "writer-password",
                allowed: &["temp", "humidity"],
                denied: &["pressure", "admin_only"],
            },
            RoleCase {
                username: "root",
                password: "root-password",
                allowed: &["temp", "humidity", "pressure", "admin_only"],
                denied: &[],
            },
        ];

        for RoleCase {
            username,
            password,
            allowed,
            denied,
        } in cases
        {
            let client = connect_role(port, &dirs, username, password).await;
            let session = client.session().clone();

            let (browsed, pages, continuation_pages) =
                browse_all_pages(&session, &ids["process"], 1)
                    .await
                    .unwrap_or_else(|status| panic!("{username} Browse 失败: {status:?}"));
            let expected: Vec<&NodeId> = allowed.iter().map(|key| &ids[key]).collect();
            assert_visible_set(&browsed, &expected);
            assert!(
                continuation_pages >= 1,
                "{username} 每页 1 条 BrowseNext 必须覆盖续页: pages={pages}, continuation_pages={continuation_pages}"
            );

            let (pressure_status, pressure_targets) =
                translate_child(&session, &ids["process"], "Pressure").await;
            if allowed.contains(&"pressure") {
                assert_eq!(
                    pressure_status,
                    StatusCode::Good,
                    "{username} TranslateBrowsePaths 应解析允许点位 Pressure"
                );
                assert_eq!(pressure_targets, vec![ids["pressure"].clone()]);
            } else {
                assert_eq!(
                    pressure_status,
                    StatusCode::BadNoMatch,
                    "{username} TranslateBrowsePaths 查询受限路径应返回 BadNoMatch"
                );
                assert!(
                    pressure_targets.is_empty(),
                    "{username} 的受限路径结果不得包含目标 NodeId"
                );
            }

            for key in denied {
                let node_id = &ids[key];
                let status = direct_browse_status(&session, node_id).await;
                assert_eq!(
                    status,
                    StatusCode::BadUserAccessDenied,
                    "{username} 直接 Browse 受限节点 {key} 应拒绝"
                );
                let value = client
                    .read_value(node_id)
                    .await
                    .expect("read denied response");
                assert_eq!(
                    value.status,
                    Some(StatusCode::BadUserAccessDenied),
                    "{username} 读取受限节点 {key} Value 应拒绝"
                );
                let browse_name_status =
                    read_attribute_status(&session, node_id, AttributeId::BrowseName).await;
                assert_eq!(
                    browse_name_status,
                    Some(StatusCode::BadUserAccessDenied),
                    "{username} 读取受限节点 {key} BrowseName 应拒绝"
                );
            }

            for key in allowed {
                if *key == "admin_only" || *key == "pressure" {
                    let node_id = &ids[key];
                    assert_eq!(
                        direct_browse_status(&session, node_id).await,
                        StatusCode::Good,
                        "{username} 直接 Browse 允许节点 {key} 应成功"
                    );
                    let value = client.read_value(node_id).await.unwrap_or_else(|error| {
                        panic!("{username} 读取允许节点 {key} 失败: {error}")
                    });
                    assert_eq!(value.status, Some(StatusCode::Good));
                }
            }

            client.disconnect().await.expect("disconnect acl client");
        }

        server.shutdown().await.expect("shutdown acl server");
        let _ = fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn browse_acl_does_not_filter_when_role_auth_is_disabled() {
        let root = temp_root("no-roles");
        let server_uri = "urn:opcua-lab:acl-server";
        let port = free_port();
        let endpoint = format!("opc.tcp://127.0.0.1:{port}/opcua-lab");
        let dirs = prepare_secure_dirs(&root, &endpoint, server_uri);

        let mut server_security =
            security_for(&dirs.server_cert, &dirs.server_key, &dirs.server_trust);
        server_security.username = Some("operator".to_owned());
        server_security.password = Some("secret".to_owned());
        let server_config = config(port, server_uri, server_security);
        let points: PointsConfig = toml::from_str(ACL_POINTS).unwrap();
        let store = PointStore::new(64);
        sync_points_to_store(&store, &points).unwrap();
        let cancel = CancellationToken::new();
        let server =
            start_server_instance(&server_config, &points, store.clone(), cancel.child_token())
                .await
                .expect("start acl server without role auth");
        tokio::time::sleep(Duration::from_millis(300)).await;
        let ns = *server
            .shared()
            .namespaces
            .read()
            .unwrap()
            .get(NAMESPACE_URI)
            .unwrap();
        let ids = point_ids(ns);

        let client = connect_role(port, &dirs, "operator", "secret").await;
        let session = client.session().clone();
        let (browsed, _pages, continuation_pages) = browse_all_pages(&session, &ids["process"], 1)
            .await
            .expect("browse without role auth");
        let expected = [
            &ids["temp"],
            &ids["humidity"],
            &ids["pressure"],
            &ids["admin_only"],
        ];
        assert_visible_set(&browsed, &expected);
        assert!(
            continuation_pages >= 3,
            "无角色限制时应完整分页返回全部子节点: continuation_pages={continuation_pages}"
        );
        for node_id in expected {
            assert_eq!(
                direct_browse_status(&session, node_id).await,
                StatusCode::Good
            );
            let value = client.read_value(node_id).await.expect("read allowed node");
            assert_eq!(value.status, Some(StatusCode::Good));
        }

        client.disconnect().await.expect("disconnect acl client");
        server.shutdown().await.expect("shutdown acl server");
        let _ = fs::remove_dir_all(&root);
    }
}
