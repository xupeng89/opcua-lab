use crate::security::SecuritySettings;
use anyhow::{Context, Result};
use comm_config::SubscriptionConfig;
use comm_core::PointQuality;
use open62541::{
    AsyncClient, AsyncMonitoredItem, AsyncSubscription, ClientBuilder, DataType as _,
    MonitoredItemCreateRequestBuilder, SubscriptionBuilder, ua,
};
use std::collections::{HashMap, HashSet};
use std::num::NonZeroU32;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use tokio::sync::mpsc;
use tokio::task::JoinSet;

// 连接及可用性检查：创建 Client 后读取标准 NamespaceArray 节点。
pub async fn connect_checked(
    endpoint: &str,
    timeout: std::time::Duration,
    security: &SecuritySettings,
) -> Result<AsyncClient> {
    let client = if security.is_secure() {
        build_secure_client(endpoint, security)?
    } else {
        AsyncClient::new(endpoint)?
    };
    let node = ua::NodeId::numeric(0, 2255);
    tokio::time::timeout(timeout, client.read_value(&node)).await??;
    Ok(client)
}

fn build_secure_client(endpoint: &str, security: &SecuritySettings) -> Result<AsyncClient> {
    let (certificate, private_key) = security.load_certificate()?;

    let mut builder = ClientBuilder::default_encryption(&certificate, &private_key)
        .context("创建加密客户端失败")?
        .security_policy_uri(ua::String::new(security.policy.uri())?)
        .security_mode(security.mode.to_ua())
        .client_description(
            ua::ApplicationDescription::init()
                .with_application_uri(&security.application_uri)
                .with_application_name("en-US", "DTSP OPC UA Client"),
        );

    builder = if security.accept_all {
        builder.accept_all()
    } else {
        builder.certificate_verification(security.certificate_verification()?)
    };

    if let (Some(username), Some(password)) = (&security.username, &security.password) {
        builder = builder.user_identity_token(&ua::UserIdentityToken::from(
            ua::UserNameIdentityToken::new(username, password),
        ));
    }

    Ok(builder.connect(endpoint)?.into_async())
}

pub async fn resolve_namespace(client: &AsyncClient, uri: &str) -> Result<u16> {
    let value = client.read_value(&ua::NodeId::numeric(0, 2255)).await?;
    let variant = value.value().context("NamespaceArray 没有 Value")?;
    let names = variant
        .to_array::<ua::String>()
        .context("NamespaceArray 不是 String 数组")?;
    let index = names
        .iter()
        .position(|name| name.as_str() == Some(uri))
        .with_context(|| format!("找不到 Namespace URI: {uri}"))?;
    Ok(u16::try_from(index)?)
}

#[derive(Debug, Clone)]
pub struct BrowseNode {
    pub node_id: ua::NodeId,
    pub browse_name: String,
    pub node_class: ua::NodeClass,
    pub data_type: Option<ua::NodeId>,
    pub children: Vec<BrowseNode>,
    pub access_level: Option<u8>,
    pub user_access_level: Option<u8>,
    pub value_rank: Option<i32>,
}

#[derive(Debug, Clone)]
pub struct PointUpdate {
    pub point_id: String,
    pub value: Option<String>,
    pub quality: PointQuality,
    /// 服务端数据源时间戳；缺失（如 Bad 状态）时为 None。
    pub source_time: Option<SystemTime>,
}

/// OPC UA StatusCode 质量位 → 内部统一质量。
///
/// `None`（DataValue 省略状态码）按 UA 规范视为 Good。
pub fn status_to_quality(status: Option<ua::StatusCode>) -> PointQuality {
    match status {
        None => PointQuality::Good,
        Some(code) if code.is_good() => PointQuality::Good,
        Some(code) if code.is_uncertain() => PointQuality::Uncertain,
        Some(_) => PointQuality::Bad,
    }
}

fn ua_datetime_to_systemtime(time: &ua::DateTime) -> Option<SystemTime> {
    let nanos = time.as_unix_timestamp_nanos();
    let nanos = u64::try_from(nanos).ok()?;
    Some(UNIX_EPOCH + std::time::Duration::from_nanos(nanos))
}

pub fn variant_to_string(variant: &ua::Variant) -> String {
    if let Some(v) = variant.to_scalar::<ua::Boolean>() {
        return v.value().to_string();
    }
    if let Some(v) = variant.to_scalar::<ua::Int32>() {
        return v.value().to_string();
    }
    if let Some(v) = variant.to_scalar::<ua::Int64>() {
        return v.value().to_string();
    }
    if let Some(v) = variant.to_scalar::<ua::UInt32>() {
        return v.value().to_string();
    }
    if let Some(v) = variant.to_scalar::<ua::Double>() {
        return format!("{:.3}", v.value());
    }
    if let Some(v) = variant.to_scalar::<ua::String>() {
        return v.as_str().unwrap_or("<invalid UTF-8>").to_owned();
    }
    format!("{variant:?}")
}

pub fn parse_write_variant(data_type: &ua::NodeId, input: &str) -> Result<ua::Variant> {
    Ok(match data_type_name(data_type) {
        "Boolean" => ua::Variant::scalar(ua::Boolean::new(input.parse::<bool>()?)),
        "Int32" => ua::Variant::scalar(ua::Int32::new(input.parse::<i32>()?)),
        "Int64" => ua::Variant::scalar(ua::Int64::new(input.parse::<i64>()?)),
        "Double" => {
            let value = input.parse::<f64>()?;
            anyhow::ensure!(value.is_finite(), "不能写入 NaN/Infinity");
            ua::Variant::scalar(ua::Double::new(value))
        }
        "String" => ua::Variant::scalar(ua::String::new(input)?),
        other => anyhow::bail!("暂不支持写入类型: {other}"),
    })
}

pub async fn write_typed_value(
    client: &AsyncClient,
    node_id: &ua::NodeId,
    input: &str,
) -> Result<()> {
    let access = read_user_access_level(client, node_id).await?;
    anyhow::ensure!(access & 0x02 != 0, "当前用户没有写权限");
    let rank = read_value_rank(client, node_id).await?;
    anyhow::ensure!(rank == -1, "仅支持标量写入，ValueRank={rank}");
    let data_type = read_data_type(client, node_id).await?;
    let data_value = ua::DataValue::new(parse_write_variant(&data_type, input)?);
    client.write_value(node_id, &data_value).await?;
    Ok(())
}

/// 批量读取的单项结果。单项失败只体现在 status/value，不影响其他节点。
#[derive(Debug, Clone)]
pub struct BatchReadItem {
    pub node_id: ua::NodeId,
    /// `None` 按 UA 规范视为 Good。
    pub status: Option<ua::StatusCode>,
    pub value: Option<String>,
    pub quality: PointQuality,
}

/// 一次请求批量读取多个节点的 Value。
///
/// 只有整条请求失败（如连接中断）才返回 Err；节点级错误在 [`BatchReadItem`] 中返回。
pub async fn read_values(
    client: &AsyncClient,
    node_ids: &[ua::NodeId],
) -> Result<Vec<BatchReadItem>> {
    let attributes = node_ids
        .iter()
        .map(|node_id| (node_id.clone(), ua::AttributeId::VALUE))
        .collect::<Vec<_>>();
    let data_values = client.read_many_attributes(&attributes).await?;

    Ok(node_ids
        .iter()
        .cloned()
        .zip(data_values)
        .map(|(node_id, data_value)| BatchReadItem {
            node_id,
            status: data_value.status(),
            value: data_value.value().map(variant_to_string),
            quality: status_to_quality(data_value.status()),
        })
        .collect())
}

/// 批量写入的单项结果。
#[derive(Debug, Clone)]
pub struct BatchWriteItem {
    pub node_id: ua::NodeId,
    pub status: ua::StatusCode,
}

/// 一次请求批量写入多个节点（Value 属性）。
///
/// 只有整条请求失败才返回 Err；节点级错误（权限、范围、类型）在 [`BatchWriteItem`] 中返回。
pub async fn write_values(
    client: &AsyncClient,
    writes: &[(ua::NodeId, ua::DataValue)],
) -> Result<Vec<BatchWriteItem>> {
    let nodes_to_write = writes
        .iter()
        .map(|(node_id, value)| {
            ua::WriteValue::init()
                .with_node_id(node_id)
                .with_attribute_id(&ua::AttributeId::VALUE)
                .with_value(value)
        })
        .collect::<Vec<_>>();
    let request = ua::WriteRequest::init().with_nodes_to_write(&nodes_to_write);

    let response = client.service_request(request).await?;
    let Some(results) = response.results() else {
        anyhow::bail!("WriteResponse 缺少 results");
    };
    anyhow::ensure!(
        results.len() == writes.len(),
        "WriteResponse 结果数量与请求不一致"
    );

    Ok(writes
        .iter()
        .map(|(node_id, _)| node_id)
        .cloned()
        .zip(results)
        .map(|(node_id, status)| BatchWriteItem { node_id, status })
        .collect())
}

pub async fn read_typed_value(client: &AsyncClient, node_id: &ua::NodeId) -> Result<String> {
    let value = client.read_value(node_id).await?;
    let variant = value.value().context("节点 Value 为空")?;
    Ok(variant_to_string(variant))
}

/// 订阅与监控项参数。默认值取自 OPC UA 规范默认值，显式暴露以便按采样率、
/// 网络带宽和点位数调整。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SubscriptionOptions {
    pub publishing_interval: Duration,
    /// `None` 表示跟随发布间隔（UA 的 samplingInterval = -1）。
    pub sampling_interval: Option<Duration>,
    pub queue_size: u32,
    pub discard_oldest: bool,
    pub lifetime_count: u32,
    pub max_keep_alive_count: NonZeroU32,
}

impl Default for SubscriptionOptions {
    fn default() -> Self {
        Self {
            publishing_interval: Duration::from_millis(500),
            sampling_interval: None,
            queue_size: 1,
            discard_oldest: true,
            lifetime_count: 10_000,
            max_keep_alive_count: NonZeroU32::new(10).expect("10 非零"),
        }
    }
}

impl SubscriptionOptions {
    /// 从 `config/client.toml` 的 `[connections.opcua.subscription]` 构建。
    /// 缺省段使用默认值；非法的零值直接报错，不静默回退。
    pub fn from_config(config: Option<&SubscriptionConfig>) -> Result<Self> {
        let Some(config) = config else {
            return Ok(Self::default());
        };

        anyhow::ensure!(
            config.publishing_interval_ms > 0,
            "subscription.publishing_interval_ms 必须大于 0"
        );
        anyhow::ensure!(config.queue_size > 0, "subscription.queue_size 必须大于 0");
        let max_keep_alive_count = NonZeroU32::new(config.max_keep_alive_count)
            .context("subscription.max_keep_alive_count 必须大于 0")?;

        Ok(Self {
            publishing_interval: Duration::from_millis(config.publishing_interval_ms),
            sampling_interval: config.sampling_interval_ms.map(Duration::from_millis),
            queue_size: config.queue_size,
            discard_oldest: config.discard_oldest,
            lifetime_count: config.lifetime_count,
            max_keep_alive_count,
        })
    }
}

/// 一次连接会话内的 Subscription 及其全部监控项后台任务。
///
/// 在 LocalSet 中创建使用：
/// - 创建订阅或任一监控项失败时返回 `Err`，已建订阅随 drop 自动删除，调用方应重连；
/// - 根 `tx` 不被长期持有：监控项全部结束后通道自动关闭，接收端 `recv() == None` 可信；
/// - Drop 时 [`JoinSet`] 取消全部监控项任务，[`AsyncSubscription`] 的 Drop 会
///   best-effort 向服务端发送 DeleteSubscriptions。会话结束（含重连）前 drop 即可。
///
/// 注意：open62541 0.12 在断线时监控项数据流通常静默挂起、既不结束也不报错，
/// 因此上层仍必须靠心跳主动判定断线，不能只等 [`Self::join_next()`]。
pub struct SubscriptionSession {
    // 仅为 Drop 时自动发送 DeleteSubscriptions 而持有，不直接读取。
    #[allow(dead_code)]
    subscription: AsyncSubscription,
    tasks: JoinSet<()>,
}

impl SubscriptionSession {
    pub async fn start(
        client: &AsyncClient,
        points: &[(String, ua::NodeId)],
        tx: mpsc::UnboundedSender<PointUpdate>,
        options: SubscriptionOptions,
    ) -> Result<Self> {
        let (_, subscription) = SubscriptionBuilder::default()
            .requested_publishing_interval(Some(options.publishing_interval))
            .requested_lifetime_count(options.lifetime_count)
            .requested_max_keep_alive_count(Some(options.max_keep_alive_count))
            .create(client)
            .await?;
        let mut tasks = JoinSet::new();

        for (name, node_id) in points {
            let request = MonitoredItemCreateRequestBuilder::new([node_id.clone()])
                .sampling_interval(options.sampling_interval)
                .queue_size(options.queue_size)
                .discard_oldest(options.discard_oldest);
            let results = AsyncMonitoredItem::create(&subscription, request).await?;
            let Ok::<[_; 1], _>([result]) = results.try_into() else {
                anyhow::bail!("创建监控项返回了意外数量的结果");
            };
            let (_, mut monitored_item) = result?;
            let name = name.clone();
            let tx = tx.clone();
            tasks.spawn_local(async move {
                while let Some(data_value) = monitored_item.next().await {
                    let update = PointUpdate {
                        point_id: name.clone(),
                        value: data_value.value().map(variant_to_string),
                        quality: status_to_quality(data_value.status()),
                        source_time: data_value
                            .source_timestamp()
                            .and_then(ua_datetime_to_systemtime),
                    };
                    if tx.send(update).is_err() {
                        break;
                    }
                }
            });
        }

        // 显式丢弃根 sender：只有任务持有的 clone 存活，通道关闭成为真实的生命周期信号。
        drop(tx);

        Ok(Self {
            subscription,
            tasks,
        })
    }

    /// 任一监控项任务结束即返回结果；任务集合为空或已全部结束时返回 `None`。
    pub async fn join_next(&mut self) -> Option<std::result::Result<(), tokio::task::JoinError>> {
        self.tasks.join_next().await
    }
}

pub async fn browse_objects(client: &AsyncClient, ns: u16) -> Result<HashMap<String, ua::NodeId>> {
    // OPC UA 标准 ObjectsFolder：ns=0;i=85
    let objects_node = ua::NodeId::numeric(0, 85);

    let references = browse_all(client, &objects_node).await?;

    // 从 ObjectsFolder 的 Browse 结果中查找 Process
    let process_reference = references
        .iter()
        .find(|reference| reference.browse_name().to_string() == format!("{ns}:Process"))
        .context("ObjectsFolder 下未找到 Process 对象")?;

    // 确保节点属于当前 Server
    if process_reference.node_id().server_index() != 0
        || !process_reference.node_id().namespace_uri().is_null()
    {
        anyhow::bail!("Process 指向远程节点或使用 Namespace URI，暂不支持");
    }

    // 从 ExpandedNodeId 获取 NodeId
    let process_node = process_reference.node_id().node_id().clone();

    let children = browse_all(client, &process_node).await?;

    let mut discovered_nodes = HashMap::new();
    for child in &children {
        // 只处理本地 Server 的节点
        if child.node_id().server_index() != 0 || !child.node_id().namespace_uri().is_null() {
            continue;
        }

        // 当前实验的变量 BrowseName 使用 ns:名称
        let browse_name = child.browse_name().to_string();
        let prefix = format!("{ns}:");

        if let Some(name) = browse_name.strip_prefix(&prefix) {
            let node_id = child.node_id().node_id().clone();

            // 过滤当前用户不可读的点位：否则订阅会因 BadUserAccessDenied 整体失败。
            let readable = read_user_access_level(client, &node_id)
                .await
                .is_ok_and(|level| level & 0x01 != 0);
            if readable {
                discovered_nodes.insert(name.to_string(), node_id);
            }
        }
    }

    Ok(discovered_nodes)
}

async fn browse_all(
    client: &AsyncClient,
    node_id: &ua::NodeId,
) -> Result<Vec<ua::ReferenceDescription>> {
    let description = ua::BrowseDescription::default().with_node_id(node_id);

    let (mut references, mut continuation_point) = client.browse(&description).await?;

    while let Some(point) = continuation_point {
        let mut results = client.browse_next(&[point]).await?;

        let result = results.pop().context("BrowseNext 没有返回结果")?;

        let (next_references, next_point) = result?;

        references.extend(next_references);
        continuation_point = next_point;
    }

    Ok(references)
}

pub async fn browse_tree(
    client: &AsyncClient,
    root: ua::NodeId,
    namespace_index: u16,
    max_depth: usize,
) -> Result<Vec<BrowseNode>> {
    // 保存待处理节点及其在树中的路径
    let mut stack = vec![(root, Vec::<usize>::new(), 0usize)];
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
            let expanded = reference.node_id();

            if expanded.server_index() != 0 || !expanded.namespace_uri().is_null() {
                continue;
            }

            let child_id = expanded.node_id().clone();

            if child_id.namespace_index() != namespace_index {
                continue;
            }

            let node_class = reference.node_class().clone();

            let index = children.len();

            let data_type = if node_class == ua::NodeClass::VARIABLE {
                Some(read_data_type(client, &child_id).await?)
            } else {
                None
            };

            let access_level = if node_class == ua::NodeClass::VARIABLE {
                Some(read_access_level(client, &child_id).await?)
            } else {
                None
            };
            let user_access_level = if node_class == ua::NodeClass::VARIABLE {
                Some(read_user_access_level(client, &child_id).await?)
            } else {
                None
            };

            let value_rank = if node_class == ua::NodeClass::VARIABLE {
                Some(read_value_rank(client, &child_id).await?)
            } else {
                None
            };
            children.push(BrowseNode {
                node_id: child_id.clone(),
                browse_name: reference.browse_name().to_string(),
                node_class: node_class.clone(),
                data_type,
                children: Vec::new(),
                access_level,
                user_access_level,
                value_rank,
            });

            if node_class == ua::NodeClass::OBJECT {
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

pub async fn read_data_type(client: &AsyncClient, node_id: &ua::NodeId) -> Result<ua::NodeId> {
    let result = client
        .read_attribute(node_id, ua::AttributeId::DATATYPE_T)
        .await?;

    let variant = result.value().context("DataType 属性没有返回值")?;

    let data_type = variant
        .to_scalar::<ua::NodeId>()
        .context("DataType 属性不是 NodeId 类型")?;

    Ok(data_type.clone())
}

pub fn data_type_name(data_type: &ua::NodeId) -> &'static str {
    match format!("{data_type:?}").as_str() {
        "\"i=1\"" => "Boolean",
        "\"i=2\"" => "SByte",
        "\"i=3\"" => "Byte",
        "\"i=4\"" => "Int16",
        "\"i=5\"" => "UInt16",
        "\"i=6\"" => "Int32",
        "\"i=7\"" => "UInt32",
        "\"i=8\"" => "Int64",
        "\"i=9\"" => "UInt64",
        "\"i=10\"" => "Float",
        "\"i=11\"" => "Double",
        "\"i=12\"" => "String",
        _ => "Unknown",
    }
}

pub async fn read_access_level(client: &AsyncClient, node_id: &ua::NodeId) -> Result<u8> {
    let result = client
        .read_attribute(node_id, ua::AttributeId::ACCESSLEVEL_T)
        .await?;

    let variant = result.value().context("AccessLevel 属性没有返回值")?;

    let access_level = variant
        .to_scalar::<ua::Byte>()
        .context("AccessLevel 属性类型错误")?;

    Ok(access_level.value())
}

pub async fn read_user_access_level(client: &AsyncClient, node_id: &ua::NodeId) -> Result<u8> {
    let result = client
        .read_attribute(node_id, ua::AttributeId::USERACCESSLEVEL_T)
        .await?;

    let variant = result.value().context("UserAccessLevel 属性没有返回值")?;

    let level = variant
        .to_scalar::<ua::Byte>()
        .context("UserAccessLevel 类型错误")?;

    Ok(level.value())
}

pub async fn read_value_rank(client: &AsyncClient, node_id: &ua::NodeId) -> Result<i32> {
    let result = client
        .read_attribute(node_id, ua::AttributeId::VALUERANK_T)
        .await?;

    let variant = result.value().context("ValueRank 属性没有返回值")?;

    let rank = variant
        .to_scalar::<ua::Int32>()
        .context("ValueRank 类型错误")?;

    Ok(rank.value())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn subscription_options_follow_config_and_validate() {
        let config = SubscriptionConfig {
            publishing_interval_ms: 1_000,
            sampling_interval_ms: Some(250),
            queue_size: 10,
            discard_oldest: false,
            lifetime_count: 300,
            max_keep_alive_count: 3,
        };
        let options = SubscriptionOptions::from_config(Some(&config)).unwrap();
        assert_eq!(options.publishing_interval, Duration::from_millis(1_000));
        assert_eq!(options.sampling_interval, Some(Duration::from_millis(250)));
        assert_eq!(options.queue_size, 10);
        assert!(!options.discard_oldest);
        assert_eq!(options.max_keep_alive_count.get(), 3);

        assert_eq!(
            SubscriptionOptions::from_config(None).unwrap(),
            SubscriptionOptions::default()
        );

        let invalid = SubscriptionConfig {
            publishing_interval_ms: 0,
            ..config.clone()
        };
        assert!(SubscriptionOptions::from_config(Some(&invalid)).is_err());

        let invalid = SubscriptionConfig {
            max_keep_alive_count: 0,
            ..config
        };
        assert!(SubscriptionOptions::from_config(Some(&invalid)).is_err());
    }

    // OPC UA 状态码质量位：Good=0x00，Uncertain=0x40...，Bad=0x80...
    #[test]
    fn status_quality_mapping() {
        assert_eq!(status_to_quality(None), PointQuality::Good);
        assert_eq!(
            status_to_quality(Some(ua::StatusCode::GOOD)),
            PointQuality::Good
        );
        assert_eq!(
            status_to_quality(Some(ua::StatusCode::UNCERTAIN)),
            PointQuality::Uncertain
        );
        assert_eq!(
            status_to_quality(Some(ua::StatusCode::BAD)),
            PointQuality::Bad
        );
    }
}
