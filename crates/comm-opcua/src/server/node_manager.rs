//! 基于 async-opcua `InMemoryNodeManager` 的点位 NodeManager。
//!
//! 地址空间节点在启动时按 `PointsConfig` 建立；值读写统一经过共享 `PointStore`，
//! 订阅发布通过 `SubscriptionCache::notify_data_change` 推送。

use std::{
    collections::HashMap,
    sync::{
        Arc, RwLock,
        atomic::{AtomicU64, Ordering},
    },
    time::Instant,
};

use async_trait::async_trait;
use comm_core::{FreshnessPolicy, PointError, PointStore, PointWriteRequest, WriteBackQueue};
use comm_points::{PointAccess, PointDataType};
use opcua::{
    core::sync::RwLock as UaRwLock,
    server::{
        ContinuationPoint,
        address_space::{AccessLevel, AddressSpace},
        diagnostics::NamespaceMetadata,
        node_manager::{
            HistoryNode, HistoryUpdateDetails, HistoryUpdateNode, MethodCall, NodeManagersRef,
            ParsedReadValueId, RequestContext, ServerContext, WriteNode,
            memory::{
                InMemoryNodeManager, InMemoryNodeManagerImpl, InMemoryNodeManagerImplBuilder,
            },
        },
    },
    types::{
        AttributeId, DataValue, DateTime, HistoryData, HistoryModifiedData, HistoryUpdateType,
        ModificationInfo, NodeId, ObjectId, PerformUpdateType, ReadAtTimeDetails, ReadEventDetails,
        ReadProcessedDetails, ReadRawModifiedDetails, StatusCode, StatusCodeInfoType,
        StatusCodeValueType, TimestampsToReturn, UAString, VariableId, Variant,
    },
};

use crate::mapping::{
    datetime_to_system_time, point_data_value_with_codec, point_value_to_variant_with_codec,
    quality_to_status, status_to_quality, system_time_to_datetime, validate_variant_for_data_type,
    variant_to_point_value_with_codec,
};
use crate::server::event_history::{EventHistoryStore, compile_event_filter};
use crate::server::freshness::FreshnessState;
use crate::server::history::{
    AggregateKind, AggregateValue, HistorySample, HistoryStore, HistoryUpdateMode, ProcessedSample,
};
use crate::structure::CompiledStruct;

/// 诊断节点类别。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DiagnosticKind {
    SessionCount,
    UptimeSeconds,
    PointCount,
    SimulationUpdates,
    ExternalWrites,
    WriteRejects,
    MethodCalls,
    MethodRejects,
    EventTriggers,
}

/// 服务端诊断计数。
#[derive(Debug, Default)]
pub struct ServerCounters {
    pub external_writes: AtomicU64,
    pub write_rejects: AtomicU64,
    pub method_calls: AtomicU64,
    pub method_rejects: AtomicU64,
    pub event_triggers: AtomicU64,
}

/// 单个点位节点绑定。
#[derive(Debug, Clone)]
pub struct PointBinding {
    pub point_id: String,
    pub data_type: PointDataType,
    pub value_rank: i32,
    pub access: PointAccess,
    /// 结构点位的动态结构编解码器；非结构点位为 `None`。
    pub(crate) structure: Option<Arc<CompiledStruct>>,
}

/// Server 实例内部共享状态（地址空间映射、计数器）。
#[derive(Clone)]
pub struct ServerShared {
    pub point_store: PointStore,
    pub bindings: Arc<RwLock<HashMap<NodeId, PointBinding>>>,
    pub node_by_point: Arc<RwLock<HashMap<String, NodeId>>>,
    pub namespaces: Arc<RwLock<HashMap<String, u16>>>,
    pub diagnostics: Arc<RwLock<HashMap<NodeId, DiagnosticKind>>>,
    /// 事件源对象：配置对象 ID → 地址空间 NodeId。
    pub event_sources: Arc<RwLock<HashMap<String, NodeId>>>,
    /// 自定义事件类型：配置 EventType ID → 地址空间 NodeId。
    pub event_types: Arc<RwLock<HashMap<String, NodeId>>>,
    /// 方法节点：NodeId → 执行绑定。
    pub(crate) methods: Arc<RwLock<HashMap<NodeId, crate::server::methods::MethodBinding>>>,
    /// 历史数据存储；`[history].enabled = false` 时为 `None`，通过读写锁支持运行时热更新交换。
    pub(crate) history: Arc<RwLock<Option<Arc<HistoryStore>>>>,
    /// 事件历史存储；与 `history` 同步启停，支持运行时热更新交换。
    pub(crate) event_history:
        Arc<RwLock<Option<Arc<crate::server::event_history::EventHistoryStore>>>>,
    /// 上层 OPC UA 写入落库后需要下发给设备侧的回写队列；未绑定数据源时为 `None`。
    pub(crate) write_back: Option<WriteBackQueue>,
    /// 逐点陈旧策略与订阅上报质量跟踪（按 Server 实例共享，阈值热更新原地刷新）。
    pub(crate) freshness: Arc<FreshnessState>,
    pub counters: Arc<ServerCounters>,
    pub started_at: Instant,
}

impl ServerShared {
    pub fn new(point_store: PointStore) -> Self {
        Self {
            point_store,
            bindings: Arc::new(RwLock::new(HashMap::new())),
            node_by_point: Arc::new(RwLock::new(HashMap::new())),
            namespaces: Arc::new(RwLock::new(HashMap::new())),
            diagnostics: Arc::new(RwLock::new(HashMap::new())),
            event_sources: Arc::new(RwLock::new(HashMap::new())),
            event_types: Arc::new(RwLock::new(HashMap::new())),
            methods: Arc::new(RwLock::new(HashMap::new())),
            history: Arc::new(RwLock::new(None)),
            event_history: Arc::new(RwLock::new(None)),
            write_back: None,
            freshness: Arc::new(FreshnessState::new(FreshnessPolicy::DEFAULT)),
            counters: Arc::new(ServerCounters::default()),
            started_at: Instant::now(),
        }
    }

    /// 绑定设备侧回写队列；仅在 Server 启动装配阶段调用。
    pub(crate) fn set_write_back(&mut self, queue: WriteBackQueue) {
        self.write_back = Some(queue);
    }

    /// 启动装配阶段初始化逐点陈旧策略（点位级 > 数据源级 > 全局）。
    pub(crate) fn configure_freshness(
        &mut self,
        points: &comm_points::PointsConfig,
        global: FreshnessPolicy,
    ) {
        let freshness = Arc::new(FreshnessState::new(global));
        freshness.refresh(points);
        self.freshness = freshness;
    }

    /// 读取当前历史存储快照；后台记录与请求处理都通过该入口，热更新交换后可立即生效。
    pub(crate) fn history_store(&self) -> Option<Arc<HistoryStore>> {
        self.history
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    /// 读取当前事件历史存储快照。
    pub(crate) fn event_history_store(
        &self,
    ) -> Option<Arc<crate::server::event_history::EventHistoryStore>> {
        self.event_history
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    /// 原子替换两个历史存储（历史配置热更新使用）。
    pub(crate) fn replace_history_stores(
        &self,
        history: Option<Arc<HistoryStore>>,
        event_history: Option<Arc<crate::server::event_history::EventHistoryStore>>,
    ) {
        *self.history.write().unwrap_or_else(|e| e.into_inner()) = history;
        *self
            .event_history
            .write()
            .unwrap_or_else(|e| e.into_inner()) = event_history;
    }

    /// 按节点查询结构类型编解码器（结构点位或结构方法目标节点）。
    pub(crate) fn structure_codec_for_node(&self, node_id: &NodeId) -> Option<Arc<CompiledStruct>> {
        self.bindings
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .get(node_id)
            .and_then(|binding| binding.structure.clone())
    }

    pub fn register_point(&self, node_id: NodeId, binding: PointBinding) {
        self.node_by_point
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .insert(binding.point_id.clone(), node_id.clone());
        self.bindings
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .insert(node_id, binding);
    }

    fn diagnostic_value(&self, kind: DiagnosticKind, context: &RequestContext) -> i64 {
        let value = match kind {
            DiagnosticKind::SessionCount => context
                .info
                .diagnostics
                .get(VariableId::Server_ServerDiagnostics_ServerDiagnosticsSummary_CurrentSessionCount)
                .and_then(|value| value.value)
                .and_then(|variant| match variant {
                    Variant::UInt32(count) => Some(u64::from(count)),
                    _ => None,
                })
                .unwrap_or(0),
            DiagnosticKind::UptimeSeconds => self.started_at.elapsed().as_secs(),
            DiagnosticKind::PointCount => self
                .bindings
                .read()
                .unwrap_or_else(|e| e.into_inner())
                .len() as u64,
            DiagnosticKind::SimulationUpdates => 0,
            DiagnosticKind::ExternalWrites => self.counters.external_writes.load(Ordering::Relaxed),
            DiagnosticKind::WriteRejects => self.counters.write_rejects.load(Ordering::Relaxed),
            DiagnosticKind::MethodCalls => self.counters.method_calls.load(Ordering::Relaxed),
            DiagnosticKind::MethodRejects => self.counters.method_rejects.load(Ordering::Relaxed),
            DiagnosticKind::EventTriggers => self.counters.event_triggers.load(Ordering::Relaxed),
        };
        i64::try_from(value).unwrap_or(i64::MAX)
    }
}

pub struct LabNodeManagerImpl {
    name: String,
    shared: ServerShared,
    #[allow(dead_code)]
    node_managers: NodeManagersRef,
}

pub struct LabNodeManagerBuilder {
    shared: ServerShared,
    namespaces: Vec<String>,
    primary_namespace: String,
}

impl LabNodeManagerBuilder {
    pub fn new(shared: ServerShared, namespaces: Vec<String>, primary_namespace: String) -> Self {
        Self {
            shared,
            namespaces,
            primary_namespace,
        }
    }
}

impl InMemoryNodeManagerImplBuilder for LabNodeManagerBuilder {
    type Impl = LabNodeManagerImpl;

    fn build(self, context: ServerContext, address_space: &mut AddressSpace) -> Self::Impl {
        let mut ordered = vec![self.primary_namespace.clone()];
        for uri in &self.namespaces {
            if !ordered.contains(uri) {
                ordered.push(uri.clone());
            }
        }
        let mut namespace_map = HashMap::new();
        {
            let mut type_tree = context.type_tree.write();
            for uri in &ordered {
                let idx = type_tree.namespaces_mut().add_namespace(uri.as_str());
                address_space.add_namespace(uri.as_str(), idx);
                namespace_map.insert(uri.clone(), idx);
            }
        }
        *self
            .shared
            .namespaces
            .write()
            .unwrap_or_else(|e| e.into_inner()) = namespace_map;
        LabNodeManagerImpl {
            name: "opcua-lab".to_owned(),
            shared: self.shared,
            node_managers: context.node_managers.clone(),
        }
    }
}

pub type LabNodeManager = InMemoryNodeManager<LabNodeManagerImpl>;

fn point_error_status(error: &PointError) -> StatusCode {
    match error {
        PointError::NotFound(_) => StatusCode::BadNodeIdUnknown,
        PointError::NotWritable(_) => StatusCode::BadNotWritable,
        PointError::TypeMismatch(_) => StatusCode::BadTypeMismatch,
        PointError::OutOfRange { .. } => StatusCode::BadOutOfRange,
        PointError::InvalidValue(_) => StatusCode::BadTypeMismatch,
        PointError::AlreadyExists(_)
        | PointError::MappingConflict(_)
        | PointError::LockPoisoned => StatusCode::BadInternalError,
    }
}

fn event_source_id(shared: &ServerShared, node_id: &NodeId) -> Option<String> {
    shared
        .event_sources
        .read()
        .unwrap_or_else(|e| e.into_inner())
        .iter()
        .find_map(|(source, id)| (id == node_id).then(|| source.clone()))
}

#[async_trait]
impl InMemoryNodeManagerImpl for LabNodeManagerImpl {
    async fn init(&self, _address_space: &mut AddressSpace, _context: ServerContext) {}

    fn name(&self) -> &str {
        &self.name
    }

    fn namespaces(&self) -> Vec<NamespaceMetadata> {
        let map = self
            .shared
            .namespaces
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        let mut entries = map
            .into_iter()
            .map(|(uri, index)| NamespaceMetadata {
                is_namespace_subset: Some(false),
                namespace_uri: uri,
                namespace_index: index,
                ..Default::default()
            })
            .collect::<Vec<_>>();
        entries.sort_by_key(|entry| entry.namespace_index);
        entries
    }

    async fn read_values(
        &self,
        context: &RequestContext,
        address_space: &UaRwLock<AddressSpace>,
        nodes: &[&ParsedReadValueId],
        max_age: f64,
        timestamps_to_return: TimestampsToReturn,
    ) -> Vec<DataValue> {
        let now = DateTime::now();
        let monotonic_now = Instant::now();
        let bindings = self
            .shared
            .bindings
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        let mut results = Vec::with_capacity(nodes.len());
        for node in nodes {
            if node.attribute_id == AttributeId::Value
                && let Some(binding) = bindings.get(&node.node_id)
            {
                let node_access = match binding.access {
                    PointAccess::ReadOnly => AccessLevel::CURRENT_READ,
                    PointAccess::ReadWrite => {
                        AccessLevel::CURRENT_READ | AccessLevel::CURRENT_WRITE
                    }
                };
                let effective = context.authenticator.effective_user_access_level(
                    &context.token,
                    node_access,
                    &node.node_id,
                );
                if !effective.contains(AccessLevel::CURRENT_READ) {
                    results.push(bad_data_value(StatusCode::BadUserAccessDenied, now));
                    continue;
                }
                match self.shared.point_store.get(&binding.point_id) {
                    Ok(state) => {
                        let quality = self.shared.freshness.effective_quality(
                            &binding.point_id,
                            &state,
                            monotonic_now,
                        );
                        results.push(point_data_value_with_codec(
                            Some(&state.value),
                            quality,
                            Some(state.timestamp),
                            binding.structure.as_deref(),
                        ));
                    }
                    Err(error) => {
                        results.push(bad_data_value(point_error_status(&error), now));
                    }
                }
                continue;
            }
            if node.attribute_id == AttributeId::Value {
                let diagnostic_kind = self
                    .shared
                    .diagnostics
                    .read()
                    .unwrap_or_else(|e| e.into_inner())
                    .get(&node.node_id)
                    .copied();
                if let Some(kind) = diagnostic_kind {
                    let effective = context.authenticator.effective_user_access_level(
                        &context.token,
                        AccessLevel::CURRENT_READ,
                        &node.node_id,
                    );
                    if !effective.contains(AccessLevel::CURRENT_READ) {
                        results.push(bad_data_value(StatusCode::BadUserAccessDenied, now));
                        continue;
                    }
                    let value = self.shared.diagnostic_value(kind, context);
                    results.push(DataValue {
                        value: Some(Variant::Int64(value)),
                        status: Some(StatusCode::Good),
                        source_timestamp: Some(now),
                        server_timestamp: Some(now),
                        ..Default::default()
                    });
                    continue;
                }
            }
            let space = address_space.read();
            results.push(space.read(context, node, max_age, timestamps_to_return));
        }
        results
    }

    async fn create_value_monitored_items(
        &self,
        context: &RequestContext,
        address_space: &UaRwLock<AddressSpace>,
        items: &mut [&mut &mut opcua::server::CreateMonitoredItem],
    ) {
        let to_read: Vec<_> = items.iter().map(|item| item.item_to_monitor()).collect();
        let values = self
            .read_values(
                context,
                address_space,
                &to_read,
                0.0,
                TimestampsToReturn::Both,
            )
            .await;
        for (value, item) in values.into_iter().zip(items.iter_mut()) {
            let status = value.status.unwrap_or(StatusCode::Good);
            // 节点不存在/无读权限直接拒绝创建；点位存在但质量为 Uncertain（含初始即陈旧）
            // 或 Bad 时，仍以 Good 状态创建监控项并携带真实初始 DataValue，后续由通知推送。
            if matches!(
                status,
                StatusCode::BadNodeIdUnknown | StatusCode::BadUserAccessDenied
            ) {
                item.set_status(status);
                continue;
            }
            if status.is_good() || value.value.is_some() {
                item.set_initial_value(value);
                item.set_status(StatusCode::Good);
            } else {
                item.set_status(status);
            }
        }
    }

    async fn write(
        &self,
        context: &RequestContext,
        address_space: &UaRwLock<AddressSpace>,
        nodes_to_write: &mut [&mut WriteNode],
    ) -> Result<(), StatusCode> {
        let mut notifications: Vec<(DataValue, NodeId, AttributeId)> = Vec::new();
        let mut rejected: u64 = 0;
        {
            let bindings = self
                .shared
                .bindings
                .read()
                .unwrap_or_else(|e| e.into_inner())
                .clone();
            let mut space = address_space.write();
            let type_tree = context.type_tree.read();

            for write in nodes_to_write {
                if let Err(code) = space.validate_node_write(context, write.value(), &*type_tree) {
                    write.set_status(code);
                    rejected += 1;
                    continue;
                }
                let attribute = write.value().attribute_id;
                let node_id = write.value().node_id.clone();
                let Some(binding) = bindings.get(&node_id) else {
                    let status = if space.find_node(&node_id).is_some() {
                        StatusCode::BadNotWritable
                    } else {
                        StatusCode::BadNodeIdUnknown
                    };
                    write.set_status(status);
                    rejected += 1;
                    continue;
                };
                if attribute != AttributeId::Value {
                    write.set_status(StatusCode::BadNotWritable);
                    rejected += 1;
                    continue;
                }
                let Some(variant) = write.value().value.value.clone() else {
                    write.set_status(StatusCode::BadTypeMismatch);
                    rejected += 1;
                    continue;
                };
                if let Err(_reason) = validate_variant_for_data_type(&variant, binding.data_type) {
                    write.set_status(StatusCode::BadTypeMismatch);
                    rejected += 1;
                    continue;
                }
                let Some(point_value) =
                    variant_to_point_value_with_codec(&variant, binding.structure.as_deref())
                else {
                    write.set_status(StatusCode::BadTypeMismatch);
                    rejected += 1;
                    continue;
                };
                match self
                    .shared
                    .point_store
                    .write_external(&binding.point_id, point_value)
                {
                    Ok(state) => {
                        write.set_status(StatusCode::Good);
                        if let Some(queue) = &self.shared.write_back {
                            queue.push(PointWriteRequest {
                                point_id: binding.point_id.clone(),
                                value: state.value.clone(),
                            });
                        }
                        let quality = self.shared.freshness.effective_quality(
                            &binding.point_id,
                            &state,
                            Instant::now(),
                        );
                        self.shared
                            .freshness
                            .note_reported(&binding.point_id, quality);
                        let data_value = point_data_value_with_codec(
                            Some(&state.value),
                            quality,
                            Some(state.timestamp),
                            binding.structure.as_deref(),
                        );
                        notifications.push((data_value, node_id, AttributeId::Value));
                    }
                    Err(error) => {
                        write.set_status(point_error_status(&error));
                        rejected += 1;
                    }
                }
            }
        }
        if rejected > 0 {
            self.shared
                .counters
                .write_rejects
                .fetch_add(rejected, Ordering::Relaxed);
        }
        if !notifications.is_empty() {
            self.shared
                .counters
                .external_writes
                .fetch_add(notifications.len() as u64, Ordering::Relaxed);
            context.subscriptions.notify_data_change(
                notifications
                    .iter()
                    .map(|(value, node_id, attribute)| (value.clone(), node_id, *attribute)),
            );
        }
        Ok(())
    }

    async fn history_read_events(
        &self,
        _context: &RequestContext,
        details: &ReadEventDetails,
        nodes: &mut [&mut &mut HistoryNode],
        _timestamps_to_return: TimestampsToReturn,
    ) -> Result<(), StatusCode> {
        let Some(event_history) = self.shared.event_history_store() else {
            for node in nodes.iter_mut() {
                node.set_status(StatusCode::BadHistoryOperationUnsupported);
            }
            return Ok(());
        };
        let parse_bound = |time: &DateTime| -> Result<Option<std::time::SystemTime>, StatusCode> {
            if time.ticks() == 0 {
                Ok(None)
            } else {
                datetime_to_system_time(time)
                    .map(Some)
                    .ok_or(StatusCode::BadInvalidArgument)
            }
        };
        let start = match parse_bound(&details.start_time) {
            Ok(value) => value,
            Err(status) => {
                for node in nodes.iter_mut() {
                    node.set_status(status);
                }
                return Ok(());
            }
        };
        let end = match parse_bound(&details.end_time) {
            Ok(value) => value,
            Err(status) => {
                for node in nodes.iter_mut() {
                    node.set_status(status);
                }
                return Ok(());
            }
        };
        if let (Some(start), Some(end)) = (start, end)
            && start > end
        {
            for node in nodes.iter_mut() {
                node.set_status(StatusCode::BadInvalidArgument);
            }
            return Ok(());
        }
        let compiled = match compile_event_filter(&details.filter) {
            Ok(filter) => filter,
            Err(status) => {
                for node in nodes.iter_mut() {
                    node.set_status(status);
                }
                return Ok(());
            }
        };
        let max = usize::try_from(details.num_values_per_node).unwrap_or(0);
        for node in nodes.iter_mut() {
            let Some(source_id) = event_source_id(&self.shared, node.node_id()) else {
                node.set_status(StatusCode::BadNodeIdUnknown);
                continue;
            };
            let offset = match node.continuation_point() {
                None => 0,
                Some(point) => match point.get::<usize>() {
                    Some(offset) => *offset,
                    None => {
                        node.set_status(StatusCode::BadContinuationPointInvalid);
                        continue;
                    }
                },
            };
            let page = event_history.read_page(&source_id, start, end, &compiled, max, offset);
            node.set_result(EventHistoryStore::history_event(&page, &compiled));
            node.set_status(StatusCode::Good);
            if let Some(next) = page.next_offset {
                node.set_next_continuation_point(Some(ContinuationPoint::new(Box::new(next))));
            }
        }
        Ok(())
    }

    async fn history_read_raw_modified(
        &self,
        _context: &RequestContext,
        details: &ReadRawModifiedDetails,
        nodes: &mut [&mut &mut HistoryNode],
        timestamps_to_return: TimestampsToReturn,
    ) -> Result<(), StatusCode> {
        let Some(history) = self.shared.history_store() else {
            for node in nodes.iter_mut() {
                node.set_status(StatusCode::BadHistoryOperationUnsupported);
            }
            return Ok(());
        };
        let start = crate::mapping::datetime_to_system_time(&details.start_time);
        let end = crate::mapping::datetime_to_system_time(&details.end_time);
        if let (Some(start), Some(end)) = (start, end)
            && start > end
        {
            for node in nodes.iter_mut() {
                node.set_status(StatusCode::BadInvalidArgument);
            }
            return Ok(());
        }
        let max = usize::try_from(details.num_values_per_node).unwrap_or(0);
        for node in nodes.iter_mut() {
            let binding = self
                .shared
                .bindings
                .read()
                .unwrap_or_else(|e| e.into_inner())
                .get(node.node_id())
                .cloned();
            let Some(binding) = binding else {
                node.set_status(StatusCode::BadNodeIdUnknown);
                continue;
            };
            let point_id = &binding.point_id;
            if !history.point_enabled(point_id) {
                node.set_status(StatusCode::BadHistoryOperationUnsupported);
                continue;
            }
            let offset = match node.continuation_point() {
                None => 0,
                Some(point) => match point.get::<usize>() {
                    Some(offset) => *offset,
                    None => {
                        node.set_status(StatusCode::BadContinuationPointInvalid);
                        continue;
                    }
                },
            };
            let page = if details.is_read_modified {
                history.read_modified_page(point_id, start, end, max, offset, details.return_bounds)
            } else {
                history.read_raw_page(point_id, start, end, max, offset, details.return_bounds)
            };
            let values: Vec<DataValue> = page
                .samples
                .iter()
                .map(|sample| {
                    history_data_value(sample, timestamps_to_return, binding.structure.as_deref())
                })
                .collect();
            if details.is_read_modified {
                let infos = page
                    .samples
                    .iter()
                    .map(|sample| {
                        let modification = sample.modification.as_ref();
                        ModificationInfo {
                            modification_time: modification.map_or_else(
                                || system_time_to_datetime(sample.received_at),
                                |info| system_time_to_datetime(info.modification_time),
                            ),
                            update_type: modification
                                .map_or(HistoryUpdateType::Insert, |info| info.update_type),
                            user_name: modification
                                .and_then(|info| info.user_name.as_deref())
                                .map_or_else(UAString::null, UAString::from),
                        }
                    })
                    .collect();
                node.set_result(HistoryModifiedData {
                    data_values: Some(values),
                    modification_infos: Some(infos),
                });
            } else {
                node.set_result(HistoryData {
                    data_values: Some(values),
                });
            }
            node.set_status(StatusCode::Good);
            if let Some(next) = page.next_offset {
                node.set_next_continuation_point(Some(ContinuationPoint::new(Box::new(next))));
            }
        }
        Ok(())
    }

    async fn history_read_processed(
        &self,
        _context: &RequestContext,
        details: &ReadProcessedDetails,
        nodes: &mut [&mut &mut HistoryNode],
        timestamps_to_return: TimestampsToReturn,
    ) -> Result<(), StatusCode> {
        let Some(history) = self.shared.history_store() else {
            for node in nodes.iter_mut() {
                node.set_status(StatusCode::BadHistoryOperationUnsupported);
            }
            return Ok(());
        };
        let (Some(start), Some(end)) = (
            datetime_to_system_time(&details.start_time),
            datetime_to_system_time(&details.end_time),
        ) else {
            for node in nodes.iter_mut() {
                node.set_status(StatusCode::BadInvalidArgument);
            }
            return Ok(());
        };
        if start > end
            || !details.processing_interval.is_finite()
            || details.processing_interval <= 0.0
        {
            for node in nodes.iter_mut() {
                node.set_status(StatusCode::BadInvalidArgument);
            }
            return Ok(());
        }
        let interval = std::time::Duration::from_secs_f64(details.processing_interval / 1000.0);
        let aggregate_types = details.aggregate_type.clone().unwrap_or_default();
        let Some(aggregate_id) = aggregate_types.first() else {
            for node in nodes.iter_mut() {
                node.set_status(StatusCode::BadNothingToDo);
            }
            return Ok(());
        };
        if aggregate_types.len() > 1 {
            for node in nodes.iter_mut() {
                node.set_status(StatusCode::BadAggregateListMismatch);
            }
            return Ok(());
        }
        let Some(kind) = aggregate_kind(aggregate_id) else {
            for node in nodes.iter_mut() {
                node.set_status(StatusCode::BadAggregateNotSupported);
            }
            return Ok(());
        };

        for node in nodes.iter_mut() {
            let binding = self
                .shared
                .bindings
                .read()
                .unwrap_or_else(|e| e.into_inner())
                .get(node.node_id())
                .cloned();
            let Some(binding) = binding else {
                node.set_status(StatusCode::BadNodeIdUnknown);
                continue;
            };
            if binding.structure.is_some() {
                node.set_status(StatusCode::BadHistoryOperationUnsupported);
                continue;
            }
            let point_id = &binding.point_id;
            if !history.point_enabled(point_id) {
                node.set_status(StatusCode::BadHistoryOperationUnsupported);
                continue;
            }
            let offset = match node.continuation_point() {
                None => 0,
                Some(point) => match point.get::<usize>() {
                    Some(offset) => *offset,
                    None => {
                        node.set_status(StatusCode::BadContinuationPointInvalid);
                        continue;
                    }
                },
            };
            let aggregate_config = crate::server::history::AggregateConfig::from_details(
                &details.aggregate_configuration,
            );
            let page = match history.read_processed_page(
                point_id,
                start,
                end,
                interval,
                kind,
                aggregate_config,
                offset,
            ) {
                Ok(page) => page,
                Err(status) => {
                    node.set_status(status);
                    continue;
                }
            };
            let values = page
                .samples
                .iter()
                .map(|sample| processed_data_value(sample, timestamps_to_return))
                .collect();
            node.set_result(HistoryData {
                data_values: Some(values),
            });
            node.set_status(StatusCode::Good);
            if let Some(next) = page.next_offset {
                node.set_next_continuation_point(Some(ContinuationPoint::new(Box::new(next))));
            }
        }
        Ok(())
    }

    async fn history_read_at_time(
        &self,
        _context: &RequestContext,
        details: &ReadAtTimeDetails,
        nodes: &mut [&mut &mut HistoryNode],
        timestamps_to_return: TimestampsToReturn,
    ) -> Result<(), StatusCode> {
        let Some(history) = self.shared.history_store() else {
            for node in nodes.iter_mut() {
                node.set_status(StatusCode::BadHistoryOperationUnsupported);
            }
            return Ok(());
        };
        let raw_times = details.req_times.clone().unwrap_or_default();
        let mut req_times = Vec::with_capacity(raw_times.len());
        for time in &raw_times {
            let Some(converted) = datetime_to_system_time(time) else {
                for node in nodes.iter_mut() {
                    node.set_status(StatusCode::BadInvalidArgument);
                }
                return Ok(());
            };
            req_times.push(converted);
        }
        for node in nodes.iter_mut() {
            let binding = self
                .shared
                .bindings
                .read()
                .unwrap_or_else(|e| e.into_inner())
                .get(node.node_id())
                .cloned();
            let Some(binding) = binding else {
                node.set_status(StatusCode::BadNodeIdUnknown);
                continue;
            };
            let point_id = &binding.point_id;
            if !history.point_enabled(point_id) {
                node.set_status(StatusCode::BadHistoryOperationUnsupported);
                continue;
            }
            let offset = match node.continuation_point() {
                None => 0,
                Some(point) => match point.get::<usize>() {
                    Some(offset) => *offset,
                    None => {
                        node.set_status(StatusCode::BadContinuationPointInvalid);
                        continue;
                    }
                },
            };
            let page =
                history.read_at_time_page(point_id, &req_times, details.use_simple_bounds, offset);
            let values = page
                .entries
                .iter()
                .map(|entry| match &entry.sample {
                    Some(sample) => {
                        let value_type = if entry.interpolated {
                            StatusCodeValueType::Interpolated
                        } else {
                            StatusCodeValueType::Raw
                        };
                        history_data_value_with_type(
                            sample,
                            timestamps_to_return,
                            value_type,
                            binding.structure.as_deref(),
                        )
                    }
                    None => at_time_bad_no_data(entry.requested_at, timestamps_to_return),
                })
                .collect();
            node.set_result(HistoryData {
                data_values: Some(values),
            });
            node.set_status(StatusCode::Good);
            if let Some(next) = page.next_offset {
                node.set_next_continuation_point(Some(ContinuationPoint::new(Box::new(next))));
            }
        }
        Ok(())
    }

    async fn history_update(
        &self,
        _context: &RequestContext,
        nodes: &mut [&mut &mut HistoryUpdateNode],
    ) -> Result<(), StatusCode> {
        let Some(history) = self.shared.history_store() else {
            for node in nodes.iter_mut() {
                node.set_status(StatusCode::BadHistoryOperationUnsupported);
            }
            return Ok(());
        };
        for node in nodes.iter_mut() {
            let details = node.details().clone();
            if let HistoryUpdateDetails::DeleteEvent(details) = &details {
                let Some(event_history) = self.shared.event_history_store() else {
                    node.set_status(StatusCode::BadHistoryOperationUnsupported);
                    continue;
                };
                let Some(source_id) = event_source_id(&self.shared, &details.node_id) else {
                    node.set_status(StatusCode::BadNodeIdUnknown);
                    continue;
                };
                let event_ids = details.event_ids.clone().unwrap_or_default();
                if event_ids.is_empty() {
                    node.set_status(StatusCode::BadNothingToDo);
                    continue;
                }
                let results = event_history.delete_events(&source_id, &event_ids);
                node.set_operation_results(Some(results));
                node.set_status(StatusCode::Good);
                continue;
            }
            let binding = self
                .shared
                .bindings
                .read()
                .unwrap_or_else(|e| e.into_inner())
                .get(details.node_id())
                .cloned();
            let Some(binding) = binding else {
                node.set_status(StatusCode::BadNodeIdUnknown);
                continue;
            };
            if !history.point_enabled(&binding.point_id) {
                node.set_status(StatusCode::BadHistoryOperationUnsupported);
                continue;
            }
            match details {
                HistoryUpdateDetails::UpdateData(details) => {
                    let values = details.update_values.unwrap_or_default();
                    if values.is_empty() {
                        node.set_status(StatusCode::BadNothingToDo);
                        continue;
                    }
                    let mode = match details.perform_insert_replace {
                        PerformUpdateType::Insert => HistoryUpdateMode::Insert,
                        PerformUpdateType::Replace => HistoryUpdateMode::Replace,
                        PerformUpdateType::Update => HistoryUpdateMode::Update,
                        PerformUpdateType::Remove => HistoryUpdateMode::Remove,
                    };
                    let mut results = vec![StatusCode::Good; values.len()];
                    let mut valid_samples = Vec::new();
                    let mut valid_indices = Vec::new();
                    for (index, value) in values.iter().enumerate() {
                        let parsed = if mode == HistoryUpdateMode::Remove {
                            value
                                .source_timestamp
                                .as_ref()
                                .and_then(datetime_to_system_time)
                                .ok_or(StatusCode::BadInvalidArgument)
                                .map(|timestamp| HistorySample {
                                    timestamp,
                                    received_at: std::time::SystemTime::now(),
                                    value: comm_core::PointValue::Double(0.0),
                                    quality: comm_core::PointQuality::Good,
                                    modification: None,
                                })
                        } else {
                            history_sample_from_value(
                                value,
                                binding.data_type,
                                binding.structure.as_deref(),
                            )
                        };
                        match parsed {
                            Ok(sample) => {
                                valid_samples.push(sample);
                                valid_indices.push(index);
                            }
                            Err(status) => results[index] = status,
                        }
                    }
                    if !valid_samples.is_empty() {
                        let user_name =
                            (!_context.token.is_anonymous()).then(|| _context.token.0.clone());
                        let applied = history.update_data(
                            &binding.point_id,
                            mode,
                            &valid_samples,
                            user_name.as_deref(),
                        );
                        for (position, status) in applied.into_iter().enumerate() {
                            results[valid_indices[position]] = status;
                        }
                    }
                    node.set_operation_results(Some(results));
                    node.set_status(StatusCode::Good);
                }
                HistoryUpdateDetails::DeleteRawModified(details) => {
                    let start = datetime_to_system_time(&details.start_time);
                    let end = datetime_to_system_time(&details.end_time);
                    if let (Some(start), Some(end)) = (start, end)
                        && start > end
                    {
                        node.set_status(StatusCode::BadInvalidArgument);
                        continue;
                    }
                    if details.is_delete_modified {
                        history.clear_modified(&binding.point_id, start, end);
                    } else {
                        history.delete_raw(&binding.point_id, start, end);
                    }
                    node.set_status(StatusCode::Good);
                }
                _ => node.set_status(StatusCode::BadHistoryOperationUnsupported),
            }
        }
        Ok(())
    }

    async fn call(
        &self,
        context: &RequestContext,
        _address_space: &UaRwLock<AddressSpace>,
        methods_to_call: &mut [&mut &mut MethodCall],
    ) -> Result<(), StatusCode> {
        let bindings = self
            .shared
            .methods
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        let user = if context.token.is_anonymous() {
            "anonymous".to_owned()
        } else {
            context.token.0.clone()
        };
        let mut notifications: Vec<(DataValue, NodeId, AttributeId)> = Vec::new();
        let mut accepted: u64 = 0;
        let mut rejected: u64 = 0;

        for method in methods_to_call {
            let node_id = method.method_id().clone();
            let Some(binding) = bindings.get(&node_id) else {
                method.set_status(StatusCode::BadMethodInvalid);
                rejected += 1;
                comm_core::log_out!(
                    "[Method] method={} user={} session={} args={} result=rejected error={:?} (unknown-method)",
                    node_id,
                    user,
                    context.session_id,
                    crate::server::methods::audit_args(method.arguments()),
                    StatusCode::BadMethodInvalid
                );
                continue;
            };
            let args = crate::server::methods::audit_args(method.arguments());
            let started = std::time::Instant::now();
            match crate::server::methods::execute_method(&self.shared, binding, method.arguments())
            {
                Ok((state, outputs)) => {
                    method.set_outputs(outputs);
                    method.set_status(StatusCode::Good);
                    accepted += 1;
                    let quality = self.shared.freshness.effective_quality(
                        &binding.target,
                        &state,
                        Instant::now(),
                    );
                    self.shared
                        .freshness
                        .note_reported(&binding.target, quality);
                    let codec = self.shared.structure_codec_for_node(&binding.target_node);
                    let data_value = point_data_value_with_codec(
                        Some(&state.value),
                        quality,
                        Some(state.timestamp),
                        codec.as_deref(),
                    );
                    notifications.push((
                        data_value,
                        binding.target_node.clone(),
                        AttributeId::Value,
                    ));
                    comm_core::log_out!(
                        "[Method] method={} user={} session={} args={} result=accepted duration_ms={}",
                        binding.config_id,
                        user,
                        context.session_id,
                        args,
                        started.elapsed().as_millis()
                    );
                }
                Err((status, reason)) => {
                    method.set_status(status);
                    rejected += 1;
                    comm_core::log_out!(
                        "[Method] method={} user={} session={} args={} result=rejected error={:?} ({})",
                        binding.config_id,
                        user,
                        context.session_id,
                        args,
                        status,
                        reason
                    );
                }
            }
        }

        if accepted > 0 {
            self.shared
                .counters
                .method_calls
                .fetch_add(accepted, Ordering::Relaxed);
            self.shared
                .counters
                .external_writes
                .fetch_add(accepted, Ordering::Relaxed);
        }
        if rejected > 0 {
            self.shared
                .counters
                .method_rejects
                .fetch_add(rejected, Ordering::Relaxed);
        }
        if !notifications.is_empty() {
            context.subscriptions.notify_data_change(
                notifications
                    .iter()
                    .map(|(value, node_id, attribute)| (value.clone(), node_id, *attribute)),
            );
        }
        Ok(())
    }
}

fn bad_data_value(status: StatusCode, now: DateTime) -> DataValue {
    DataValue {
        value: None,
        status: Some(status),
        source_timestamp: Some(now),
        server_timestamp: Some(now),
        ..Default::default()
    }
}

/// 给生命周期装配使用的 builder 包装：在 `InMemoryNodeManager` 外层叠加 Browse 角色裁剪。
pub(crate) fn node_manager_builder(
    builder: LabNodeManagerBuilder,
) -> crate::server::browse_acl::RoleFilteredNodeManagerBuilder {
    crate::server::browse_acl::RoleFilteredNodeManagerBuilder::new(builder)
}

fn history_sample_from_value(
    value: &DataValue,
    data_type: PointDataType,
    structure: Option<&CompiledStruct>,
) -> Result<HistorySample, StatusCode> {
    let timestamp = value
        .source_timestamp
        .as_ref()
        .and_then(datetime_to_system_time)
        .ok_or(StatusCode::BadInvalidArgument)?;
    let variant = value.value.as_ref().ok_or(StatusCode::BadTypeMismatch)?;
    validate_variant_for_data_type(variant, data_type)
        .map_err(|_reason| StatusCode::BadTypeMismatch)?;
    let point_value =
        variant_to_point_value_with_codec(variant, structure).ok_or(StatusCode::BadTypeMismatch)?;
    match &point_value {
        comm_core::PointValue::String(text) if text.contains('\0') => {
            return Err(StatusCode::BadInvalidArgument);
        }
        comm_core::PointValue::Double(number) if !number.is_finite() => {
            return Err(StatusCode::BadInvalidArgument);
        }
        comm_core::PointValue::DoubleArray(numbers) if numbers.iter().any(|n| !n.is_finite()) => {
            return Err(StatusCode::BadInvalidArgument);
        }
        comm_core::PointValue::Structure(structure) => validate_structure_sample(structure)?,
        _ => {}
    }
    Ok(HistorySample {
        timestamp,
        received_at: std::time::SystemTime::now(),
        value: point_value,
        quality: status_to_quality(value.status),
        modification: None,
    })
}

pub(crate) fn validate_structure_sample(
    structure: &comm_core::StructureValue,
) -> Result<(), StatusCode> {
    for field in &structure.fields {
        match &field.value {
            comm_core::StructureFieldValue::Double(number) if !number.is_finite() => {
                return Err(StatusCode::BadInvalidArgument);
            }
            comm_core::StructureFieldValue::DoubleArray(values)
                if values.iter().any(|number| !number.is_finite()) =>
            {
                return Err(StatusCode::BadInvalidArgument);
            }
            comm_core::StructureFieldValue::String(text) if text.contains('\0') => {
                return Err(StatusCode::BadInvalidArgument);
            }
            comm_core::StructureFieldValue::Structure(nested) => {
                validate_structure_sample(nested)?;
            }
            comm_core::StructureFieldValue::StructureArray(values) => {
                for nested in values {
                    validate_structure_sample(nested)?;
                }
            }
            _ => {}
        }
    }
    Ok(())
}

fn aggregate_kind(node_id: &NodeId) -> Option<AggregateKind> {
    if node_id == &NodeId::from(ObjectId::AggregateFunction_Interpolative) {
        Some(AggregateKind::Interpolative)
    } else if node_id == &NodeId::from(ObjectId::AggregateFunction_Average) {
        Some(AggregateKind::Average)
    } else if node_id == &NodeId::from(ObjectId::AggregateFunction_TimeAverage) {
        Some(AggregateKind::TimeAverage)
    } else if node_id == &NodeId::from(ObjectId::AggregateFunction_Total) {
        Some(AggregateKind::Total)
    } else if node_id == &NodeId::from(ObjectId::AggregateFunction_TimeAverage2) {
        Some(AggregateKind::TimeAverage2)
    } else if node_id == &NodeId::from(ObjectId::AggregateFunction_Total2) {
        Some(AggregateKind::Total2)
    } else if node_id == &NodeId::from(ObjectId::AggregateFunction_Minimum) {
        Some(AggregateKind::Minimum)
    } else if node_id == &NodeId::from(ObjectId::AggregateFunction_Maximum) {
        Some(AggregateKind::Maximum)
    } else if node_id == &NodeId::from(ObjectId::AggregateFunction_Range) {
        Some(AggregateKind::Range)
    } else if node_id == &NodeId::from(ObjectId::AggregateFunction_Delta) {
        Some(AggregateKind::Delta)
    } else if node_id == &NodeId::from(ObjectId::AggregateFunction_AnnotationCount) {
        Some(AggregateKind::AnnotationCount)
    } else if node_id == &NodeId::from(ObjectId::AggregateFunction_Count) {
        Some(AggregateKind::Count)
    } else if node_id == &NodeId::from(ObjectId::AggregateFunction_NumberOfTransitions) {
        Some(AggregateKind::NumberOfTransitions)
    } else if node_id == &NodeId::from(ObjectId::AggregateFunction_Start) {
        Some(AggregateKind::Start)
    } else if node_id == &NodeId::from(ObjectId::AggregateFunction_End) {
        Some(AggregateKind::End)
    } else if node_id == &NodeId::from(ObjectId::AggregateFunction_StartBound) {
        Some(AggregateKind::StartBound)
    } else if node_id == &NodeId::from(ObjectId::AggregateFunction_EndBound) {
        Some(AggregateKind::EndBound)
    } else if node_id == &NodeId::from(ObjectId::AggregateFunction_DeltaBounds) {
        Some(AggregateKind::DeltaBounds)
    } else if node_id == &NodeId::from(ObjectId::AggregateFunction_DurationInStateZero) {
        Some(AggregateKind::DurationInStateZero)
    } else if node_id == &NodeId::from(ObjectId::AggregateFunction_DurationInStateNonZero) {
        Some(AggregateKind::DurationInStateNonZero)
    } else if node_id == &NodeId::from(ObjectId::AggregateFunction_WorstQuality2) {
        Some(AggregateKind::WorstQuality2)
    } else if node_id == &NodeId::from(ObjectId::AggregateFunction_StandardDeviationSample) {
        Some(AggregateKind::StandardDeviationSample)
    } else if node_id == &NodeId::from(ObjectId::AggregateFunction_VarianceSample) {
        Some(AggregateKind::VarianceSample)
    } else if node_id == &NodeId::from(ObjectId::AggregateFunction_StandardDeviationPopulation) {
        Some(AggregateKind::StandardDeviationPopulation)
    } else if node_id == &NodeId::from(ObjectId::AggregateFunction_VariancePopulation) {
        Some(AggregateKind::VariancePopulation)
    } else if node_id == &NodeId::from(ObjectId::AggregateFunction_DurationGood) {
        Some(AggregateKind::DurationGood)
    } else if node_id == &NodeId::from(ObjectId::AggregateFunction_DurationBad) {
        Some(AggregateKind::DurationBad)
    } else if node_id == &NodeId::from(ObjectId::AggregateFunction_PercentGood) {
        Some(AggregateKind::PercentGood)
    } else if node_id == &NodeId::from(ObjectId::AggregateFunction_PercentBad) {
        Some(AggregateKind::PercentBad)
    } else if node_id == &NodeId::from(ObjectId::AggregateFunction_Minimum2) {
        Some(AggregateKind::Minimum2)
    } else if node_id == &NodeId::from(ObjectId::AggregateFunction_Maximum2) {
        Some(AggregateKind::Maximum2)
    } else if node_id == &NodeId::from(ObjectId::AggregateFunction_MinimumActualTime2) {
        Some(AggregateKind::MinimumActualTime2)
    } else if node_id == &NodeId::from(ObjectId::AggregateFunction_MaximumActualTime2) {
        Some(AggregateKind::MaximumActualTime2)
    } else if node_id == &NodeId::from(ObjectId::AggregateFunction_Range2) {
        Some(AggregateKind::Range2)
    } else if node_id == &NodeId::from(ObjectId::AggregateFunction_MinimumActualTime) {
        Some(AggregateKind::MinimumActualTime)
    } else if node_id == &NodeId::from(ObjectId::AggregateFunction_MaximumActualTime) {
        Some(AggregateKind::MaximumActualTime)
    } else if node_id == &NodeId::from(ObjectId::AggregateFunction_WorstQuality) {
        Some(AggregateKind::WorstQuality)
    } else {
        None
    }
}

fn processed_data_value(sample: &ProcessedSample, timestamps: TimestampsToReturn) -> DataValue {
    let timestamp = system_time_to_datetime(sample.timestamp);
    let (source_timestamp, server_timestamp) = match timestamps {
        TimestampsToReturn::Source => (Some(timestamp), None),
        TimestampsToReturn::Server => (None, Some(timestamp)),
        TimestampsToReturn::Both => (Some(timestamp), Some(timestamp)),
        TimestampsToReturn::Neither | TimestampsToReturn::Invalid => (None, None),
    };
    let value = match sample.value {
        AggregateValue::Double(value) => Variant::Double(value),
        AggregateValue::Int32(value) => Variant::Int32(value),
        AggregateValue::UInt32(value) => Variant::UInt32(value),
        AggregateValue::StatusCode(value) => Variant::StatusCode(value),
    };
    DataValue {
        value: Some(value),
        status: Some(historical_status(
            quality_to_status(sample.quality),
            StatusCodeValueType::Calculated,
        )),
        source_timestamp,
        source_picoseconds: None,
        server_timestamp,
        server_picoseconds: None,
    }
}

fn at_time_bad_no_data(
    requested_at: std::time::SystemTime,
    timestamps: TimestampsToReturn,
) -> DataValue {
    let source_timestamp = matches!(
        timestamps,
        TimestampsToReturn::Source | TimestampsToReturn::Both
    )
    .then(|| system_time_to_datetime(requested_at));
    DataValue {
        value: None,
        status: Some(StatusCode::BadNoData),
        source_timestamp,
        source_picoseconds: None,
        server_timestamp: None,
        server_picoseconds: None,
    }
}

fn history_data_value(
    sample: &HistorySample,
    timestamps: TimestampsToReturn,
    structure: Option<&CompiledStruct>,
) -> DataValue {
    history_data_value_with_type(sample, timestamps, StatusCodeValueType::Raw, structure)
}

fn history_data_value_with_type(
    sample: &HistorySample,
    timestamps: TimestampsToReturn,
    value_type: StatusCodeValueType,
    structure: Option<&CompiledStruct>,
) -> DataValue {
    let source = system_time_to_datetime(sample.timestamp);
    let server = system_time_to_datetime(sample.received_at);
    let (source_timestamp, server_timestamp) = match timestamps {
        TimestampsToReturn::Source => (Some(source), None),
        TimestampsToReturn::Server => (None, Some(server)),
        TimestampsToReturn::Both => (Some(source), Some(server)),
        TimestampsToReturn::Neither | TimestampsToReturn::Invalid => (None, None),
    };
    DataValue {
        value: Some(point_value_to_variant_with_codec(&sample.value, structure)),
        status: Some(historical_status(
            quality_to_status(sample.quality),
            value_type,
        )),
        source_timestamp,
        source_picoseconds: None,
        server_timestamp,
        server_picoseconds: None,
    }
}

fn historical_status(status: StatusCode, value_type: StatusCodeValueType) -> StatusCode {
    status
        .set_info_type(StatusCodeInfoType::DataValue)
        .set_value_type(value_type)
}
