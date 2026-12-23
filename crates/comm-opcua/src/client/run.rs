//! 客户端生命周期：连接 → 初始化会话 → 心跳/订阅保活 → 异常退避重连。

use anyhow::{Context, Result};
use comm_config::{OpcuaConfig, OpcuaConnections};
use comm_points::PointsConfig;
use open62541::ua;
use std::time::Duration;
use tokio::sync::mpsc;
use tokio::task::LocalSet;

use crate::SERVER_STATUS_STATE_NODE_ID;
use crate::client::connection::connect_checked;
use crate::client::handle::ClientHandle;
use crate::client::subscription::{PointUpdate, SubscriptionOptions, SubscriptionSession};
use crate::node_mapping::NodeMapper;
use crate::reliability::{ConnectionStateMachine, ReliabilitySettings, RetryPolicy};
use crate::security::{SecurityFileWatcher, SecuritySettings};
use comm_core::PointRegistry;

/// CLI 客户端生命周期：连接 → 初始化会话 → 心跳/订阅保活 → 异常退避重连。
///
/// 本函数不向标准输出打印任何内容：连接状态由 [`ConnectionStateMachine`] 维护，
/// 数据事件通过订阅通道交付，展示由调用方（CLI / TUI）负责。
pub async fn run_client(connections: &OpcuaConnections, points: &PointsConfig) -> Result<()> {
    let opcua = &connections
        .first()
        .context("未找到启用的 OPC UA Client 配置")?
        .opcua;

    let endpoint = opcua.endpoint.clone();
    let subscription_options = SubscriptionOptions::from_config(opcua.subscription.as_ref())?;
    let settings = ReliabilitySettings::from_config(opcua.reliability.as_ref())?;
    let security = SecuritySettings::from_config(opcua)?;
    let policy = RetryPolicy::default();
    let mut connection = ConnectionStateMachine::new();
    // 跨重连的点位映射缓存（point.id → 上一会话解析的 NodeId）；重连时校验复用，避免重复发现。
    // 配置了 mapping_cache_path 时从文件加载，使进程重启也能复用上次解析结果。
    let mut node_cache: std::collections::HashMap<String, ua::NodeId> =
        match opcua.mapping_cache_path.as_deref() {
            Some(path) => load_node_cache(path),
            None => std::collections::HashMap::new(),
        };

    loop {
        connection.begin_connect();

        let client = match tokio::time::timeout(
            settings.connect_timeout,
            connect_checked(&endpoint, settings.probe_timeout, &security),
        )
        .await
        {
            Ok(Ok(client)) => {
                connection.connected();
                client
            }
            Ok(Err(error)) => {
                let delay = connection.connection_lost(format!("{error:#}"), policy);
                if wait_for_retry(delay).await? {
                    break;
                }
                continue;
            }
            Err(_) => {
                let delay = connection.connection_lost("connect timeout", policy);
                if wait_for_retry(delay).await? {
                    break;
                }
                continue;
            }
        };

        let outcome = run_connected_session(
            &client,
            opcua,
            points,
            subscription_options,
            settings,
            &security,
            &mut node_cache,
        )
        .await;

        // 会话内的订阅/监控项在此之前已随 run_connected_session 返回而 drop。
        client.disconnect().await;

        match outcome {
            Ok(SessionOutcome::Stopped) => {
                connection.stop();
                break;
            }
            // 配置类永久性错误：重连无法修复，直接退出并把错误交给调用方。
            Ok(SessionOutcome::Fatal(error)) => {
                connection.stop();
                return Err(error);
            }
            Err(error) => {
                let delay = connection.connection_lost(format!("{error:#}"), policy);
                if wait_for_retry(delay).await? {
                    break;
                }
            }
        }
    }

    Ok(())
}

// 退避等待期间允许 Ctrl-C 退出；返回 true 表示用户要求停止。
async fn wait_for_retry(delay: Duration) -> Result<bool> {
    tokio::select! {
        _ = tokio::time::sleep(delay) => Ok(false),
        result = tokio::signal::ctrl_c() => {
            result?;
            Ok(true)
        }
    }
}

enum SessionOutcome {
    Stopped,
    Fatal(anyhow::Error),
}

/// 连接建立后的完整会话：发现点位、创建订阅并保活，直到用户退出或连接丢失。
///
/// - `Ok(Stopped)`：用户 Ctrl-C；
/// - `Ok(Fatal)`：点位配置与服务端节点不匹配，重连无意义；
/// - `Err(_)`：初始化、订阅或心跳失败，调用方应退避重连。
async fn run_connected_session(
    client: &ClientHandle,
    opcua: &OpcuaConfig,
    points: &PointsConfig,
    options: SubscriptionOptions,
    settings: ReliabilitySettings,
    security: &SecuritySettings,
    cache: &mut std::collections::HashMap<String, ua::NodeId>,
) -> Result<SessionOutcome> {
    let mut security_watcher = SecurityFileWatcher::new(security);
    let local = LocalSet::new();

    local
        .run_until(async {
            let init = initialize_session(client, opcua, points, cache).await?;
            let SessionInit {
                mapper,
                mapping,
                node_ids,
            } = match init {
                InitOutcome::Ready(init) => init,
                InitOutcome::MissingPoint(id) => {
                    return Ok(SessionOutcome::Fatal(anyhow::anyhow!(
                        "未发现 OPC UA 节点: {id}"
                    )));
                }
            };

            // 断线前记下会话 token；恢复时 token 变了就是服务端新建了会话，旧订阅作废。
            let session_token = client.session_token_fingerprint();

            let (tx, mut rx) = mpsc::unbounded_channel::<PointUpdate>();
            let mut session = SubscriptionSession::start_mapped(
                client, &node_ids, &mapper, &mapping, tx, options,
            )
            .await?;

            // 静默消费订阅事件，保证通道关闭信号正常；展示由上层负责。
            let drain_updates = async move { while rx.recv().await.is_some() {} };
            tokio::pin!(drain_updates);

            let mut heartbeat = tokio::time::interval(settings.heartbeat_interval);
            // interval 首次 tick 立即就绪，跳过这个合成 tick。
            heartbeat.tick().await;
            let mut failures = 0u32;

            // 心跳失败不立刻销毁客户端：open62541 会自己重连并重激活原会话，
            // 订阅与监控项保持不动。只有宽限期内恢复失败才返回 Err 走重建。
            loop {
                tokio::select! {
                    ended = session.join_next() => {
                        anyhow::bail!("监控项任务提前结束: {ended:?}");
                    }
                    _ = &mut drain_updates => {
                        anyhow::bail!("订阅事件通道已关闭");
                    }
                    _ = heartbeat.tick() => {
                        if security_watcher.changed(security) {
                            anyhow::bail!(
                                "客户端安全文件已变更，重连以重新加载证书与信任目录"
                            );
                        }
                        let probe = tokio::time::timeout(
                            settings.heartbeat_timeout,
                            client.read_value(&ua::NodeId::numeric(0, SERVER_STATUS_STATE_NODE_ID)),
                        )
                        .await;
                        if probe.is_ok_and(|result| result.is_ok()) {
                            failures = 0;
                            continue;
                        }

                        failures = failures.saturating_add(1);
                        if failures >= settings.max_heartbeat_failures {
                            if crate::reliability::wait_for_reconnection(
                                client,
                                settings,
                                session_token.as_deref(),
                            )
                            .await
                            {
                                failures = 0;
                                continue;
                            }
                            anyhow::bail!(
                                "心跳连续失败，会话在 {:?} 内未恢复",
                                settings.session_recovery
                            );
                        }
                    }
                    result = tokio::signal::ctrl_c() => {
                        result?;
                        return Ok(SessionOutcome::Stopped);
                    }
                }
            }
        })
        .await
}

/// 一次会话初始化产出的映射状态。
struct SessionInit {
    mapper: NodeMapper,
    mapping: PointRegistry,
    node_ids: Vec<ua::NodeId>,
}

enum InitOutcome {
    Ready(SessionInit),
    /// 配置里的点位在服务端找不到：重连无法修复，按 Fatal 结束会话。
    MissingPoint(String),
}

/// 从持久化文件加载点位映射缓存（JSON：point.id → NodeId 字符串）。文件不存在或损坏时
/// 返回空表，由发现流程重新解析，不阻断启动。
fn load_node_cache(path: &str) -> std::collections::HashMap<String, ua::NodeId> {
    let Ok(content) = std::fs::read_to_string(path) else {
        return std::collections::HashMap::new();
    };
    let Ok(raw) = serde_json::from_str::<std::collections::HashMap<String, String>>(&content)
    else {
        comm_core::log_err!("[MappingCache] 缓存文件 {path} 解析失败，忽略并重新发现");
        return std::collections::HashMap::new();
    };
    raw.into_iter()
        .filter_map(|(id, text)| text.parse::<ua::NodeId>().ok().map(|node| (id, node)))
        .collect()
}

/// 把点位映射缓存写入持久化文件。写失败仅告警，不影响会话。
fn save_node_cache(path: &str, cache: &std::collections::HashMap<String, ua::NodeId>) {
    let raw: std::collections::HashMap<&String, String> = cache
        .iter()
        .map(|(id, node)| (id, node.to_string()))
        .collect();
    match serde_json::to_string_pretty(&raw) {
        Ok(json) => {
            if let Err(error) = std::fs::write(path, json) {
                comm_core::log_err!("[MappingCache] 缓存文件 {path} 写入失败: {error}");
            }
        }
        Err(error) => comm_core::log_err!("[MappingCache] 缓存序列化失败: {error}"),
    }
}

/// 把 NodeId 重映射到新的命名空间索引（保留标识符）。重连后 NamespaceArray 下标可能变化，
/// 缓存的 NodeId 需按 URI 对应的新索引重建后才能复用。
fn remap_namespace(node_id: &ua::NodeId, new_index: u16) -> Option<ua::NodeId> {
    if node_id.namespace_index() == new_index {
        return Some(node_id.clone());
    }
    if let Some((_, numeric)) = node_id.as_numeric() {
        Some(ua::NodeId::numeric(new_index, numeric))
    } else if let Some((_, text)) = node_id.as_string() {
        Some(ua::NodeId::string(new_index, text.as_str()?))
    } else if let Some((_, guid)) = node_id.as_guid() {
        Some(ua::NodeId::guid(new_index, guid.clone()))
    } else if let Some((_, bytes)) = node_id.as_byte_string() {
        Some(ua::NodeId::byte_string(new_index, bytes.as_bytes()?))
    } else {
        None
    }
}

/// 缓存快路径：复用上一会话解析的点位 NodeId。按新命名空间索引重映射后，一次批量读
/// `UserAccessLevel` 校验节点仍存在且当前用户可读；通过的直接复用，未通过的交回主路径重解析。
/// 相比重新 TranslateBrowsePaths（1 次请求 + 逐点读访问级别），这里只需 1 次批量读。
async fn verify_cached_nodes(
    client: &ClientHandle,
    scope: &crate::client::NamespaceScope,
    opcua: &OpcuaConfig,
    points: &PointsConfig,
    cache: &std::collections::HashMap<String, ua::NodeId>,
) -> std::collections::HashMap<String, ua::NodeId> {
    let mut candidates: Vec<(String, ua::NodeId)> = Vec::new();
    for point in &points.points {
        let Some(cached) = cache.get(&point.id) else {
            continue;
        };
        let point_uri = point
            .namespace
            .as_deref()
            .unwrap_or_else(|| opcua.primary_namespace());
        let Some(binding) = scope.bindings().iter().find(|b| b.uri == point_uri) else {
            continue;
        };
        let Some(remapped) = remap_namespace(cached, binding.index) else {
            continue;
        };
        candidates.push((point.id.clone(), remapped));
    }

    let mut verified = std::collections::HashMap::new();
    if candidates.is_empty() {
        return verified;
    }

    let attributes: Vec<(ua::NodeId, ua::AttributeId)> = candidates
        .iter()
        .map(|(_, node)| (node.clone(), ua::AttributeId::USERACCESSLEVEL))
        .collect();
    let Ok(data_values) = client.read_many_attributes(&attributes).await else {
        return verified;
    };
    for ((point_id, node), data_value) in candidates.into_iter().zip(data_values) {
        // 节点级错误（如 BadNodeIdUnknown）说明缓存失效，交回重解析。
        if data_value.status().is_some_and(|status| !status.is_good()) {
            continue;
        }
        let readable = data_value
            .value()
            .and_then(|variant| variant.to_scalar::<ua::Byte>())
            .is_some_and(|level| level.value() & 0x01 != 0);
        if readable {
            verified.insert(point_id, node);
        }
    }
    verified
}

/// 主路径：用 `TranslateBrowsePathsToNodeIds` 按配置父链的 BrowseName 直接解析点位 NodeId。
///
/// 相比全量递归浏览（对地址空间每个节点读 DataType/AccessLevel/元数据），这里只针对配置点位
/// 构造 BrowsePath 并一次性批量解析，大地址空间下显著减少请求与往返。返回 `point.id → NodeId`；
/// 无法解析（父链缺失、状态码非 Good、命名空间不符或当前用户不可读）的点位不入表，由调用方
/// 回退全量浏览。服务整体失败时返回 `Err`，调用方按空表处理即回退。`skip` 中的点位（已由缓存
/// 快路径命中）不再重复解析。
async fn resolve_points_via_translate(
    client: &ClientHandle,
    scope: &crate::client::NamespaceScope,
    opcua: &OpcuaConfig,
    points: &PointsConfig,
    skip: &std::collections::HashSet<String>,
) -> Result<std::collections::HashMap<String, ua::NodeId>> {
    use comm_points::{ObjectConfig, PointConfig};
    use open62541::DataType as _;
    use open62541_sys::UA_NS0ID_HIERARCHICALREFERENCES;

    let objects: std::collections::HashMap<&str, &ObjectConfig> = points
        .objects
        .iter()
        .map(|object| (object.id.as_str(), object))
        .collect();

    let mut browse_paths = Vec::new();
    let mut path_points: Vec<(&PointConfig, u16)> = Vec::new();

    for point in &points.points {
        if skip.contains(&point.id) {
            continue;
        }
        let point_uri = point
            .namespace
            .as_deref()
            .unwrap_or_else(|| opcua.primary_namespace());
        let Some(binding) = scope.bindings().iter().find(|b| b.uri == point_uri) else {
            continue;
        };

        // 沿父链收集 BrowseName（根在前）；父对象缺失或超深度则放弃该点，交回全量浏览。
        let mut segments = vec![point.browse_name.clone()];
        let mut parent = Some(point.parent.clone());
        let mut depth = 0usize;
        let mut complete = true;
        while let Some(parent_id) = parent {
            if depth >= crate::client::MAX_BROWSE_DEPTH {
                complete = false;
                break;
            }
            let Some(object) = objects.get(parent_id.as_str()) else {
                complete = false;
                break;
            };
            segments.push(object.browse_name.clone());
            parent = object.parent.clone();
            depth += 1;
        }
        if !complete {
            continue;
        }
        segments.reverse();

        // 配置校验保证父子同命名空间，整条路径用点位所属命名空间索引构造 BrowseName。
        let elements: Vec<ua::RelativePathElement> = segments
            .iter()
            .map(|name| {
                ua::RelativePathElement::init()
                    .with_reference_type_id(&ua::NodeId::ns0(UA_NS0ID_HIERARCHICALREFERENCES))
                    .with_include_subtypes(true)
                    .with_is_inverse(false)
                    .with_target_name(&ua::QualifiedName::new(binding.index, name))
            })
            .collect();
        let relative_path = ua::RelativePath::init().with_elements(&elements);
        browse_paths.push(
            ua::BrowsePath::init()
                .with_starting_node(&ua::NodeId::numeric(0, 85))
                .with_relative_path(&relative_path),
        );
        path_points.push((point, binding.index));
    }

    let mut resolved = std::collections::HashMap::new();
    if browse_paths.is_empty() {
        return Ok(resolved);
    }

    let results = client
        .translate_browse_paths_to_node_ids(&browse_paths)
        .await?;
    for ((point, ns_index), result) in path_points.iter().zip(results) {
        if !result.status_code().is_good() {
            continue;
        }
        let Some(targets) = result.targets() else {
            continue;
        };
        let Some(target) = targets.iter().next() else {
            continue;
        };
        let expanded = target.target_id();
        if expanded.server_index() != 0 || !expanded.namespace_uri().is_null() {
            continue;
        }
        let node_id = expanded.node_id().clone();
        if node_id.namespace_index() != *ns_index {
            continue;
        }
        // 与全量浏览一致：过滤当前用户不可读的点位，避免订阅整体 BadUserAccessDenied。
        let access = crate::client::attributes::read_user_access_level(client, &node_id)
            .await
            .unwrap_or(0);
        if access & 0x01 == 0 {
            continue;
        }
        resolved.insert(point.id.clone(), node_id);
    }

    Ok(resolved)
}

/// 连接初始化：解析命名空间 → 发现节点 → 建立「本地点位 ↔ 远程节点」映射。
///
/// 映射建立的顺序决定可观测性：配置里的 `point.id` 是 local_id，发现结果的 NodeId 是外部节点，
/// 两者经 [`NodeMapper`] 换成 [`ExternalIdentity`](comm_core::ExternalIdentity) 后入表；
/// 订阅阶段只传 NodeId，由映射表反查回 local_id。
async fn initialize_session(
    client: &ClientHandle,
    opcua: &OpcuaConfig,
    points: &PointsConfig,
    cache: &mut std::collections::HashMap<String, ua::NodeId>,
) -> Result<InitOutcome> {
    // 每次建连/重连都重新解析索引，绝不沿用上一会话的 NamespaceArray 下标。
    let indices = crate::client::resolve_namespaces(client, &opcua.namespace_uris).await?;
    let scope = crate::client::NamespaceScope::from_config(opcua, &indices)?;

    // 缓存快路径：重连时复用上一会话的 NodeId（按新 ns 索引重映射 + 一次批量校验仍有效可读）。
    let mut translated = verify_cached_nodes(client, &scope, opcua, points, cache).await;
    // 缓存未命中的点位走 TranslateBrowsePaths 主路径；仅当仍有点位未解析时才回退全量递归浏览
    // （服务不支持/路径缺失/不可读等）。全部命中时跳过全量浏览，省去对地址空间每个节点的属性读取。
    let skip: std::collections::HashSet<String> = translated.keys().cloned().collect();
    if skip.len() < points.points.len() {
        translated.extend(
            resolve_points_via_translate(client, &scope, opcua, points, &skip)
                .await
                .unwrap_or_default(),
        );
    }
    let discovered_nodes = if points
        .points
        .iter()
        .all(|point| translated.contains_key(&point.id))
    {
        std::collections::HashMap::new()
    } else {
        crate::client::browse_objects_scoped(client, &scope).await?
    };

    let mapper = NodeMapper::from_scope(&opcua.endpoint, &scope);
    let mut mapping = PointRegistry::new();
    let mut node_ids = Vec::with_capacity(points.points.len());

    for point in &points.points {
        let point_uri = point
            .namespace
            .as_deref()
            .unwrap_or_else(|| opcua.primary_namespace());
        let Some(binding) = scope
            .bindings()
            .iter()
            .find(|binding| binding.uri == point_uri)
        else {
            anyhow::bail!(
                "点位 {} 的 namespace {point_uri} 未在连接命名空间中声明",
                point.id
            );
        };

        // 多命名空间时发现键在根层带 `alias#`；单命名空间仍是原 point.id。
        let qualified_id = if scope.is_multi() {
            format!("{}#{}", binding.alias, point.id)
        } else {
            point.id.clone()
        };
        // 优先用 TranslateBrowsePaths 的解析结果；未命中再走全量浏览：发现结果按层级路径命名，
        // 找不到路径名时按 NodeId 兜底匹配（兼容自定义 BrowseName），兜底必须同时校验命名空间
        // 索引，避免跨 ns 的同名 NodeId 误匹配。
        let node_id = translated.remove(&point.id).or_else(|| {
            discovered_nodes
                .get(&qualified_id)
                .or_else(|| {
                    discovered_nodes.values().find(|node_id| {
                        node_id.namespace_index() == binding.index
                            && node_id.to_string().ends_with(&format!(";s={}", point.id))
                    })
                })
                .cloned()
                .map(|node_id| node_id.to_ua_node_id())
        });
        let Some(node_id) = node_id else {
            return Ok(InitOutcome::MissingPoint(point.id.clone()));
        };

        // 无论经缓存/TranslateBrowsePaths/全量浏览哪条路径解析，都写入缓存供下次重连复用。
        cache.insert(point.id.clone(), node_id.clone());
        mapping.insert(mapper.mapping(&point.id, &node_id)?)?;
        node_ids.push(node_id);
    }

    anyhow::ensure!(!node_ids.is_empty(), "订阅点位为空");

    // 发现成功后写回缓存文件，供进程重启复用（重连同样会刷新）。
    if let Some(path) = opcua.mapping_cache_path.as_deref() {
        save_node_cache(path, cache);
    }

    Ok(InitOutcome::Ready(SessionInit {
        mapper,
        mapping,
        node_ids,
    }))
}

#[cfg(test)]
mod tests {
    use super::remap_namespace;
    use open62541::ua;

    #[test]
    fn remap_namespace_preserves_identifier_across_index_change() {
        // 数值标识符：索引变化时重建，标识符不变。
        let numeric = ua::NodeId::numeric(1, 42);
        let remapped = remap_namespace(&numeric, 2).unwrap();
        assert_eq!(remapped.namespace_index(), 2);
        assert_eq!(remapped.to_string(), "ns=2;i=42");

        // 字符串标识符同理。
        let text = ua::NodeId::string(1, "Temperature");
        let remapped = remap_namespace(&text, 3).unwrap();
        assert_eq!(remapped.to_string(), "ns=3;s=Temperature");
    }

    #[test]
    fn remap_namespace_same_index_returns_unchanged() {
        let numeric = ua::NodeId::numeric(2, 42);
        let remapped = remap_namespace(&numeric, 2).unwrap();
        assert_eq!(remapped.to_string(), numeric.to_string());
    }

    #[test]
    fn node_cache_persistence_round_trip() {
        let path =
            std::env::temp_dir().join(format!("opcua_mapping_cache_{}.json", std::process::id()));
        let path_str = path.to_str().unwrap();
        let mut cache = std::collections::HashMap::new();
        cache.insert("Temperature".to_string(), ua::NodeId::numeric(2, 42));
        cache.insert("Pressure".to_string(), ua::NodeId::string(3, "Pressure"));
        super::save_node_cache(path_str, &cache);

        let loaded = super::load_node_cache(path_str);
        assert_eq!(loaded.len(), 2);
        assert_eq!(loaded["Temperature"].to_string(), "ns=2;i=42");
        assert_eq!(loaded["Pressure"].to_string(), "ns=3;s=Pressure");
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn load_node_cache_missing_file_returns_empty() {
        let path =
            std::env::temp_dir().join(format!("opcua_mapping_absent_{}.json", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let loaded = super::load_node_cache(path.to_str().unwrap());
        assert!(loaded.is_empty());
    }
}
