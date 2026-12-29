//! Server 生命周期：单实例构建、地址空间装配、PointStore 通知桥接与多实例同步入口。

use std::{
    collections::{HashMap, HashSet},
    path::{Path, PathBuf},
    sync::{
        Arc, RwLock,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

use anyhow::{Context, Result, bail};
use comm_config::{OpcuaConfig, OpcuaConnections};
use comm_core::source::{PointValueSource, SourceRuntimeContext};
use comm_core::{PointStore, PointValue, PointValueUpdate, WriteBackQueue};
use comm_points::{EventFieldType, EventTypeConfig, PointConfig, PointDataType, PointsConfig};
use opcua::{
    crypto::SecurityPolicy as UaSecurityPolicy,
    server::{
        ServerBuilder, ServerHandle, ServerUserToken,
        address_space::{
            AccessLevel, DataTypeBuilder, EventNotifier, ObjectBuilder, ObjectTypeBuilder,
            VariableBuilder,
        },
    },
    types::{
        AttributeId, DataTypeId, EUInformation, EnumDefinition, EnumField, EnumValueType,
        ExtensionObject, LocalizedText, MessageSecurityMode, NodeId, ObjectId, ObjectTypeId,
        QualifiedName, Range, ReferenceTypeId, StructureDefinition, StructureField, StructureType,
        VariableTypeId, Variant, custom::DynamicTypeLoader,
    },
};
use tokio::net::TcpListener;
use tokio_util::sync::CancellationToken;

use crate::client::NodeRef;
use crate::client::attributes::{StructFieldKind, StructFieldMeta, StructSchema};
use crate::error::OpcuaError;
use crate::lds::{LdsRegistration, LdsRegistrationInfo, advertised_endpoint};
use crate::mapping::{point_data_value_with_codec, point_value_to_variant};
use crate::mdns::MdnsRegistration;
use crate::runtime::TaskManager;
use crate::security::{PkiLayout, SecurityMode, SecurityPolicy, SecuritySettings};
use crate::server::auth::LabAuthManager;
use crate::server::node_manager::{
    DiagnosticKind, LabNodeManager, LabNodeManagerBuilder, PointBinding, ServerShared,
    node_manager_builder,
};
use crate::server::values::point_initial_value;
use crate::structure::CompiledStruct;
use crate::{
    DIAGNOSTICS_OBJECT_ID, EVENT_TRIGGERS_NODE_ID, EXTERNAL_WRITES_NODE_ID, METHOD_CALLS_NODE_ID,
    METHOD_REJECTS_NODE_ID, POINT_COUNT_NODE_ID, SESSION_COUNT_NODE_ID, SIMULATION_UPDATES_NODE_ID,
    UPTIME_NODE_ID, WRITE_REJECTS_NODE_ID,
};

/// 历史数据过期清扫周期：定期释放内存窗口与 SQLite 中已超过 `retention_secs` 的行。
const HISTORY_SWEEP_INTERVAL: Duration = Duration::from_secs(60);

/// 陈旧阈值后台清扫周期：决定无新样本时 `Good → Uncertain` 订阅通知的最大延迟。
const STALE_SWEEP_INTERVAL: Duration = Duration::from_millis(100);

/// 运行中的单个 OPC UA Server 实例。
pub struct RunningServer {
    endpoint: String,
    secure_endpoint: String,
    handle: ServerHandle,
    cancel: CancellationToken,
    tasks: TaskManager,
    pub shared: ServerShared,
    node_manager: Arc<LabNodeManager>,
    auth: Arc<LabAuthManager>,
    history_base_dir: PathBuf,
    lds_registration: Option<LdsRegistration>,
    mdns_registrations: Vec<MdnsRegistration>,
    _pki: PkiLayout,
}

impl RunningServer {
    pub fn endpoint(&self) -> &str {
        &self.endpoint
    }

    pub fn secure_endpoint(&self) -> &str {
        &self.secure_endpoint
    }

    pub fn handle(&self) -> &ServerHandle {
        &self.handle
    }

    pub fn shared(&self) -> &ServerShared {
        &self.shared
    }

    /// 热更新历史配置：重新读取 `[history]` 与点位级历史开关，保留旧存储中仍启用的
    /// 内存样本/事件窗口，并同步更新地址空间节点的 `Historizing`、`AccessLevel` /
    /// `UserAccessLevel` 与事件源 `EventNotifier`。
    ///
    /// 仅处理历史配置与点位历史开关，不重载对象/点位/事件节点结构；点位结构变化仍应
    /// 走完整配置重载流程。SQLite 相对路径按服务端启动时的配置目录解析。
    pub fn reload_history(&self, points: &PointsConfig) -> Result<()> {
        let old_history = self.shared.history_store();
        let old_event_history = self.shared.event_history_store();
        if let Some(history) = &old_history {
            history.flush_sqlite();
        }
        if let Some(event_history) = &old_event_history {
            event_history.flush_sqlite();
        }

        let history_sqlite = if points.history.enabled {
            crate::server::history_sqlite::open_from_config(points, &self.history_base_dir)
                .map_err(|error| {
                    OpcuaError::Configuration(format!("重载历史配置失败: {error:#}"))
                })?
        } else {
            None
        };
        let new_history = if points.history.enabled {
            crate::server::history::HistoryStore::from_config_with_sqlite(
                points,
                history_sqlite.clone(),
            )
            .map_err(|error| OpcuaError::Configuration(format!("重载历史配置失败: {error:#}")))?
            .map(Arc::new)
        } else {
            None
        };
        if let (Some(new), Some(old)) = (new_history.as_ref(), old_history.as_ref()) {
            new.merge_from(old);
        }

        let new_event_history = if new_history.is_some() {
            let store = crate::server::event_history::EventHistoryStore::from_config_with_sqlite(
                points,
                history_sqlite,
            )
            .map_err(|error| OpcuaError::Configuration(format!("重载事件历史失败: {error:#}")))?;
            if let (Some(new), Some(old)) = (store.as_ref(), old_event_history.as_ref()) {
                new.merge_from(old);
            }
            store.map(Arc::new)
        } else {
            None
        };
        if let Some(event_history) = &new_event_history {
            event_history.set_event_type_parents(event_type_parent_map(points, &self.shared));
        }
        self.shared
            .replace_history_stores(new_history.clone(), new_event_history.clone());

        let bindings = self
            .shared
            .bindings
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        let points_by_id: HashMap<&str, _> = points
            .points
            .iter()
            .map(|point| (point.id.as_str(), point))
            .collect();
        let mut updates = Vec::with_capacity(bindings.len() * 3 + 4);
        for (node_id, binding) in &bindings {
            let enabled = new_history
                .as_ref()
                .is_some_and(|history| history.point_enabled(&binding.point_id));
            let point = points_by_id.get(binding.point_id.as_str()).copied();
            let base_bits = point.map_or_else(
                || comm_points::AccessLevel::from_point_access(binding.access).bits(),
                |point| point.access_level().bits(),
            );
            let mut bits = base_bits;
            if enabled {
                bits |= crate::server::history::HISTORY_READ_BIT
                    | crate::server::history::HISTORY_WRITE_BIT;
            }
            let access = AccessLevel::from_bits_truncate(bits);
            if let Some(point) = point {
                self.auth.register_point(node_id.clone(), point, enabled);
            } else {
                self.auth.set_point_history(node_id, enabled);
            }
            updates.push((
                node_id.clone(),
                AttributeId::Historizing,
                Variant::Boolean(enabled),
            ));
            updates.push((
                node_id.clone(),
                AttributeId::AccessLevel,
                Variant::Byte(access.bits()),
            ));
            updates.push((
                node_id.clone(),
                AttributeId::UserAccessLevel,
                Variant::Byte(access.bits()),
            ));
        }
        let event_history_enabled = new_history.is_some();
        let event_sources = self
            .shared
            .event_sources
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        for node_id in event_sources.values() {
            let mut notifier = EventNotifier::SUBSCRIBE_TO_EVENTS;
            if event_history_enabled {
                notifier |= EventNotifier::HISTORY_READ | EventNotifier::HISTORY_WRITE;
            }
            updates.push((
                node_id.clone(),
                AttributeId::EventNotifier,
                Variant::Byte(notifier.bits()),
            ));
        }
        if !updates.is_empty() {
            self.node_manager
                .set_attributes(
                    self.handle.subscriptions(),
                    updates
                        .iter()
                        .map(|(node_id, attribute, value)| (node_id, *attribute, value.clone())),
                )
                .map_err(|status| {
                    OpcuaError::Internal(format!("更新历史节点属性失败: {status:?}"))
                })?;
        }
        Ok(())
    }

    /// 热更新逐点陈旧阈值策略（点位级 > 数据源级 > 全局），保留会话、订阅与已有点位值。
    ///
    /// 候选配置先做完整点位校验（含 1ms～7 天阈值范围）；后台陈旧清扫会在下一轮
    /// 比较新策略与上次已上报质量，并补发 `Good → Uncertain` 或阈值放宽后的恢复通知。
    pub fn reload_freshness(&self, points: &PointsConfig) -> Result<()> {
        comm_points::validate_points(points).map_err(|error| {
            OpcuaError::Configuration(format!("重载陈旧阈值配置失败: {error:#}"))
        })?;
        self.shared.freshness.refresh(points);
        // 同步刷新点位 `StaleAfterMs` 属性，保证已连接客户端重新 Browse/读取元数据时
        // 看到热更新后的阈值；不在点位表内的历史/孤立属性节点不受影响。
        let updates: Vec<(NodeId, AttributeId, Variant)> = {
            let bindings = self
                .shared
                .bindings
                .read()
                .unwrap_or_else(|e| e.into_inner());
            bindings
                .iter()
                .map(|(node_id, binding)| {
                    let property_id = NodeId::new(
                        node_id.namespace,
                        format!(
                            "{}.__meta.{}",
                            binding.point_id,
                            crate::PROPERTY_STALE_AFTER_MS
                        )
                        .as_str(),
                    );
                    (
                        property_id,
                        AttributeId::Value,
                        Variant::UInt64(
                            self.shared.freshness.stale_after_ms_for(&binding.point_id),
                        ),
                    )
                })
                .collect()
        };
        if !updates.is_empty() {
            self.node_manager
                .set_attributes(
                    self.handle.subscriptions(),
                    updates
                        .iter()
                        .map(|(node_id, attribute, value)| (node_id, *attribute, value.clone())),
                )
                .map_err(|status| {
                    OpcuaError::Internal(format!("更新逐点陈旧阈值属性失败: {status:?}"))
                })?;
        }
        Ok(())
    }

    /// 取消并等待服务端主任务、PointStore 通知任务与 LDS 注册任务退出，
    /// 最后向 LDS 发送 `is_online = false` 注销（失败只告警，不影响停服）。
    pub async fn shutdown(mut self) -> Result<()> {
        self.cancel.cancel();
        let report = self.tasks.shutdown_all(Duration::from_secs(3)).await;
        if let Some(registration) = self.lds_registration.clone() {
            let target = format!(
                "{} -> {}",
                registration.info().server_uri,
                registration.lds_url()
            );
            let outcome = tokio::task::spawn_blocking(move || registration.unregister_once()).await;
            match outcome {
                Ok(Ok(())) => comm_core::log_out!("[LDS] 已注销 {target}"),
                Ok(Err(error)) => {
                    comm_core::log_err!("[LDS] 注销 {target} 失败（LDS 可能已停止）: {error:#}")
                }
                Err(error) => comm_core::log_err!("[LDS] 注销任务异常（{target}）: {error}"),
            }
        }
        // 等待后台 SQLite 历史写线程提交已排队的样本/事件，避免停服退出时丢失尾部写入。
        let history = self.shared.history_store();
        let event_history = self.shared.event_history_store();
        let flushed = tokio::task::spawn_blocking(move || {
            if let Some(history) = history {
                history.flush_sqlite();
            }
            if let Some(event_history) = event_history {
                event_history.flush_sqlite();
            }
        })
        .await;
        if let Err(error) = flushed {
            comm_core::log_err!("[History] 停服等待 SQLite 写入失败: {error}");
        }
        // 显式释放 mDNS 句柄：Drop 会注销服务并关闭 daemon（失败只忽略，不影响停服）。
        drop(std::mem::take(&mut self.mdns_registrations));
        if !report.failed.is_empty() {
            bail!(
                "Server 关闭任务异常: {}",
                report
                    .failed
                    .iter()
                    .map(|(name, error)| format!("{name}: {error}"))
                    .collect::<Vec<_>>()
                    .join("; ")
            );
        }
        Ok(())
    }
}

impl Drop for RunningServer {
    fn drop(&mut self) {
        self.cancel.cancel();
    }
}

/// 解析 `opc.tcp://host:port/path`。
fn parse_endpoint(endpoint: &str) -> Result<(String, u16, String)> {
    let rest = endpoint
        .strip_prefix("opc.tcp://")
        .with_context(|| format!("不支持的 OPC UA 端点格式: {endpoint}"))?;
    let (authority, path) = match rest.split_once('/') {
        Some((authority, path)) => (authority, format!("/{path}")),
        None => (rest, "/".to_owned()),
    };
    let (host, port) = authority
        .rsplit_once(':')
        .with_context(|| format!("端点缺少端口: {endpoint}"))?;
    let host = host
        .trim_start_matches('[')
        .trim_end_matches(']')
        .to_owned();
    anyhow::ensure!(!host.is_empty(), "端点主机为空: {endpoint}");
    let port: u16 = port
        .parse()
        .with_context(|| format!("端口中不是合法数字: {endpoint}"))?;
    Ok((host, port, path))
}

fn security_settings(opcua: &OpcuaConfig) -> Result<SecuritySettings> {
    let settings = SecuritySettings::from_config(opcua)
        .map_err(|error| OpcuaError::Configuration(format!("{error:#}")))?;
    settings
        .validate_server_security()
        .map_err(|error| OpcuaError::Configuration(format!("{error:#}")))?;
    Ok(settings)
}

fn user_credentials(security: &SecuritySettings) -> Vec<(String, String)> {
    let mut users = security
        .users
        .iter()
        .map(|user| (user.username.clone(), user.password.clone()))
        .collect::<Vec<_>>();
    if users.is_empty()
        && let (Some(username), Some(password)) =
            (security.username.clone(), security.password.clone())
    {
        users.push((username, password));
    }
    users
}

/// 确保共享 PointStore 含配置点位（幂等），并登记访问能力/写入限制元数据。
pub fn sync_points_to_store(store: &PointStore, points: &PointsConfig) -> Result<()> {
    for point in &points.points {
        let value = point_initial_value(point, &points.enums, &points.struct_types)
            .with_context(|| format!("点位 {} 初始值无效", point.id))?;
        match store.register(&point.id, value) {
            Ok(()) | Err(comm_core::PointError::AlreadyExists(_)) => {}
            Err(error) => bail!("注册点位 {} 到 PointStore 失败: {error}", point.id),
        }
        let metadata = comm_core::PointMetadata {
            access: point.access_level(),
            engineering_unit: point.engineering_unit_domain(),
            engineering_range: point.engineering_range,
            write_limits: point.effective_write_limits(),
        };
        store
            .register_metadata(point.id.clone(), metadata)
            .with_context(|| format!("登记点位 {} 元数据失败", point.id))?;
    }
    Ok(())
}

fn ns_for(shared: &ServerShared, ns_uri: Option<&str>, primary: &str) -> Result<u16> {
    let uri = ns_uri.unwrap_or(primary);
    shared
        .namespaces
        .read()
        .unwrap_or_else(|e| e.into_inner())
        .get(uri)
        .copied()
        .with_context(|| format!("命名空间 URI 未在 Server 中注册: {uri}"))
}

fn add_string_property(
    space: &mut opcua::server::address_space::AddressSpace,
    parent: &NodeId,
    namespace: u16,
    owner_id: &str,
    property: &str,
    value: String,
) {
    add_property_value(
        space,
        parent,
        namespace,
        owner_id,
        property,
        Variant::String(value.as_str().into()),
        DataTypeId::String,
    );
}

fn add_property_value(
    space: &mut opcua::server::address_space::AddressSpace,
    parent: &NodeId,
    namespace: u16,
    owner_id: &str,
    property: &str,
    value: Variant,
    data_type: impl Into<NodeId>,
) {
    let node_id = NodeId::new(namespace, format!("{owner_id}.__meta.{property}").as_str());
    let _ = VariableBuilder::new(&node_id, property, property)
        .value(value)
        .data_type(data_type.into())
        .access_level(AccessLevel::CURRENT_READ)
        .user_access_level(AccessLevel::CURRENT_READ)
        .has_type_definition(opcua::types::VariableTypeId::PropertyType)
        .property_of(parent.clone())
        .insert(&mut *space);
}

/// 注册配置级自定义枚举 DataType：
/// - DataType 节点（`Enumeration` 子类型，携带 `EnumDefinition` 属性）；
/// - `EnumValues` 属性（`EnumValueType[]`，支持任意 Int32 值）；
/// - 取值连续为 `0..n-1` 时额外挂标准 `EnumStrings` 属性。
fn populate_enums(
    space: &mut opcua::server::address_space::AddressSpace,
    shared: &ServerShared,
    opcua: &OpcuaConfig,
    points: &PointsConfig,
) -> Result<HashMap<String, NodeId>> {
    let primary_uri = opcua.primary_namespace().to_owned();
    let mut enum_nodes = HashMap::new();
    for enum_config in &points.enums {
        let ns = ns_for(shared, enum_config.namespace.as_deref(), &primary_uri)?;
        let node_id = NodeId::new(ns, enum_config.id.as_str());
        let mut ordered: Vec<&comm_points::EnumVariantConfig> =
            enum_config.variants.iter().collect();
        ordered.sort_by_key(|variant| variant.value);
        let fields = ordered
            .iter()
            .map(|variant| {
                let label = variant.display_name.as_deref().unwrap_or(&variant.name);
                EnumField {
                    value: i64::from(variant.value),
                    display_name: LocalizedText::new("zh-CN", label),
                    description: LocalizedText::new("zh-CN", label),
                    name: variant.name.as_str().into(),
                }
            })
            .collect::<Vec<_>>();
        let definition = EnumDefinition {
            fields: Some(fields),
        };
        let inserted = DataTypeBuilder::new(
            &node_id,
            enum_config.browse_name(),
            enum_config.display_name.as_str(),
        )
        .subtype_of(DataTypeId::Enumeration)
        .data_type_definition(definition.into())
        .insert(&mut *space);
        anyhow::ensure!(
            inserted,
            "创建枚举类型节点 {}（{node_id}）失败",
            enum_config.id
        );

        let values_node = NodeId::new(ns, format!("{}.EnumValues", enum_config.id).as_str());
        let values = ordered
            .iter()
            .map(|variant| {
                let label = variant.display_name.as_deref().unwrap_or(&variant.name);
                EnumValueType {
                    value: i64::from(variant.value),
                    display_name: LocalizedText::new("zh-CN", label),
                    description: LocalizedText::new("zh-CN", label),
                }
            })
            .collect::<Vec<_>>();
        let inserted = VariableBuilder::new(&values_node, "EnumValues", "EnumValues")
            .value(Variant::from(values))
            .data_type(DataTypeId::EnumValueType)
            .value_rank(1)
            .access_level(AccessLevel::CURRENT_READ)
            .user_access_level(AccessLevel::CURRENT_READ)
            .has_type_definition(VariableTypeId::PropertyType)
            .property_of(node_id.clone())
            .insert(&mut *space);
        anyhow::ensure!(inserted, "创建枚举 {} 的 EnumValues 失败", enum_config.id);

        let contiguous = ordered
            .iter()
            .enumerate()
            .all(|(index, variant)| variant.value == index as i32);
        if contiguous {
            let strings_node = NodeId::new(ns, format!("{}.EnumStrings", enum_config.id).as_str());
            let texts = ordered
                .iter()
                .map(|variant| {
                    LocalizedText::new(
                        "zh-CN",
                        variant.display_name.as_deref().unwrap_or(&variant.name),
                    )
                })
                .collect::<Vec<_>>();
            let inserted = VariableBuilder::new(&strings_node, "EnumStrings", "EnumStrings")
                .value(Variant::from(texts))
                .data_type(DataTypeId::LocalizedText)
                .value_rank(1)
                .access_level(AccessLevel::CURRENT_READ)
                .user_access_level(AccessLevel::CURRENT_READ)
                .has_type_definition(VariableTypeId::PropertyType)
                .property_of(node_id.clone())
                .insert(&mut *space);
            anyhow::ensure!(inserted, "创建枚举 {} 的 EnumStrings 失败", enum_config.id);
        }
        enum_nodes.insert(enum_config.id.clone(), node_id);
    }
    Ok(enum_nodes)
}

/// 注册配置级结构 DataType：
/// - DataType 节点（`Structure` 或其配置内父类型子类型，携带 `StructureDefinition`）；
/// - `Default Binary` 编码对象节点（`DataTypeEncodingType`），并通过 `HasEncoding` 关联。
fn populate_structures(
    space: &mut opcua::server::address_space::AddressSpace,
    shared: &ServerShared,
    opcua: &OpcuaConfig,
    points: &PointsConfig,
    enum_nodes: &HashMap<String, NodeId>,
) -> Result<HashMap<String, NodeId>> {
    let primary_uri = opcua.primary_namespace().to_owned();
    let mut resolved: HashMap<String, NodeId> = HashMap::new();
    let mut pending: Vec<&comm_points::StructTypeConfig> = points.struct_types.iter().collect();
    while !pending.is_empty() {
        let before = pending.len();
        let mut unresolved = Vec::new();
        for struct_type in pending {
            let ns = ns_for(shared, struct_type.namespace.as_deref(), &primary_uri)?;
            let super_type = match struct_type.super_type.as_deref() {
                None => NodeId::from(DataTypeId::Structure),
                Some(text) => {
                    if let Some(parent) = points.struct_type_by_reference(text) {
                        if let Some(parent_node) = resolved.get(&parent.id) {
                            parent_node.clone()
                        } else {
                            unresolved.push(struct_type);
                            continue;
                        }
                    } else {
                        text.parse::<NodeId>().with_context(|| {
                            format!(
                                "StructType {} 的 super_type 无法解析: {text}",
                                struct_type.id
                            )
                        })?
                    }
                }
            };
            let mut waiting_nested = false;
            for field in &struct_type.fields {
                if field.data_type != PointDataType::Structure {
                    continue;
                }
                let nested_name = field.struct_type.as_deref().with_context(|| {
                    format!(
                        "结构 {} 字段 {} 缺少 struct_type",
                        struct_type.id, field.name
                    )
                })?;
                let nested = points
                    .struct_type_by_reference(nested_name)
                    .with_context(|| {
                        format!(
                            "结构 {} 字段 {} 引用的结构类型 {nested_name} 不存在",
                            struct_type.id, field.name
                        )
                    })?;
                if !resolved.contains_key(&nested.id) {
                    waiting_nested = true;
                    break;
                }
            }
            if waiting_nested {
                unresolved.push(struct_type);
                continue;
            }
            let node_id = NodeId::new(ns, struct_type.id.as_str());
            let encoding_node_id = NodeId::new(
                ns,
                format!("{}__Encoding_DefaultBinary", struct_type.id).as_str(),
            );
            let mut fields = Vec::with_capacity(struct_type.fields.len());
            for field in &struct_type.fields {
                let field_type = match field.data_type {
                    PointDataType::Enum => {
                        let enum_type = field.enum_type.as_deref().with_context(|| {
                            format!("结构 {} 字段 {} 缺少 enum_type", struct_type.id, field.name)
                        })?;
                        enum_nodes.get(enum_type).cloned().with_context(|| {
                            format!(
                                "结构 {} 字段 {} 引用的枚举类型 {enum_type} 未注册",
                                struct_type.id, field.name
                            )
                        })?
                    }
                    PointDataType::Structure => {
                        let nested_name = field.struct_type.as_deref().with_context(|| {
                            format!(
                                "结构 {} 字段 {} 缺少 struct_type",
                                struct_type.id, field.name
                            )
                        })?;
                        let nested =
                            points
                                .struct_type_by_reference(nested_name)
                                .with_context(|| {
                                    format!(
                                        "结构 {} 字段 {} 引用的结构类型 {nested_name} 不存在",
                                        struct_type.id, field.name
                                    )
                                })?;
                        resolved.get(&nested.id).cloned().with_context(|| {
                            format!(
                                "结构 {} 字段 {} 引用的结构类型 {nested_name} 未注册",
                                struct_type.id, field.name
                            )
                        })?
                    }
                    PointDataType::Boolean
                    | PointDataType::Int32
                    | PointDataType::Int64
                    | PointDataType::Double
                    | PointDataType::String
                    | PointDataType::DoubleArray
                    | PointDataType::Int32Array => {
                        crate::mapping::data_type_node_id(field.data_type)
                    }
                    other => bail!(
                        "结构 {} 字段 {} 不支持数据类型 {other:?}",
                        struct_type.id,
                        field.name
                    ),
                };
                let description = field.description.as_deref().unwrap_or(&field.name);
                fields.push(StructureField {
                    name: field.name.as_str().into(),
                    description: LocalizedText::new("zh-CN", description),
                    data_type: field_type,
                    value_rank: if field.data_type == PointDataType::Structure {
                        field.value_rank.unwrap_or(-1)
                    } else {
                        field.data_type.value_rank().unwrap_or(-1)
                    },
                    array_dimensions: None,
                    max_string_length: 0,
                    is_optional: field.optional,
                });
            }
            let structure_type = if struct_type.fields.iter().any(|field| field.optional) {
                StructureType::StructureWithOptionalFields
            } else {
                StructureType::Structure
            };
            let definition = StructureDefinition {
                default_encoding_id: encoding_node_id.clone(),
                base_data_type: NodeId::from(DataTypeId::Structure),
                structure_type,
                fields: Some(fields),
            };
            let inserted = DataTypeBuilder::new(
                &node_id,
                struct_type.browse_name(),
                struct_type.display_name.as_str(),
            )
            .subtype_of(super_type)
            .data_type_definition(definition.into())
            .insert(&mut *space);
            anyhow::ensure!(
                inserted,
                "创建结构类型节点 {}（{node_id}）失败",
                struct_type.id
            );
            let encoding_inserted =
                ObjectBuilder::new(&encoding_node_id, "Default Binary", "Default Binary")
                    .has_type_definition(ObjectTypeId::DataTypeEncodingType)
                    .insert(&mut *space);
            anyhow::ensure!(
                encoding_inserted,
                "创建结构类型 {} 的默认二进制编码节点失败",
                struct_type.id
            );
            space.insert_reference(&node_id, &encoding_node_id, ReferenceTypeId::HasEncoding);
            resolved.insert(struct_type.id.clone(), node_id);
        }
        anyhow::ensure!(
            unresolved.len() < before,
            "StructType super_type 或嵌套结构字段无法解析：依赖不存在或存在循环引用"
        );
        pending = unresolved;
    }
    Ok(resolved)
}

/// 注册配置级自定义 EventType 节点（ObjectType + HasSubtype + 字段 Property），
/// 并把配置 ID → NodeId 写入共享映射供事件监控任务引用。
fn populate_event_types(
    space: &mut opcua::server::address_space::AddressSpace,
    shared: &ServerShared,
    opcua: &OpcuaConfig,
    points: &PointsConfig,
) -> Result<()> {
    let primary_uri = opcua.primary_namespace().to_owned();
    let mut pending: Vec<&EventTypeConfig> = points.event_types.iter().collect();
    let mut resolved: HashMap<String, NodeId> = HashMap::new();

    while !pending.is_empty() {
        let mut next_pending = Vec::new();
        let mut progress = false;
        for event_type in pending {
            let ns = ns_for(shared, event_type.namespace.as_deref(), &primary_uri)?;
            let super_type = match event_type.super_type.as_deref() {
                None => NodeId::from(ObjectTypeId::BaseEventType),
                Some(text) => {
                    if let Some(parent) = points.event_type_by_reference(text) {
                        let Some(node_id) = resolved.get(&parent.id).cloned() else {
                            next_pending.push(event_type);
                            continue;
                        };
                        node_id
                    } else {
                        text.parse::<NodeId>().with_context(|| {
                            format!("EventType {} 的 super_type 无法解析: {text}", event_type.id)
                        })?
                    }
                }
            };
            let node_id = NodeId::new(ns, event_type.id.as_str());
            let mut builder = ObjectTypeBuilder::new(
                &node_id,
                event_type.browse_name(),
                event_type.display_name.as_str(),
            )
            .subtype_of(super_type)
            .is_abstract(false);
            if let Some(description) = event_type.description.as_deref() {
                builder = builder.description(description);
            }
            if !builder.insert(&mut *space) {
                bail!("创建 EventType {}（{}）失败", event_type.id, node_id);
            }
            for field in &event_type.fields {
                let field_node_id =
                    NodeId::new(ns, format!("{}.{}", event_type.id, field.name).as_str());
                let data_type = match field.data_type {
                    EventFieldType::Boolean => DataTypeId::Boolean,
                    EventFieldType::Int32 | EventFieldType::Int32Array => DataTypeId::Int32,
                    EventFieldType::Int64 => DataTypeId::Int64,
                    EventFieldType::Double | EventFieldType::DoubleArray => DataTypeId::Double,
                    EventFieldType::String => DataTypeId::String,
                };
                let value_rank = if field.data_type.is_array() { 1 } else { -1 };
                let mut field_builder = VariableBuilder::new(
                    &field_node_id,
                    QualifiedName::new(0, field.name.as_str()),
                    field.name.as_str(),
                )
                .data_type(data_type)
                .value_rank(value_rank)
                .access_level(AccessLevel::CURRENT_READ)
                .user_access_level(AccessLevel::CURRENT_READ)
                .has_type_definition(VariableTypeId::PropertyType)
                .property_of(node_id.clone());
                if let Some(description) = field.description.as_deref() {
                    field_builder = field_builder.description(description);
                }
                if !field_builder.insert(&mut *space) {
                    bail!(
                        "创建 EventType {} 字段 {}（{}）失败",
                        event_type.id,
                        field.name,
                        field_node_id
                    );
                }
            }
            resolved.insert(event_type.id.clone(), node_id);
            progress = true;
        }
        if !progress {
            let unresolved = next_pending
                .iter()
                .map(|event_type| event_type.id.as_str())
                .collect::<Vec<_>>()
                .join(", ");
            bail!("EventType super_type 无法解析（父类型不存在或存在循环依赖）: {unresolved}");
        }
        pending = next_pending;
    }

    *shared
        .event_types
        .write()
        .unwrap_or_else(|e| e.into_inner()) = resolved;
    Ok(())
}

/// 构建事件类型子类 → 父类映射，供事件历史 `OfType` 过滤沿继承链判断。
fn event_type_parent_map(points: &PointsConfig, shared: &ServerShared) -> HashMap<NodeId, NodeId> {
    let resolved = shared.event_types.read().unwrap_or_else(|e| e.into_inner());
    let mut parents = HashMap::new();
    for event_type in &points.event_types {
        let Some(child) = resolved.get(&event_type.id) else {
            continue;
        };
        let parent = match event_type.super_type.as_deref() {
            None => Some(NodeId::from(ObjectTypeId::BaseEventType)),
            Some(text) => points
                .event_type_by_reference(text)
                .and_then(|parent| resolved.get(&parent.id).cloned())
                .or_else(|| text.parse::<NodeId>().ok()),
        };
        if let Some(parent) = parent {
            parents.insert(child.clone(), parent);
        }
    }
    parents
}

fn populate_address_space(
    node_manager: &LabNodeManager,
    shared: &ServerShared,
    auth: &LabAuthManager,
    opcua: &OpcuaConfig,
    points: &PointsConfig,
) -> Result<HashMap<String, Arc<CompiledStruct>>> {
    let primary_uri = opcua.primary_namespace().to_owned();
    let mut space = node_manager.address_space().write();
    let mut object_nodes: HashMap<String, NodeId> = HashMap::new();
    let event_source_ids: HashSet<&str> = points
        .events
        .iter()
        .map(|rule| rule.source.as_str())
        .collect();

    // 0. 自定义 EventType（先于事件源对象，便于客户端按类型定义选择字段）。
    populate_event_types(&mut space, shared, opcua, points)?;

    // 0.5 自定义枚举 DataType（Enumeration 子类型 + EnumDefinition + EnumValues/EnumStrings）。
    let enum_nodes = populate_enums(&mut space, shared, opcua, points)?;

    // 0.6 自定义结构 DataType（Structure 子类型 + StructureDefinition + 默认二进制编码节点）。
    let struct_nodes = populate_structures(&mut space, shared, opcua, points, &enum_nodes)?;
    let struct_codecs = build_structure_codecs(points, &struct_nodes, &enum_nodes)?;

    // 1. Objects（先全部挂在 ObjectsFolder，再补父子 Organizes 引用）。
    for object in &points.objects {
        let ns = ns_for(shared, object.namespace.as_deref(), &primary_uri)?;
        let node_id = NodeId::new(ns, object.id.as_str());
        let mut builder = ObjectBuilder::new(
            &node_id,
            object.browse_name.as_str(),
            object.display_name.as_str(),
        )
        .organized_by(ObjectId::ObjectsFolder);
        if let Some(description) = object.description.as_deref() {
            builder = builder.description(description);
        }
        if event_source_ids.contains(object.id.as_str()) {
            let mut notifier = EventNotifier::SUBSCRIBE_TO_EVENTS;
            if shared.event_history_store().is_some() {
                notifier |= EventNotifier::HISTORY_READ | EventNotifier::HISTORY_WRITE;
            }
            builder = builder.event_notifier(notifier);
        }
        builder.insert(&mut *space);
        if let Some(description) = object.description.as_deref() {
            add_string_property(
                &mut space,
                &node_id,
                ns,
                &object.id,
                crate::PROPERTY_DESCRIPTION,
                description.to_owned(),
            );
        }
        object_nodes.insert(object.id.clone(), node_id);
    }
    *shared
        .event_sources
        .write()
        .unwrap_or_else(|e| e.into_inner()) = object_nodes.clone();
    for object in &points.objects {
        let Some(parent_id) = object.parent.as_deref() else {
            continue;
        };
        let Some(child_id) = object_nodes.get(&object.id) else {
            continue;
        };
        let parent_node = object_nodes.get(parent_id).cloned().unwrap_or_else(|| {
            // 不存在则显式报错，避免静默丢父子关系。
            NodeId::null()
        });
        anyhow::ensure!(
            !parent_node.is_null(),
            "对象 {} 的父对象 {} 不存在",
            object.id,
            parent_id
        );
        space.insert_reference(&parent_node, child_id, ReferenceTypeId::Organizes);
    }

    // 2. Points → Variable 节点 + 元数据属性。
    for point in &points.points {
        let ns = ns_for(shared, point.namespace.as_deref(), &primary_uri)?;
        let node_id = NodeId::new(ns, point.id.as_str());
        let parent_node = object_nodes
            .get(&point.parent)
            .cloned()
            .with_context(|| format!("点位 {} 的父对象 {} 不存在", point.id, point.parent))?;
        let initial = point_initial_value(point, &points.enums, &points.struct_types)
            .with_context(|| format!("点位 {} 初始值无效", point.id))?;
        let structure_codec = point
            .struct_type
            .as_deref()
            .and_then(|struct_type| struct_codecs.get(struct_type))
            .cloned();
        let variant = if let PointValue::Structure(value) = &initial {
            let codec = structure_codec
                .as_deref()
                .with_context(|| format!("点位 {} 缺少结构类型编解码器", point.id))?;
            codec
                .encode_variant(value)
                .with_context(|| format!("编码点位 {} 初始结构值失败", point.id))?
        } else {
            point_value_to_variant(&initial)
        };
        let data_type_node = match point.data_type {
            PointDataType::Enum => {
                let enum_type = point
                    .enum_type
                    .as_deref()
                    .with_context(|| format!("枚举点位 {} 缺少 enum_type", point.id))?;
                enum_nodes.get(enum_type).cloned().with_context(|| {
                    format!("点位 {} 引用的枚举类型 {enum_type} 未注册", point.id)
                })?
            }
            PointDataType::Struct | PointDataType::Structure => {
                let struct_type = point
                    .struct_type
                    .as_deref()
                    .with_context(|| format!("结构点位 {} 缺少 struct_type", point.id))?;
                struct_nodes.get(struct_type).cloned().with_context(|| {
                    format!("点位 {} 引用的结构类型 {struct_type} 未注册", point.id)
                })?
            }
            _ => crate::mapping::data_type_node_id(point.data_type),
        };
        let value_rank = point.data_type.value_rank().unwrap_or(-1);
        let history_enabled = shared
            .history_store()
            .is_some_and(|history| history.point_enabled(&point.id));
        let mut access_bits = point.access_level().bits();
        if history_enabled {
            access_bits |= crate::server::history::HISTORY_READ_BIT
                | crate::server::history::HISTORY_WRITE_BIT;
        }
        let access = AccessLevel::from_bits_truncate(access_bits);
        let has_eu_range = matches!(
            point.data_type,
            PointDataType::Double | PointDataType::Int32 | PointDataType::Int64
        ) && point
            .effective_engineering_range()
            .is_some_and(|range| range.is_valid());
        let variable_type = if has_eu_range {
            VariableTypeId::AnalogItemType
        } else {
            VariableTypeId::BaseDataVariableType
        };
        let mut builder = VariableBuilder::new(
            &node_id,
            point.browse_name.as_str(),
            point.display_name.as_str(),
        )
        .value(variant)
        .data_type(data_type_node)
        .value_rank(value_rank)
        .access_level(access)
        .user_access_level(access)
        .historizing(history_enabled)
        .has_type_definition(variable_type)
        .component_of(parent_node);
        if let Some(description) = point.description.as_deref() {
            builder = builder.description(description);
        }
        if !builder.insert(&mut *space) {
            bail!("创建点位节点 {}（{}）失败", point.id, node_id);
        }
        if let Some(description) = point
            .description
            .clone()
            .or_else(|| Some(point.display_name.clone()))
        {
            add_string_property(
                &mut space,
                &node_id,
                ns,
                &point.id,
                crate::PROPERTY_DESCRIPTION,
                description,
            );
        }
        if let Some(unit) = point.engineering_unit_domain() {
            let info = EUInformation {
                namespace_uri: unit.namespace_uri_or_empty().into(),
                unit_id: unit.code,
                display_name: LocalizedText::new("zh-CN", unit.display_name.as_str()),
                description: LocalizedText::new("zh-CN", unit.display_name.as_str()),
            };
            add_property_value(
                &mut space,
                &node_id,
                ns,
                &point.id,
                crate::PROPERTY_ENGINEERING_UNITS,
                Variant::ExtensionObject(ExtensionObject::from_message(info)),
                DataTypeId::EUInformation,
            );
        }
        if let Some(range) = point.effective_engineering_range()
            && range.is_valid()
        {
            add_property_value(
                &mut space,
                &node_id,
                ns,
                &point.id,
                crate::PROPERTY_EURANGE,
                Variant::ExtensionObject(ExtensionObject::from_message(Range {
                    low: range.low,
                    high: range.high,
                })),
                DataTypeId::Range,
            );
        }
        add_string_property(
            &mut space,
            &node_id,
            ns,
            &point.id,
            crate::PROPERTY_POINT_KIND,
            point.point_kind.label().to_owned(),
        );
        if let Some(io_type) = point.io_type {
            add_string_property(
                &mut space,
                &node_id,
                ns,
                &point.id,
                crate::PROPERTY_IO_TYPE,
                io_type.label().to_owned(),
            );
        }
        // 暴露服务端解析后的逐点有效陈旧阈值（点位 > 数据源 > 全局 > 默认），
        // 供客户端（Client TUI）展示陈旧状态时与服务端判定保持一致。
        add_property_value(
            &mut space,
            &node_id,
            ns,
            &point.id,
            crate::PROPERTY_STALE_AFTER_MS,
            Variant::UInt64(shared.freshness.stale_after_ms_for(&point.id)),
            DataTypeId::UInt64,
        );
        shared.register_point(
            node_id.clone(),
            PointBinding {
                point_id: point.id.clone(),
                data_type: point.data_type,
                value_rank,
                access: point.access,
                structure: structure_codec,
            },
        );
        auth.register_point(node_id, point, history_enabled);
    }

    // 2.5 Methods → Method 节点 + InputArguments/OutputArguments 属性 + 执行绑定。
    crate::server::methods::register_methods(
        &mut space,
        shared,
        auth,
        points,
        &object_nodes,
        &struct_nodes,
    )?;

    // 3. 诊断对象与计数变量。
    let primary_ns = shared
        .namespaces
        .read()
        .unwrap_or_else(|e| e.into_inner())
        .get(&primary_uri)
        .copied()
        .unwrap_or(1);
    let diag_node = NodeId::new(primary_ns, DIAGNOSTICS_OBJECT_ID);
    ObjectBuilder::new(&diag_node, "ServerDiagnostics", "ServerDiagnostics")
        .organized_by(ObjectId::ObjectsFolder)
        .insert(&mut *space);
    let diag_bindings: Vec<(&str, &str, DiagnosticKind)> = vec![
        (
            SESSION_COUNT_NODE_ID,
            "SessionCount",
            DiagnosticKind::SessionCount,
        ),
        (
            UPTIME_NODE_ID,
            "UptimeSeconds",
            DiagnosticKind::UptimeSeconds,
        ),
        (
            POINT_COUNT_NODE_ID,
            "PointCount",
            DiagnosticKind::PointCount,
        ),
        (
            SIMULATION_UPDATES_NODE_ID,
            "SimulationUpdates",
            DiagnosticKind::SimulationUpdates,
        ),
        (
            EXTERNAL_WRITES_NODE_ID,
            "ExternalWrites",
            DiagnosticKind::ExternalWrites,
        ),
        (
            WRITE_REJECTS_NODE_ID,
            "WriteRejects",
            DiagnosticKind::WriteRejects,
        ),
        (
            METHOD_CALLS_NODE_ID,
            "MethodCalls",
            DiagnosticKind::MethodCalls,
        ),
        (
            METHOD_REJECTS_NODE_ID,
            "MethodRejects",
            DiagnosticKind::MethodRejects,
        ),
        (
            EVENT_TRIGGERS_NODE_ID,
            "EventTriggers",
            DiagnosticKind::EventTriggers,
        ),
    ];
    let mut diagnostics = HashMap::new();
    for (id, browse, kind) in diag_bindings {
        let node_id = NodeId::new(primary_ns, id);
        let _ = VariableBuilder::new(&node_id, browse, browse)
            .value(Variant::Int64(0))
            .data_type(DataTypeId::Int64)
            .access_level(AccessLevel::CURRENT_READ)
            .user_access_level(AccessLevel::CURRENT_READ)
            .has_type_definition(VariableTypeId::BaseDataVariableType)
            .component_of(diag_node.clone())
            .insert(&mut *space);
        diagnostics.insert(node_id, kind);
    }
    *shared
        .diagnostics
        .write()
        .unwrap_or_else(|e| e.into_inner()) = diagnostics;
    Ok(struct_codecs)
}

/// 为已注册的结构 DataType 构造动态编解码器（字段顺序与 StructureDefinition 一致）。
fn build_structure_codecs(
    points: &PointsConfig,
    struct_nodes: &HashMap<String, NodeId>,
    enum_nodes: &HashMap<String, NodeId>,
) -> Result<HashMap<String, Arc<CompiledStruct>>> {
    let mut codecs = HashMap::with_capacity(points.struct_types.len());
    for struct_type in &points.struct_types {
        let schema = build_struct_schema(struct_type, points, struct_nodes, enum_nodes, 0)?;
        let codec = CompiledStruct::from_schema(&schema)
            .with_context(|| format!("构造结构类型 {} 编解码器失败", struct_type.id))?;
        codecs.insert(struct_type.id.clone(), Arc::new(codec));
    }
    Ok(codecs)
}

fn build_struct_schema(
    struct_type: &comm_points::StructTypeConfig,
    points: &PointsConfig,
    struct_nodes: &HashMap<String, NodeId>,
    enum_nodes: &HashMap<String, NodeId>,
    depth: usize,
) -> Result<StructSchema> {
    anyhow::ensure!(
        depth <= 32,
        "结构类型 {} 嵌套层级过深（最多 32 层）",
        struct_type.id
    );
    let type_node = struct_nodes
        .get(&struct_type.id)
        .with_context(|| format!("结构类型 {} 缺少地址空间节点", struct_type.id))?;
    let encoding_node = NodeId::new(
        type_node.namespace,
        format!("{}__Encoding_DefaultBinary", struct_type.id).as_str(),
    );
    let mut fields = Vec::with_capacity(struct_type.fields.len());
    for field in &struct_type.fields {
        let (kind, field_type, structure) = match field.data_type {
            PointDataType::Boolean => (
                StructFieldKind::Boolean,
                NodeId::from(DataTypeId::Boolean),
                None,
            ),
            PointDataType::Int32 => (
                StructFieldKind::Int32,
                NodeId::from(DataTypeId::Int32),
                None,
            ),
            PointDataType::Int64 => (
                StructFieldKind::Int64,
                NodeId::from(DataTypeId::Int64),
                None,
            ),
            PointDataType::Double => (
                StructFieldKind::Double,
                NodeId::from(DataTypeId::Double),
                None,
            ),
            PointDataType::String => (
                StructFieldKind::String,
                NodeId::from(DataTypeId::String),
                None,
            ),
            PointDataType::DoubleArray => (
                StructFieldKind::DoubleArray,
                NodeId::from(DataTypeId::Double),
                None,
            ),
            PointDataType::Int32Array => (
                StructFieldKind::Int32Array,
                NodeId::from(DataTypeId::Int32),
                None,
            ),
            PointDataType::Enum => {
                let enum_name = field.enum_type.as_deref().with_context(|| {
                    format!("结构 {} 字段 {} 缺少 enum_type", struct_type.id, field.name)
                })?;
                let enum_node = enum_nodes.get(enum_name).with_context(|| {
                    format!(
                        "结构 {} 字段 {} 引用的枚举类型 {enum_name} 未注册",
                        struct_type.id, field.name
                    )
                })?;
                (StructFieldKind::Enum, enum_node.clone(), None)
            }
            PointDataType::Structure => {
                let nested_name = field.struct_type.as_deref().with_context(|| {
                    format!(
                        "结构 {} 字段 {} 缺少 struct_type",
                        struct_type.id, field.name
                    )
                })?;
                let nested_type =
                    points
                        .struct_type_by_reference(nested_name)
                        .with_context(|| {
                            format!(
                                "结构 {} 字段 {} 引用的结构类型 {nested_name} 不存在",
                                struct_type.id, field.name
                            )
                        })?;
                let nested_node = struct_nodes.get(&nested_type.id).with_context(|| {
                    format!(
                        "结构 {} 字段 {} 引用的结构类型 {nested_name} 未注册",
                        struct_type.id, field.name
                    )
                })?;
                let nested_schema =
                    build_struct_schema(nested_type, points, struct_nodes, enum_nodes, depth + 1)?;
                let kind = if field.value_rank == Some(1) {
                    StructFieldKind::StructureArray
                } else {
                    StructFieldKind::Structure
                };
                (kind, nested_node.clone(), Some(Box::new(nested_schema)))
            }
            other => bail!(
                "结构 {} 字段 {} 不支持数据类型 {other:?}",
                struct_type.id,
                field.name
            ),
        };
        fields.push(StructFieldMeta {
            name: field.name.clone(),
            kind,
            enum_values: Vec::new(),
            type_id: Some(NodeRef::from(field_type)),
            structure,
            optional: field.optional,
        });
    }
    Ok(StructSchema {
        fields,
        type_id: Some(NodeRef::from(type_node.clone())),
        encoding_id: Some(NodeRef::from(encoding_node)),
    })
}

/// 为单个 Server 实例注册 mDNS 服务（best-effort：多播被系统/防火墙拦住时只打日志，不阻断启动）。
fn build_mdns_registrations(opcua: &OpcuaConfig) -> Vec<MdnsRegistration> {
    let Some(config) = opcua
        .discovery
        .as_ref()
        .and_then(|discovery| discovery.mdns.as_ref())
        .filter(|mdns| mdns.enabled)
    else {
        return Vec::new();
    };
    match MdnsRegistration::register(config, &opcua.endpoint, &opcua.application_uri) {
        Ok(registration) => {
            comm_core::log_out!(
                "[mDNS] 已注册 {} → {}",
                registration.fullname(),
                opcua.endpoint
            );
            vec![registration]
        }
        Err(error) => {
            comm_core::log_err!("[mDNS] 注册失败（{}）: {error:#}", opcua.application_uri);
            Vec::new()
        }
    }
}

fn build_lds_registration(opcua: &OpcuaConfig) -> Option<LdsRegistration> {
    let lds = opcua.discovery.as_ref()?.lds.as_ref()?;
    if !lds.enabled {
        return None;
    }
    Some(LdsRegistration::start(
        lds,
        LdsRegistrationInfo {
            server_uri: opcua.application_uri.clone(),
            product_uri: "urn:opcua-lab:server".to_owned(),
            server_name: opcua.application_uri.clone(),
            discovery_urls: vec![advertised_endpoint(&opcua.endpoint)],
            is_online: true,
        },
    ))
}

/// 启动单个 Server 实例（共享传入的 PointStore）。
pub async fn start_server_instance(
    opcua: &OpcuaConfig,
    points: &PointsConfig,
    point_store: PointStore,
    cancel: CancellationToken,
) -> Result<RunningServer> {
    start_server_instance_impl(opcua, points, point_store, cancel, Path::new("."), None).await
}

/// 与 [`start_server_instance`] 相同，但相对 `[history].sqlite_path` 按 `base_dir` 解析。
pub async fn start_server_instance_in(
    opcua: &OpcuaConfig,
    points: &PointsConfig,
    point_store: PointStore,
    cancel: CancellationToken,
    base_dir: &Path,
) -> Result<RunningServer> {
    start_server_instance_impl(opcua, points, point_store, cancel, base_dir, None).await
}

async fn start_server_instance_impl(
    opcua: &OpcuaConfig,
    points: &PointsConfig,
    point_store: PointStore,
    cancel: CancellationToken,
    base_dir: &Path,
    write_back: Option<WriteBackQueue>,
) -> Result<RunningServer> {
    let security = security_settings(opcua)?;
    let (host, port, path) = parse_endpoint(&opcua.endpoint)?;
    let primary_uri = opcua.primary_namespace().to_owned();
    let namespaces = opcua.namespace_uris.clone();
    let pki = security
        .prepare_pki_dir("server", true)
        .map_err(|error| OpcuaError::Configuration(format!("{error:#}")))?;
    let auth = Arc::new(LabAuthManager::from_security(&security));
    let reliability =
        crate::reliability::ReliabilitySettings::from_config(opcua.reliability.as_ref())
            .map_err(|error| OpcuaError::Configuration(format!("可靠性配置无效: {error:#}")))?;
    let mut shared = ServerShared::new(point_store.clone());
    shared.configure_freshness(points, reliability.stale_after);
    if let Some(queue) = write_back {
        shared.set_write_back(queue);
    }
    let history_enabled = points.history.enabled;
    let history_sqlite = if history_enabled {
        crate::server::history_sqlite::open_from_config(points, base_dir)
            .map_err(|error| OpcuaError::Configuration(format!("{error:#}")))?
    } else {
        None
    };
    let history = if history_enabled {
        crate::server::history::HistoryStore::from_config_with_sqlite(
            points,
            history_sqlite.clone(),
        )
        .map_err(|error| OpcuaError::Configuration(format!("{error:#}")))?
        .map(Arc::new)
    } else {
        None
    };
    let event_history = if history_enabled {
        crate::server::event_history::EventHistoryStore::from_config_with_sqlite(
            points,
            history_sqlite,
        )
        .map_err(|error| OpcuaError::Configuration(format!("{error:#}")))?
        .map(Arc::new)
    } else {
        None
    };
    *shared.history.write().unwrap_or_else(|e| e.into_inner()) = history;
    *shared
        .event_history
        .write()
        .unwrap_or_else(|e| e.into_inner()) = event_history;
    let credentials = user_credentials(&security);
    let usernames = credentials
        .iter()
        .map(|(username, _)| username.clone())
        .collect::<Vec<_>>();

    let mut token_ids = usernames.clone();
    let allow_anonymous = security.policy == SecurityPolicy::None || security.allow_none_sessions;
    if allow_anonymous {
        token_ids.push("ANONYMOUS".to_owned());
    }
    let ua_policy = security.policy.to_ua();
    let ua_mode = security.mode.to_ua();
    let mut builder = ServerBuilder::new()
        .application_name(opcua.application_uri.as_str())
        .application_uri(opcua.application_uri.as_str())
        .product_uri("urn:opcua-lab:server")
        .create_sample_keypair(security.certificate.is_none() || security.private_key.is_none())
        .pki_dir(pki.root.as_path())
        .certificate_path(pki.certificate_rel.clone())
        .private_key_path(pki.private_key_rel.clone())
        .trust_client_certs(security.accept_all)
        .check_cert_time(true)
        .with_authenticator(auth.clone())
        .diagnostics_enabled(true)
        .discovery_urls(vec![opcua.endpoint.clone()])
        .token(cancel.clone())
        .with_node_manager(node_manager_builder(LabNodeManagerBuilder::new(
            shared.clone(),
            namespaces,
            primary_uri,
        )));
    // async-opcua 默认单订阅最多 1000 个监控项、监控项队列最多 10 条、发布通知数不设上限
    // （客户端请求 0 时会把全部通知塞进一条 Publish 消息，1 万点位会超过 320KB 上限）。
    // 本服务端点位/事件规模由配置决定：解除单订阅监控项上限，放宽单监控项队列到 1000 条
    // （与原 open62541 服务端上限一致，避免事件突发被截断），并限制每次 Publish 最多 1000 条通知。
    let limits = builder.limits_mut();
    limits.subscriptions.max_monitored_items_per_sub = 0;
    limits.subscriptions.max_monitored_item_queue_size = 1000;
    limits.subscriptions.max_notifications_per_publish = 1000;

    for (username, password) in &credentials {
        builder = builder.add_user_token(
            username.as_str(),
            ServerUserToken::user_pass(username.as_str(), password.as_str()),
        );
    }

    if security.mode == SecurityMode::None {
        builder = builder.add_endpoint(
            path.as_str(),
            opcua::server::ServerEndpoint::new(path.as_str(), ua_policy, ua_mode, &token_ids),
        );
    } else {
        builder = builder.add_endpoint(
            path.as_str(),
            opcua::server::ServerEndpoint::new(path.as_str(), ua_policy, ua_mode, &token_ids),
        );
        if security.allow_none_sessions {
            let none_tokens = vec!["ANONYMOUS".to_owned()];
            builder = builder.add_endpoint(
                "/none",
                opcua::server::ServerEndpoint::new(
                    "/none",
                    UaSecurityPolicy::None,
                    MessageSecurityMode::None,
                    &none_tokens,
                ),
            );
        }
    }

    let (server, handle) = builder
        .build()
        .map_err(|error| OpcuaError::Configuration(format!("构建 OPC UA Server 失败: {error}")))?;
    let filtered_node_manager = handle
        .node_managers()
        .get_of_type::<crate::server::browse_acl::RoleFilteredNodeManager>()
        .ok_or_else(|| OpcuaError::Internal("未找到 opcua-lab NodeManager".to_owned()))?;
    let node_manager = filtered_node_manager.in_memory();
    let struct_codecs = populate_address_space(&node_manager, &shared, &auth, opcua, points)?;
    for codec in struct_codecs.values() {
        handle
            .info()
            .add_type_loader(Arc::new(DynamicTypeLoader::new(codec.type_tree())));
    }
    if let Some(event_history) = shared.event_history_store() {
        event_history.set_event_type_parents(event_type_parent_map(points, &shared));
    }

    let listener = TcpListener::bind((host.as_str(), port))
        .await
        .with_context(|| format!("绑定 OPC UA 端口 {host}:{port} 失败"))?;
    let tasks = TaskManager::new();
    if !points.events.is_empty() {
        let rules = points.events.clone();
        let event_type_defs = points.event_types.clone();
        let source_names: HashMap<String, String> = points
            .objects
            .iter()
            .map(|object| (object.id.clone(), object.display_name.clone()))
            .collect();
        let monitor_shared = shared.clone();
        let monitor_subscriptions = handle.subscriptions().clone();
        let monitor_cancel = cancel.clone();
        tasks
            .spawn("event_monitor", async move {
                crate::server::events::run_event_monitor(
                    rules,
                    event_type_defs,
                    source_names,
                    monitor_shared,
                    monitor_subscriptions,
                    monitor_cancel,
                )
                .await
            })
            .map_err(OpcuaError::Internal)?;
    }
    let lds_registration = build_lds_registration(opcua);
    // mDNS 注册句柄活到 RunningServer 销毁；Drop 时注销并关闭 daemon。
    let mdns_registrations = build_mdns_registrations(opcua);
    if let Some(registration) = lds_registration.clone() {
        let lds_cancel = cancel.clone();
        tasks
            .spawn("lds_registration", async move {
                registration
                    .run_until_cancelled(lds_cancel)
                    .await
                    .map_err(|error| format!("{error:#}"))
            })
            .map_err(OpcuaError::Internal)?;
    }
    tasks
        .spawn("server_run", async move {
            server
                .run_with(listener)
                .await
                .map_err(|error| format!("OPC UA Server 运行失败: {error}"))
        })
        .map_err(OpcuaError::Internal)?;

    // PointStore 外部更新 → SubscriptionCache 通知。
    let mut receiver = point_store.subscribe();
    let subscriptions = handle.subscriptions().clone();
    let node_by_point = shared.node_by_point.clone();
    let watcher_shared = shared.clone();
    let watcher_cancel = cancel.clone();
    tasks
        .spawn("point_store_watcher", async move {
            loop {
                tokio::select! {
                    _ = watcher_cancel.cancelled() => break Ok::<(), String>(()),
                    event = receiver.recv() => match event {
                        Ok(comm_core::RuntimeEvent::PointChanged(change)) => {
                            if let Some(history) = watcher_shared.history_store() {
                                history.record(&change.id, &change.state);
                            }
                            let node_id = node_by_point
                                .read()
                                .unwrap_or_else(|e| e.into_inner())
                                .get(&change.id)
                                .cloned();
                            if let Some(node_id) = node_id {
                                let quality = watcher_shared.freshness.effective_quality(
                                    &change.id,
                                    &change.state,
                                    Instant::now(),
                                );
                                watcher_shared.freshness.note_reported(&change.id, quality);
                                let codec = watcher_shared.structure_codec_for_node(&node_id);
                                let data_value = point_data_value_with_codec(
                                    Some(&change.state.value),
                                    quality,
                                    Some(change.state.timestamp),
                                    codec.as_deref(),
                                );
                                subscriptions.notify_data_change(
                                    [(data_value, &node_id, AttributeId::Value)].into_iter(),
                                );
                            }
                        }
                        Ok(_) => {}
                        Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                        Err(tokio::sync::broadcast::error::RecvError::Closed) => break Ok::<(), String>(()),
                    }
                }
            }
        })
        .map_err(OpcuaError::Internal)?;

    // 陈旧阈值清扫：async-opcua 自定义节点不会周期采样，这里统一检测逐点
    // Good → Uncertain（以及阈值放宽后的恢复）并仅通知受影响点位一次。
    let stale_shared = shared.clone();
    let stale_subscriptions = handle.subscriptions().clone();
    let stale_cancel = cancel.clone();
    tasks
        .spawn("stale_sweeper", async move {
            let mut interval = tokio::time::interval_at(
                tokio::time::Instant::now() + STALE_SWEEP_INTERVAL,
                STALE_SWEEP_INTERVAL,
            );
            interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            loop {
                tokio::select! {
                    _ = stale_cancel.cancelled() => break Ok::<(), String>(()),
                    _ = interval.tick() => {
                        let now = Instant::now();
                        let bindings: Vec<(NodeId, PointBinding)> = stale_shared
                            .bindings
                            .read()
                            .unwrap_or_else(|e| e.into_inner())
                            .iter()
                            .map(|(node_id, binding)| (node_id.clone(), binding.clone()))
                            .collect();
                        let mut notifications = Vec::new();
                        for (node_id, binding) in bindings {
                            let Ok(state) = stale_shared.point_store.get(&binding.point_id) else {
                                continue;
                            };
                            let Some(quality) = stale_shared.freshness.take_transition(
                                &binding.point_id,
                                &state,
                                now,
                            ) else {
                                continue;
                            };
                            let data_value = point_data_value_with_codec(
                                Some(&state.value),
                                quality,
                                Some(state.timestamp),
                                binding.structure.as_deref(),
                            );
                            notifications.push((data_value, node_id, AttributeId::Value));
                        }
                        if !notifications.is_empty() {
                            stale_subscriptions.notify_data_change(
                                notifications
                                    .iter()
                                    .map(|(value, node_id, attribute)| (value.clone(), node_id, *attribute)),
                            );
                        }
                    }
                }
            }
        })
        .map_err(OpcuaError::Internal)?;

    // 历史保留期清扫：每次取当前存储快照，热更新交换存储后自动对新生效。
    let sweeper_shared = shared.clone();
    let sweeper_cancel = cancel.clone();
    tasks
        .spawn("history_sweeper", async move {
            let mut interval = tokio::time::interval_at(
                tokio::time::Instant::now() + HISTORY_SWEEP_INTERVAL,
                HISTORY_SWEEP_INTERVAL,
            );
            interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            loop {
                tokio::select! {
                    _ = sweeper_cancel.cancelled() => break Ok::<(), String>(()),
                    _ = interval.tick() => {
                        if let Some(history) = sweeper_shared.history_store() {
                            history.sweep_expired();
                        }
                        if let Some(event_history) = sweeper_shared.event_history_store() {
                            event_history.sweep_expired();
                        }
                    }
                }
            }
        })
        .map_err(OpcuaError::Internal)?;

    let endpoint = format!("opc.tcp://{host}:{port}{path}");
    let secure_endpoint = endpoint.clone();
    Ok(RunningServer {
        endpoint,
        secure_endpoint,
        handle,
        cancel,
        tasks,
        shared,
        node_manager,
        auth,
        history_base_dir: base_dir.to_path_buf(),
        lds_registration,
        mdns_registrations,
        _pki: pki,
    })
}

/// 一次 `points.toml` 变更中可自动热更新的字段分组。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct HotReloadPlan {
    /// `[history]` 段与点位级历史字段（`history` / `sample_interval_ms` / `deadband`）。
    history: bool,
    /// 点位级 / 数据源级 `stale_after_ms`（服务端逐点陈旧策略原地刷新）。
    freshness: bool,
    /// `[points.dtsp]` 映射增删或 `dtsp.id` 变化（递增 generation 重建映射）。
    dtsp_mapping: bool,
}

/// 把数据源配置里的 `stale_after_ms` 归一化为旧值并标记是否变化。
fn normalize_source_stale(
    new_point: &mut PointConfig,
    old_point: &PointConfig,
    plan: &mut HotReloadPlan,
) {
    let new_sim = new_point.simulation.as_ref().and_then(|s| s.stale_after_ms);
    let old_sim = old_point.simulation.as_ref().and_then(|s| s.stale_after_ms);
    if new_sim != old_sim {
        plan.freshness = true;
    }
    if let (Some(new_sim), Some(old_sim)) =
        (new_point.simulation.as_mut(), old_point.simulation.as_ref())
    {
        new_sim.stale_after_ms = old_sim.stale_after_ms;
    }

    let new_modbus = new_point.modbus.as_ref().and_then(|s| s.stale_after_ms);
    let old_modbus = old_point.modbus.as_ref().and_then(|s| s.stale_after_ms);
    if new_modbus != old_modbus {
        plan.freshness = true;
    }
    if let (Some(new_modbus), Some(old_modbus)) =
        (new_point.modbus.as_mut(), old_point.modbus.as_ref())
    {
        new_modbus.stale_after_ms = old_modbus.stale_after_ms;
    }
}

/// 将候选配置归类为可热更新计划；任何其它字段变化返回 `None`（需重启）。
///
/// 当前自动热更新只覆盖三类互不改变地址空间结构的字段：`[history]`/点位历史字段、
/// 逐点与数据源级陈旧阈值、纯 DTSP 映射。它们可以单独或组合出现；对象/点位/类型/
/// 权限/模拟参数/Methods/Events/Views 等结构字段变化一律不应用。
fn hot_reload_plan(old: &PointsConfig, new: &PointsConfig) -> Option<HotReloadPlan> {
    if old.points.len() != new.points.len() {
        return None;
    }
    let mut plan = HotReloadPlan::default();
    let mut normalized = new.clone();
    if normalized.history != old.history {
        plan.history = true;
    }
    normalized.history = old.history.clone();
    for (new_point, old_point) in normalized.points.iter_mut().zip(&old.points) {
        if new_point.history != old_point.history
            || new_point.sample_interval_ms != old_point.sample_interval_ms
            || new_point.deadband != old_point.deadband
        {
            plan.history = true;
        }
        new_point.history = old_point.history;
        new_point.sample_interval_ms = old_point.sample_interval_ms;
        new_point.deadband = old_point.deadband;

        if new_point.stale_after_ms != old_point.stale_after_ms {
            plan.freshness = true;
        }
        new_point.stale_after_ms = old_point.stale_after_ms;
        normalize_source_stale(new_point, old_point, &mut plan);

        let new_dtsp = new_point.dtsp.as_ref();
        let old_dtsp = old_point.dtsp.as_ref();
        if new_dtsp.map(|dtsp| dtsp.id.as_str()) != old_dtsp.map(|dtsp| dtsp.id.as_str()) {
            plan.dtsp_mapping = true;
        }
        if new_dtsp.and_then(|dtsp| dtsp.stale_after_ms)
            != old_dtsp.and_then(|dtsp| dtsp.stale_after_ms)
        {
            plan.freshness = true;
        }
        // 映射与数据源级阈值均属于允许热更新的字段，一并归一化后用于检查其余字段。
        new_point.dtsp = old_point.dtsp.clone();
    }
    (normalized == *old).then_some(plan)
}

/// 一次 `points.toml` 轮询得到的处理结论。
#[derive(Debug, PartialEq)]
enum PointsWatchOutcome {
    /// 文件未变、与上次已处理候选相同，或重复解析错误（不重复日志）。
    Unchanged,
    /// 仅包含可热更新字段变化；按 `plan` 分别应用对应部分。
    HotReload {
        plan: HotReloadPlan,
        candidate: Box<PointsConfig>,
    },
    /// 包含需要重启服务端的结构/权限/类型等变化。
    RequiresRestart,
    /// 解析/校验失败：`Some` 为新错误，`None` 表示与上次相同的重复错误。
    ParseFailed(Option<String>),
}

/// `points.toml` 轮询状态机：保留最后已应用配置、上次候选与错误去重状态。
struct PointsFileWatcher {
    applied: PointsConfig,
    last_seen: Option<PointsConfig>,
    last_error: Option<String>,
}

impl PointsFileWatcher {
    fn new(applied: PointsConfig) -> Self {
        Self {
            applied,
            last_seen: None,
            last_error: None,
        }
    }

    fn apply(&mut self, candidate: PointsConfig) {
        self.applied = candidate;
    }

    fn poll(&mut self, path: &Path) -> PointsWatchOutcome {
        match comm_points::load_points(path).and_then(|candidate| {
            comm_points::validate_points(&candidate)?;
            Ok(candidate)
        }) {
            Ok(candidate) => {
                self.last_error = None;
                if candidate == self.applied {
                    self.last_seen = Some(candidate);
                    return PointsWatchOutcome::Unchanged;
                }
                if self.last_seen.as_ref() == Some(&candidate) {
                    return PointsWatchOutcome::Unchanged;
                }
                self.last_seen = Some(candidate.clone());
                if let Some(plan) = hot_reload_plan(&self.applied, &candidate) {
                    return PointsWatchOutcome::HotReload {
                        plan,
                        candidate: Box::new(candidate),
                    };
                }
                PointsWatchOutcome::RequiresRestart
            }
            Err(error) => {
                let message = format!("{error:#}");
                if self.last_error.as_deref() == Some(message.as_str()) {
                    return PointsWatchOutcome::ParseFailed(None);
                }
                self.last_error = Some(message.clone());
                PointsWatchOutcome::ParseFailed(Some(message))
            }
        }
    }
}

/// 同步阻塞入口（保留旧 server 应用调用方式）：启动配置中的全部 Server 实例与数据源。
pub fn run_server_with_source(
    connections: &OpcuaConnections,
    points: &PointsConfig,
    points_path: Option<&Path>,
    _server_path: Option<&Path>,
    mut source: Box<dyn PointValueSource + Send>,
) -> Result<()> {
    let point_store = PointStore::new(1024);
    sync_points_to_store(&point_store, points)?;
    let points_config = Arc::new(RwLock::new(points.clone()));
    let generation = Arc::new(std::sync::atomic::AtomicU64::new(0));
    let shutdown = Arc::new(AtomicBool::new(false));
    let write_back = WriteBackQueue::new();

    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .context("创建 Server 运行时失败")?;
    let cancel = CancellationToken::new();
    let signal_cancel = cancel.clone();
    let signal_shutdown = Arc::clone(&shutdown);
    let signal_thread = thread::spawn(move || {
        runtime.block_on(async move {
            wait_for_shutdown_signal().await;
            signal_shutdown.store(true, Ordering::Relaxed);
            signal_cancel.cancel();
        });
    });
    // 注意：上面的 runtime 已 move 进 signal_thread，因此主运行需要独立 runtime。
    let main_runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .context("创建 Server 主运行时失败")?;
    let _ = signal_thread;

    thread::scope(|scope| -> Result<()> {
        let source_name = source.name().to_owned();
        let sink_store = point_store.clone();
        let sink_shutdown = Arc::clone(&shutdown);
        let sink_points = Arc::clone(&points_config);
        let mut sink = comm_core::source::PointUpdateSink::new(move |update: PointValueUpdate| {
            if sink_shutdown.load(Ordering::Relaxed) {
                return false;
            }
            if let Err(error) = sink_store.update_with_quality_at(
                &update.point_id,
                update.value,
                update.quality,
                update.source_time,
            ) {
                comm_core::log_err!(
                    "[Source:{source_name}] {} 更新失败: {error}",
                    update.point_id
                );
            }
            true
        });
        let context = SourceRuntimeContext::new(
            Arc::clone(&sink_points),
            Arc::clone(&generation),
            Arc::clone(&shutdown),
            point_store.clone(),
        )
        .with_write_back(write_back.clone());
        let source_thread = scope.spawn(move || {
            source.run(&context, &mut sink);
        });

        let server_result = main_runtime.block_on(async {
            let mut servers = Vec::new();
            let history_base_dir = points_path
                .and_then(Path::parent)
                .filter(|parent| !parent.as_os_str().is_empty())
                .unwrap_or_else(|| Path::new("."));
            for connection in connections.iter() {
                let server = start_server_instance_impl(
                    &connection.opcua,
                    points,
                    point_store.clone(),
                    cancel.child_token(),
                    history_base_dir,
                    Some(write_back.clone()),
                )
                .await
                .with_context(|| format!("启动 Server 实例 {} 失败", connection.id))?;
                comm_core::log_out!(
                    "[Server:{}] 监听 {}（策略={} 模式={}）",
                    connection.id,
                    server.endpoint(),
                    connection.opcua.security_policy,
                    connection.opcua.security_mode
                );
                servers.push(server);
            }
            let mut points_watcher = PointsFileWatcher::new(points.clone());
            let mut watch_interval = tokio::time::interval(Duration::from_secs(1));
            watch_interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            loop {
                tokio::select! {
                    _ = cancel.cancelled() => break,
                    _ = watch_interval.tick() => {
                        let Some(points_path) = points_path else {
                            continue;
                        };
                        match points_watcher.poll(points_path) {
                            PointsWatchOutcome::Unchanged => {}
                            PointsWatchOutcome::HotReload { plan, candidate } => {
                                let mut failed = false;
                                if plan.history {
                                    for server in &servers {
                                        if let Err(error) = server.reload_history(&candidate) {
                                            comm_core::log_err!(
                                                "[History] 自动热更新历史配置失败（{}）: {error:#}",
                                                server.endpoint()
                                            );
                                            failed = true;
                                        }
                                    }
                                }
                                if !failed && plan.freshness {
                                    for server in &servers {
                                        if let Err(error) = server.reload_freshness(&candidate) {
                                            comm_core::log_err!(
                                                "[Freshness] 自动热更新陈旧阈值配置失败（{}）: {error:#}",
                                                server.endpoint()
                                            );
                                            failed = true;
                                        }
                                    }
                                }
                                if failed {
                                    continue;
                                }
                                if plan.dtsp_mapping {
                                    {
                                        let mut guard = points_config
                                            .write()
                                            .unwrap_or_else(|error| error.into_inner());
                                        *guard = candidate.as_ref().clone();
                                    }
                                    let next_generation =
                                        generation.fetch_add(1, Ordering::Relaxed) + 1;
                                    comm_core::log_out!(
                                        "[DTSP] 已从 {} 自动热更新 DTSP 映射配置（generation={next_generation}）",
                                        points_path.display()
                                    );
                                }
                                points_watcher.apply(*candidate);
                                if plan.history {
                                    comm_core::log_out!(
                                        "[History] 已从 {} 自动热更新历史配置",
                                        points_path.display()
                                    );
                                }
                                if plan.freshness {
                                    comm_core::log_out!(
                                        "[Freshness] 已从 {} 自动热更新陈旧阈值配置",
                                        points_path.display()
                                    );
                                }
                            }
                            PointsWatchOutcome::RequiresRestart => {
                                comm_core::log_err!(
                                    "[History] 检测到 {} 包含需要重启的结构/权限/类型等配置变更，当前仅自动热更新 [history]、陈旧阈值与 DTSP 映射；请重启服务端应用完整配置",
                                    points_path.display()
                                );
                            }
                            PointsWatchOutcome::ParseFailed(Some(message)) => {
                                comm_core::log_err!(
                                    "[History] 监听 {} 解析/校验失败（保留当前配置）: {message}",
                                    points_path.display()
                                );
                            }
                            PointsWatchOutcome::ParseFailed(None) => {}
                        }
                    }
                }
            }
            for server in servers {
                server.shutdown().await?;
            }
            Ok::<(), anyhow::Error>(())
        });
        shutdown.store(true, Ordering::Relaxed);
        cancel.cancel();
        point_store.shutdown();
        let _ = source_thread.join();
        server_result
    })
}

async fn wait_for_shutdown_signal() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        let mut term = signal(SignalKind::terminate()).ok();
        let mut hup = signal(SignalKind::hangup()).ok();
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {},
            _ = async {
                if let Some(stream) = term.as_mut() {
                    stream.recv().await;
                } else {
                    std::future::pending::<()>().await;
                }
            } => {},
            _ = async {
                if let Some(stream) = hup.as_mut() {
                    stream.recv().await;
                } else {
                    std::future::pending::<()>().await;
                }
            } => {},
        }
    }
    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
    }
}

#[cfg(test)]
mod history_reload_watch_tests {
    use super::*;

    fn points_with(extra_history: &str, point_history: &str) -> PointsConfig {
        toml::from_str(&format!(
            "[history]\nenabled = true\ncapacity = 4\n{extra_history}\n\
             [[objects]]\nid = \"Plant\"\nbrowse_name = \"Plant\"\ndisplay_name = \"Plant\"\n\n\
             [[points]]\nid = \"temp\"\nparent = \"Plant\"\nbrowse_name = \"Temp\"\n\
             display_name = \"Temp\"\ndata_type = \"double\"\ninitial_value = 0.0\n\
             access = \"read_only\"\n{point_history}\n"
        ))
        .expect("points config")
    }

    fn dtsp_points(dtsp_id: &str, access: &str, stale: &str) -> PointsConfig {
        toml::from_str(&format!(
            r#"[[objects]]
id = "Plant"
browse_name = "Plant"
display_name = "Plant"

[[points]]
id = "valve"
parent = "Plant"
browse_name = "Valve"
display_name = "Valve"
point_kind = "setpoint"
data_type = "double"
initial_value = 0.0
access = "{access}"

[points.dtsp]
id = "{dtsp_id}"
{stale}
"#
        ))
        .expect("dtsp points config")
    }

    fn simulation_points(stale_after_ms: u64) -> PointsConfig {
        toml::from_str(&format!(
            r#"[[objects]]
id = "Plant"
browse_name = "Plant"
display_name = "Plant"

[[points]]
id = "temp"
parent = "Plant"
browse_name = "Temp"
display_name = "Temp"
data_type = "double"
initial_value = 0.0
access = "read_only"

[points.simulation]
enabled = false
interval_ms = 1000
mode = "increment"
step = 1.0
min = 0.0
max = 100.0
stale_after_ms = {stale_after_ms}
"#
        ))
        .expect("simulation points config")
    }

    fn modbus_points(stale_after_ms: u64) -> PointsConfig {
        toml::from_str(&format!(
            r#"[[objects]]
id = "Plant"
browse_name = "Plant"
display_name = "Plant"

[[points]]
id = "temp"
parent = "Plant"
browse_name = "Temp"
display_name = "Temp"
data_type = "double"
initial_value = 0.0
access = "read_only"

[points.modbus]
address = 0
stale_after_ms = {stale_after_ms}
"#
        ))
        .expect("modbus points config")
    }

    #[test]
    fn hot_reload_plan_accepts_history_fields() {
        let base = points_with("", "");
        let mut global = base.clone();
        global.history.capacity = 8;
        global.history.enabled = false;
        global.history.retention_secs = Some(60);
        global.history.sample_interval_ms = Some(100);
        global.history.sqlite_path = Some("history.sqlite".to_owned());
        assert_eq!(
            hot_reload_plan(&base, &global),
            Some(HotReloadPlan {
                history: true,
                ..HotReloadPlan::default()
            })
        );

        let mut point = base.clone();
        point.points[0].history = false;
        point.points[0].sample_interval_ms = Some(250);
        point.points[0].deadband = Some(0.5);
        assert_eq!(
            hot_reload_plan(&base, &point),
            Some(HotReloadPlan {
                history: true,
                ..HotReloadPlan::default()
            })
        );
    }

    #[test]
    fn hot_reload_plan_accepts_point_and_source_stale_thresholds() {
        let base = points_with("", "stale_after_ms = 1000");
        let mut point = base.clone();
        point.points[0].stale_after_ms = Some(2000);
        assert_eq!(
            hot_reload_plan(&base, &point),
            Some(HotReloadPlan {
                freshness: true,
                ..HotReloadPlan::default()
            })
        );

        let sim_base = simulation_points(1000);
        let sim_changed = simulation_points(2500);
        assert_eq!(
            hot_reload_plan(&sim_base, &sim_changed),
            Some(HotReloadPlan {
                freshness: true,
                ..HotReloadPlan::default()
            })
        );

        let modbus_base = modbus_points(1000);
        let modbus_changed = modbus_points(2500);
        assert_eq!(
            hot_reload_plan(&modbus_base, &modbus_changed),
            Some(HotReloadPlan {
                freshness: true,
                ..HotReloadPlan::default()
            })
        );

        // 历史字段与阈值同时变化：组合计划一次应用，不误判为需要重启。
        let mut combined = point.clone();
        combined.history.enabled = false;
        assert_eq!(
            hot_reload_plan(&base, &combined),
            Some(HotReloadPlan {
                history: true,
                freshness: true,
                dtsp_mapping: false,
            })
        );
    }

    #[test]
    fn hot_reload_plan_accepts_dtsp_mapping_and_threshold_combinations() {
        let base = dtsp_points("line.old", "read_write", "");
        let remapped = dtsp_points("line.new", "read_write", "");
        assert_eq!(
            hot_reload_plan(&base, &remapped),
            Some(HotReloadPlan {
                dtsp_mapping: true,
                ..HotReloadPlan::default()
            })
        );

        let stale_only = dtsp_points("line.old", "read_write", "stale_after_ms = 3000");
        assert_eq!(
            hot_reload_plan(&base, &stale_only),
            Some(HotReloadPlan {
                freshness: true,
                ..HotReloadPlan::default()
            })
        );

        let remapped_and_stale = dtsp_points("line.new", "read_write", "stale_after_ms = 3000");
        assert_eq!(
            hot_reload_plan(&base, &remapped_and_stale),
            Some(HotReloadPlan {
                freshness: true,
                dtsp_mapping: true,
                history: false,
            })
        );

        let without_dtsp = points_with("", "");
        let mut with_dtsp = without_dtsp.clone();
        with_dtsp.points[0].dtsp = Some(comm_points::DtspPointConfig {
            id: "line.new".to_owned(),
            stale_after_ms: None,
        });
        assert_eq!(
            hot_reload_plan(&without_dtsp, &with_dtsp),
            Some(HotReloadPlan {
                dtsp_mapping: true,
                ..HotReloadPlan::default()
            })
        );
        assert_eq!(
            hot_reload_plan(&with_dtsp, &without_dtsp),
            Some(HotReloadPlan {
                dtsp_mapping: true,
                ..HotReloadPlan::default()
            })
        );
    }

    #[test]
    fn hot_reload_plan_rejects_structural_or_access_changes() {
        let base = points_with("", "");
        let mut access = base.clone();
        access.points[0].access = comm_points::PointAccess::ReadWrite;
        assert_eq!(hot_reload_plan(&base, &access), None);

        let mut data_type = base.clone();
        data_type.points[0].data_type = comm_points::PointDataType::Int32;
        assert_eq!(hot_reload_plan(&base, &data_type), None);

        let mut renamed = base.clone();
        renamed.points[0].browse_name = "Renamed".to_owned();
        assert_eq!(hot_reload_plan(&base, &renamed), None);

        let mut extra_point = base.clone();
        let mut extra = base.points[0].clone();
        extra.id = "extra".to_owned();
        extra_point.points.push(extra);
        assert_eq!(hot_reload_plan(&base, &extra_point), None);

        // 即便同时改阈值，夹带权限/结构变化仍必须重启。
        let mut mixed = dtsp_points("line.new", "read_only", "stale_after_ms = 3000");
        mixed.points[0].stale_after_ms = Some(2000);
        assert_eq!(
            hot_reload_plan(&dtsp_points("line.old", "read_write", ""), &mixed),
            None
        );

        let mut sim_changed = simulation_points(2500);
        sim_changed.points[0]
            .simulation
            .as_mut()
            .unwrap()
            .interval_ms = 500;
        assert_eq!(
            hot_reload_plan(&simulation_points(1000), &sim_changed),
            None
        );

        let mut modbus_changed = modbus_points(2500);
        modbus_changed.points[0].modbus.as_mut().unwrap().address = 4;
        assert_eq!(hot_reload_plan(&modbus_points(1000), &modbus_changed), None);
    }

    fn unique_watch_path(tag: &str) -> (PathBuf, PathBuf) {
        let dir = std::env::temp_dir().join(format!(
            "opcua-lab-points-watch-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("points.toml");
        (dir, path)
    }

    fn serialize_watcher_points(history_point_enabled: bool, capacity: usize) -> String {
        format!(
            "[history]\nenabled = true\ncapacity = {capacity}\n\n\
             [[objects]]\nid = \"Plant\"\nbrowse_name = \"Plant\"\ndisplay_name = \"Plant\"\n\n\
             [[points]]\nid = \"temp\"\nparent = \"Plant\"\nbrowse_name = \"Temp\"\n\
             display_name = \"Temp\"\ndata_type = \"double\"\ninitial_value = 0.0\n\
             access = \"read_only\"\nhistory = {history_point_enabled}\n"
        )
    }

    #[test]
    fn points_watcher_retains_applied_config_on_parse_failure_and_recovers() {
        let (dir, path) = unique_watch_path("parse");
        let base_text = serialize_watcher_points(true, 4);
        std::fs::write(&path, &base_text).unwrap();
        let base = comm_points::load_points(&path).unwrap();
        let mut watcher = PointsFileWatcher::new(base.clone());

        std::fs::write(&path, "[history\nenabled = true\nbroken").unwrap();
        let first = watcher.poll(&path);
        assert!(
            matches!(first, PointsWatchOutcome::ParseFailed(Some(_))),
            "首次非法配置应报告解析错误: {first:?}"
        );
        assert_eq!(watcher.applied, base, "解析失败必须保留旧配置");
        let repeated = watcher.poll(&path);
        assert_eq!(
            repeated,
            PointsWatchOutcome::ParseFailed(None),
            "相同解析错误应去重"
        );
        assert_eq!(watcher.applied, base);

        let history_text = serialize_watcher_points(false, 8);
        std::fs::write(&path, &history_text).unwrap();
        match watcher.poll(&path) {
            PointsWatchOutcome::HotReload { plan, candidate } => {
                assert!(plan.history);
                assert!(!plan.freshness);
                assert!(!plan.dtsp_mapping);
                assert!(!candidate.points[0].history);
                assert_eq!(candidate.history.capacity, 8);
                watcher.apply(*candidate);
            }
            other => panic!("应识别为历史配置热更新: {other:?}"),
        }
        assert_eq!(
            watcher.poll(&path),
            PointsWatchOutcome::Unchanged,
            "已应用的候选不应重复触发"
        );

        // 再次写坏后恢复为旧配置：解析错误仍保留已应用的历史配置，恢复后按历史变更识别。
        std::fs::write(&path, "not = valid = toml").unwrap();
        assert!(matches!(
            watcher.poll(&path),
            PointsWatchOutcome::ParseFailed(Some(_))
        ));
        assert!(!watcher.applied.points[0].history);
        assert_eq!(watcher.applied.history.capacity, 8);

        std::fs::write(&path, &base_text).unwrap();
        match watcher.poll(&path) {
            PointsWatchOutcome::HotReload { plan, candidate } => {
                assert!(plan.history);
                assert!(candidate.points[0].history);
                assert_eq!(candidate.history.capacity, 4);
            }
            other => panic!("恢复旧历史配置应识别为历史热更新: {other:?}"),
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn points_watcher_routes_freshness_dtsp_and_restart_changes() {
        let (dir, path) = unique_watch_path("dtsp");
        let base_text = r#"[[objects]]
id = "Plant"
browse_name = "Plant"
display_name = "Plant"

[[points]]
id = "valve"
parent = "Plant"
browse_name = "Valve"
display_name = "Valve"
point_kind = "setpoint"
data_type = "double"
initial_value = 0.0
access = "read_write"
stale_after_ms = 10000

[points.dtsp]
id = "line.old"
"#;
        std::fs::write(&path, base_text).unwrap();
        let base = comm_points::load_points(&path).unwrap();
        let mut watcher = PointsFileWatcher::new(base.clone());

        let stale_changed_text =
            base_text.replace("stale_after_ms = 10000", "stale_after_ms = 3000");
        std::fs::write(&path, &stale_changed_text).unwrap();
        match watcher.poll(&path) {
            PointsWatchOutcome::HotReload { plan, candidate } => {
                assert_eq!(
                    plan,
                    HotReloadPlan {
                        freshness: true,
                        ..HotReloadPlan::default()
                    }
                );
                assert_eq!(candidate.points[0].stale_after_ms, Some(3000));
                watcher.apply(*candidate);
            }
            other => panic!("纯陈旧阈值变更应走 HotReload(freshness): {other:?}"),
        }

        // 非法阈值（0）在轮询校验阶段拒绝，保留已应用阈值。
        let invalid_stale_text =
            stale_changed_text.replace("stale_after_ms = 3000", "stale_after_ms = 0");
        std::fs::write(&path, &invalid_stale_text).unwrap();
        match watcher.poll(&path) {
            PointsWatchOutcome::ParseFailed(Some(message)) => {
                assert!(message.contains("stale_after_ms"), "{message}");
            }
            other => panic!("非法阈值应被校验拒绝: {other:?}"),
        }
        assert_eq!(watcher.applied.points[0].stale_after_ms, Some(3000));

        let remapped_text = stale_changed_text.replace("line.old", "line.new");
        std::fs::write(&path, &remapped_text).unwrap();
        match watcher.poll(&path) {
            PointsWatchOutcome::HotReload { plan, candidate } => {
                assert_eq!(
                    plan,
                    HotReloadPlan {
                        dtsp_mapping: true,
                        ..HotReloadPlan::default()
                    }
                );
                assert_eq!(candidate.points[0].dtsp.as_ref().unwrap().id, "line.new");
                watcher.apply(*candidate);
            }
            other => panic!("纯 DTSP 映射变更应走 HotReload(dtsp_mapping): {other:?}"),
        }

        let access_changed_text =
            remapped_text.replace("access = \"read_write\"", "access = \"read_only\"");
        std::fs::write(&path, &access_changed_text).unwrap();
        assert_eq!(watcher.poll(&path), PointsWatchOutcome::RequiresRestart);
        assert_eq!(
            watcher.poll(&path),
            PointsWatchOutcome::Unchanged,
            "同一非热更新候选不应重复提示"
        );
        assert_eq!(
            watcher.applied.points[0].dtsp.as_ref().unwrap().id,
            "line.new",
            "需要重启的候选不得改变已应用配置"
        );

        std::fs::write(&path, "[[points]\nid = [").unwrap();
        assert!(matches!(
            watcher.poll(&path),
            PointsWatchOutcome::ParseFailed(Some(_))
        ));
        assert_eq!(
            watcher.applied.points[0].dtsp.as_ref().unwrap().id,
            "line.new"
        );
        assert_eq!(
            watcher.applied.points[0].access,
            comm_points::PointAccess::ReadWrite,
            "解析失败与需要重启的候选都不得改变已应用配置"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
