//! 写入队列：只缓存可安全重放的写入，重连后按原顺序补发。
//!
//! 判断依据是 [`WriteFailureKind`]：客户端在发送前就拒绝（未连接、会话未激活）
//! 可以排队；连接中途关闭、超时或通信中断的结果未知，重放可能造成重复写，
//! 因此直接丢弃并报告。
//!
//! 队列条目保存跨会话的稳定身份（[`ServerIdentity`] + [`WriteTarget`]），
//! [`PreparedWrite`] 只作为当前会话的快速发送缓存；切换到不同 Server、超过有效期
//! 或已进入终态的条目不会发送。

use std::collections::VecDeque;
use std::fmt;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, bail, ensure};
use open62541::ua;
use serde_json::{Map, Value, json};

use crate::client::attributes::{read_enum_values, read_struct_schema};
use crate::client::browse::{PathResolution, browse_path, translate_path};
use crate::client::handle::ClientHandle;
use crate::client::namespace::NamespaceScope;
use crate::client::node_ref::NodeRef;
use crate::client::write::{PreparedWrite, WriteFailureKind, classify_write_error, write_prepared};
use crate::common::conversion::data_type_name;
use crate::node_mapping::identifier_of;

/// 默认队列容量：足够覆盖一次短暂断线的操作，又不至于在服务端长期不可用时无限堆积。
pub const DEFAULT_WRITE_QUEUE_CAPACITY: usize = 256;

/// 队列条目默认有效期：超过后不再补发，避免无限期重放旧命令。
pub const DEFAULT_WRITE_QUEUE_MAX_AGE: Duration = Duration::from_secs(300);

/// Server 稳定身份：多因素判定，只有全部已知因子一致才视为原 Server。
///
/// - `endpoint`：连接目标，必须一致。
/// - `application_uri`：服务端 ApplicationUri，双方都取得时必须一致。
/// - `server_certificate`：安全连接下服务端证书 DER，双方都取得时必须一致。
///
/// 任一因子不一致，或一侧有值而另一侧缺失（无法确认同一 Server），
/// 都不允许恢复队列，旧条目按 `TargetChanged` 丢弃。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServerIdentity {
    pub endpoint: String,
    pub application_uri: Option<String>,
    pub server_certificate: Option<Vec<u8>>,
}

impl ServerIdentity {
    #[must_use]
    pub fn new(endpoint: impl Into<String>, application_uri: Option<String>) -> Self {
        Self {
            endpoint: endpoint.into(),
            application_uri: application_uri.filter(|uri| !uri.trim().is_empty()),
            server_certificate: None,
        }
    }

    /// 附加服务端证书 DER；空证书视为未取得。
    #[must_use]
    pub fn with_server_certificate(mut self, certificate: Option<Vec<u8>>) -> Self {
        self.server_certificate = certificate.filter(|bytes| !bytes.is_empty());
        self
    }

    /// 是否为同一 Server：endpoint、ApplicationUri 与服务端证书必须全部确认一致。
    #[must_use]
    pub fn matches(&self, other: &Self) -> bool {
        self.endpoint == other.endpoint
            && self.application_uri == other.application_uri
            && self.server_certificate == other.server_certificate
    }
}

/// NodeId 标识符类型（不含当前会话的命名空间索引）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NodeIdentifierType {
    Numeric,
    String,
    Guid,
    ByteString,
}

impl NodeIdentifierType {
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Numeric => "numeric",
            Self::String => "string",
            Self::Guid => "guid",
            Self::ByteString => "byte_string",
        }
    }

    fn parse(text: &str) -> Result<Self> {
        match text {
            "numeric" => Ok(Self::Numeric),
            "string" => Ok(Self::String),
            "guid" => Ok(Self::Guid),
            "byte_string" => Ok(Self::ByteString),
            other => bail!("未知 NodeId 标识符类型: {other}"),
        }
    }
}

/// 写入目标的稳定身份：namespace URI + 标识符类型/值；配置点位额外保留业务点位路径。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WriteTarget {
    pub namespace_uri: String,
    pub identifier_type: NodeIdentifierType,
    pub identifier: String,
    /// 来源为配置点位时的业务点位路径/配置 ID；直接按 NodeId 写入时为 `None`。
    pub point_path: Option<String>,
}

impl WriteTarget {
    /// 从当前会话的节点引用提取稳定身份（不保存命名空间索引）。
    pub fn from_node_id(
        node_id: impl Into<NodeRef>,
        namespace_uri: impl Into<String>,
        point_path: Option<String>,
    ) -> Result<Self> {
        let node_id = node_id.into();
        let namespace_uri = namespace_uri.into();
        ensure!(
            !namespace_uri.trim().is_empty(),
            "写入目标的 namespace_uri 不能为空"
        );
        let normalized = identifier_of(node_id.as_ua_node_id())?;
        let (kind, identifier) = normalized
            .split_once('=')
            .with_context(|| format!("NodeId 标识符格式异常: {normalized}"))?;
        let identifier_type = match kind {
            "i" => NodeIdentifierType::Numeric,
            "s" => NodeIdentifierType::String,
            "g" => NodeIdentifierType::Guid,
            "b" => NodeIdentifierType::ByteString,
            other => bail!("不支持的 NodeId 标识符类型前缀: {other}"),
        };
        Ok(Self {
            namespace_uri,
            identifier_type,
            identifier: identifier.to_owned(),
            point_path,
        })
    }

    /// 用当前会话解析出的命名空间索引还原节点引用。
    pub fn to_node_id(&self, namespace_index: u16) -> Result<NodeRef> {
        match self.identifier_type {
            NodeIdentifierType::Numeric => {
                let value = self
                    .identifier
                    .parse::<u32>()
                    .with_context(|| format!("Numeric NodeId 解析失败: {}", self.identifier))?;
                Ok(NodeRef::numeric(namespace_index, value))
            }
            NodeIdentifierType::String => Ok(NodeRef::string(namespace_index, &self.identifier)),
            NodeIdentifierType::Guid => Ok(NodeRef::from(ua::NodeId::guid(
                namespace_index,
                parse_guid(&self.identifier)?,
            ))),
            NodeIdentifierType::ByteString => {
                let bytes = decode_hex(&self.identifier).context("ByteString NodeId 解析失败")?;
                Ok(NodeRef::from(ua::NodeId::byte_string(
                    namespace_index,
                    &bytes,
                )))
            }
        }
    }
}

/// 写入重放安全策略：默认不自动重放，只有业务明确声明为幂等时才允许入队补发。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ReplayPolicy {
    /// 非幂等（默认）：不自动重放；典型如读-改-写或带副作用的操作。
    #[default]
    NonIdempotent,
    /// 幂等：重复提交同一绝对写入可证明安全，例如把点位设置为固定值。
    Idempotent,
}

impl ReplayPolicy {
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::NonIdempotent => "non_idempotent",
            Self::Idempotent => "idempotent",
        }
    }

    #[must_use]
    pub fn allows_replay(self) -> bool {
        matches!(self, Self::Idempotent)
    }

    fn parse(text: &str) -> Result<Self> {
        match text {
            "idempotent" => Ok(Self::Idempotent),
            "non_idempotent" => Ok(Self::NonIdempotent),
            other => bail!("未知写入重放策略: {other}"),
        }
    }
}

/// 队列条目状态语义；只有 `Pending` / `Retryable` 允许自动补发。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WriteQueueState {
    Pending,
    Retryable,
    Rejected,
    Unknown,
    Expired,
    TargetChanged,
    NonIdempotent,
}

impl WriteQueueState {
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Retryable => "retryable",
            Self::Rejected => "rejected",
            Self::Unknown => "unknown",
            Self::Expired => "expired",
            Self::TargetChanged => "target_changed",
            Self::NonIdempotent => "non_idempotent",
        }
    }

    #[must_use]
    pub fn is_replayable(self) -> bool {
        matches!(self, Self::Pending | Self::Retryable)
    }

    fn parse(text: &str) -> Result<Self> {
        match text {
            "pending" => Ok(Self::Pending),
            "retryable" => Ok(Self::Retryable),
            "rejected" => Ok(Self::Rejected),
            "unknown" => Ok(Self::Unknown),
            "expired" => Ok(Self::Expired),
            "target_changed" => Ok(Self::TargetChanged),
            "non_idempotent" => Ok(Self::NonIdempotent),
            other => bail!("未知写入队列状态: {other}"),
        }
    }
}

impl fmt::Display for WriteQueueState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// 一条等待补发的写入。
///
/// `label` 只用于日志；`target` / `server` 是跨会话稳定身份；`write` 是当前会话的
/// 发送缓存，跨 Server 重启后必须按 `target` 重新解析并刷新。
#[derive(Debug, Clone)]
pub struct QueuedWrite {
    pub label: String,
    pub target: WriteTarget,
    pub server: ServerIdentity,
    /// 入队原因（如触发重试的连接类错误）。
    pub reason: String,
    /// 入队时间。
    pub created_at: SystemTime,
    /// 当前状态语义；终态条目不会被重新标为可重试。
    pub state: WriteQueueState,
    /// 重放安全策略；默认非幂等，只有明确启用才允许自动补发。
    pub replay_policy: ReplayPolicy,
    /// 当前会话的发送缓存；由本模块在入队、序列化与重放时维护，不对外暴露。
    write: PreparedWrite,
}

impl QueuedWrite {
    #[must_use]
    pub fn new(
        label: impl Into<String>,
        write: PreparedWrite,
        target: WriteTarget,
        server: ServerIdentity,
        reason: impl Into<String>,
        created_at: SystemTime,
    ) -> Self {
        Self {
            label: label.into(),
            target,
            server,
            reason: reason.into(),
            created_at,
            state: WriteQueueState::Pending,
            replay_policy: ReplayPolicy::NonIdempotent,
            write,
        }
    }

    #[must_use]
    pub fn with_state(mut self, state: WriteQueueState) -> Self {
        self.state = state;
        self
    }

    /// 显式声明重放策略；默认非幂等，只有业务确认可安全重放时才设为 [`ReplayPolicy::Idempotent`]。
    #[must_use]
    pub fn with_replay_policy(mut self, replay_policy: ReplayPolicy) -> Self {
        self.replay_policy = replay_policy;
        self
    }

    #[must_use]
    pub fn is_replayable(&self) -> bool {
        self.state.is_replayable()
    }

    /// 标记为可重试；仅 `Pending` / `Retryable` 可以转换，终态返回 `false` 且状态不变。
    pub fn mark_retryable(&mut self) -> bool {
        if !self.state.is_replayable() {
            return false;
        }
        self.state = WriteQueueState::Retryable;
        true
    }

    #[must_use]
    pub fn is_expired(&self, now: SystemTime, max_age: Duration) -> bool {
        now.duration_since(self.created_at)
            .is_ok_and(|elapsed| elapsed >= max_age)
    }

    /// 序列化为 JSON（包含稳定身份、状态、入队信息与写入值）。
    pub fn to_json(&self) -> Result<String> {
        serde_json::to_string(&self.to_json_value()?).context("写入队列条目序列化失败")
    }

    /// 从 JSON 反序列化；写入值会恢复为当前会话可发送的 [`PreparedWrite`]。
    pub fn from_json(json: &str) -> Result<Self> {
        let value: Value = serde_json::from_str(json)
            .with_context(|| format!("写入队列条目 JSON 解析失败: {json}"))?;
        Self::from_json_value(&value)
    }

    fn to_json_value(&self) -> Result<Value> {
        let value = self
            .write
            .value()
            .value()
            .context("写入队列条目缺少写入值")?;
        Ok(json!({
            "label": &self.label,
            "server": {
                "endpoint": &self.server.endpoint,
                "application_uri": &self.server.application_uri,
                "server_certificate": self
                    .server
                    .server_certificate
                    .as_deref()
                    .map(encode_hex),
            },
            "target": {
                "namespace_uri": &self.target.namespace_uri,
                "identifier_type": self.target.identifier_type.as_str(),
                "identifier": &self.target.identifier,
                "point_path": &self.target.point_path,
            },
            "reason": &self.reason,
            "created_at_unix_ms": system_time_to_unix_ms(self.created_at)?,
            "state": self.state.as_str(),
            "replay_policy": self.replay_policy.as_str(),
            "cached_node_id": self.write.node_id().to_string(),
            "value": encode_variant(value)?,
        }))
    }

    fn from_json_value(value: &Value) -> Result<Self> {
        let object = value.as_object().context("写入队列条目必须是 JSON 对象")?;

        let server_object = required_object(object, "server")?;
        let server_certificate = optional_str(server_object, "server_certificate")?
            .map(|text| decode_hex(&text))
            .transpose()?;
        let server = ServerIdentity::new(
            required_str(server_object, "endpoint")?,
            optional_str(server_object, "application_uri")?,
        )
        .with_server_certificate(server_certificate);
        ensure!(
            !server.endpoint.trim().is_empty(),
            "写入队列条目的 server.endpoint 不能为空"
        );

        let target_object = required_object(object, "target")?;
        let target = WriteTarget {
            namespace_uri: required_str(target_object, "namespace_uri")?.to_owned(),
            identifier_type: NodeIdentifierType::parse(required_str(
                target_object,
                "identifier_type",
            )?)?,
            identifier: required_str(target_object, "identifier")?.to_owned(),
            point_path: optional_str(target_object, "point_path")?,
        };
        ensure!(
            !target.namespace_uri.trim().is_empty(),
            "写入队列条目的 target.namespace_uri 不能为空"
        );
        target
            .to_node_id(0)
            .context("写入队列条目的 target 标识符无效")?;

        let cached_node_id: ua::NodeId = required_str(object, "cached_node_id")?
            .parse()
            .map_err(|error| anyhow::anyhow!("cached_node_id 解析失败: {error}"))?;
        let created_at_ms = object
            .get("created_at_unix_ms")
            .and_then(Value::as_u64)
            .context("写入队列条目缺少整数 created_at_unix_ms")?;
        let created_at = UNIX_EPOCH
            .checked_add(Duration::from_millis(created_at_ms))
            .context("created_at_unix_ms 超出范围")?;

        Ok(Self {
            label: required_str(object, "label")?.to_owned(),
            target,
            server,
            reason: required_str(object, "reason")?.to_owned(),
            created_at,
            state: WriteQueueState::parse(required_str(object, "state")?)?,
            replay_policy: match optional_str(object, "replay_policy")? {
                Some(text) => ReplayPolicy::parse(&text)?,
                None => ReplayPolicy::NonIdempotent,
            },
            write: PreparedWrite::new(
                NodeRef::from(cached_node_id),
                ua::DataValue::new(decode_variant(required_value(object, "value")?)?),
            ),
        })
    }
}

/// 有界 FIFO 写入队列。
#[derive(Debug, Clone)]
pub struct WriteQueue {
    items: VecDeque<QueuedWrite>,
    capacity: usize,
    max_age: Duration,
}

impl Default for WriteQueue {
    fn default() -> Self {
        Self::new(DEFAULT_WRITE_QUEUE_CAPACITY)
    }
}

impl WriteQueue {
    #[must_use]
    pub fn new(capacity: usize) -> Self {
        Self::with_max_age(capacity, DEFAULT_WRITE_QUEUE_MAX_AGE)
    }

    #[must_use]
    pub fn with_max_age(capacity: usize, max_age: Duration) -> Self {
        Self {
            items: VecDeque::new(),
            capacity: capacity.max(1),
            max_age,
        }
    }

    /// 入队；队列满时返回 `false` 并丢弃该条目，由调用方负责记日志。
    pub fn push(&mut self, item: QueuedWrite) -> bool {
        if self.items.len() >= self.capacity {
            return false;
        }
        self.items.push_back(item);
        true
    }

    #[must_use]
    pub fn len(&self) -> usize {
        self.items.len()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.items.is_empty()
    }

    #[must_use]
    pub fn capacity(&self) -> usize {
        self.capacity
    }

    #[must_use]
    pub fn max_age(&self) -> Duration {
        self.max_age
    }

    /// 清空队列；切换到不同 Server 时必须调用，避免把旧目标的写入发给新目标。
    pub fn clear(&mut self) {
        self.items.clear();
    }

    fn push_front(&mut self, item: QueuedWrite) {
        self.items.push_front(item);
    }

    fn pop_front(&mut self) -> Option<QueuedWrite> {
        self.items.pop_front()
    }

    /// 取出下一条可发送的写入；终态、目标 Server 变化或已过期的队首直接出队并返回丢弃结果。
    fn take_sendable(&mut self, server: &ServerIdentity, now: SystemTime) -> TakeOutcome {
        let Some(mut item) = self.pop_front() else {
            return TakeOutcome::Empty;
        };
        let label = item.label.clone();
        if !item.is_replayable() {
            let state = item.state;
            return TakeOutcome::Dropped(WriteQueueOutcome::Dropped {
                label,
                state,
                reason: format!("条目状态为 {state}，不可自动重放"),
            });
        }
        if !item.replay_policy.allows_replay() {
            item.state = WriteQueueState::NonIdempotent;
            return TakeOutcome::Dropped(WriteQueueOutcome::Dropped {
                label,
                state: item.state,
                reason: "写入未声明为幂等，默认不自动重放".into(),
            });
        }
        if !item.server.matches(server) {
            item.state = WriteQueueState::TargetChanged;
            return TakeOutcome::Dropped(WriteQueueOutcome::Dropped {
                label,
                state: item.state,
                reason: format!(
                    "目标 Server 已变化（入队 {}，当前 {}）",
                    item.server.endpoint, server.endpoint
                ),
            });
        }
        if item.is_expired(now, self.max_age) {
            item.state = WriteQueueState::Expired;
            return TakeOutcome::Dropped(WriteQueueOutcome::Dropped {
                label,
                state: item.state,
                reason: format!("超过队列有效期 {}ms", self.max_age.as_millis()),
            });
        }
        TakeOutcome::Send(Box::new(item))
    }
}

/// 队首检查结果：可发送 / 应丢弃 / 队列为空。
#[derive(Debug)]
enum TakeOutcome {
    Empty,
    Send(Box<QueuedWrite>),
    Dropped(WriteQueueOutcome),
}

/// 单次补发的结果。
#[derive(Debug, Clone)]
pub enum WriteQueueOutcome {
    /// 已成功写入。
    Wrote { label: String },
    /// 明确失败、结果未知、过期或目标变化，已从队列移除；`reason` 用于日志。
    Dropped {
        label: String,
        state: WriteQueueState,
        reason: String,
    },
    /// 仍是连接类错误，条目保留在队首，等下一次重连或重试。
    Blocked {
        label: String,
        state: WriteQueueState,
        reason: String,
    },
}

/// 重连后按当前会话的 [`NamespaceScope`] 重新解析并校验写入目标。
///
/// 解析步骤：
/// 1. 按 `target.namespace_uri` 从本次会话的 NamespaceArray 映射中取当前索引，
///    用稳定标识符重建 NodeId；
/// 2. 若条目保存了业务点位路径，优先用 `TranslateBrowsePathsToNodeIds` 解析，
///    无法唯一命中时回退 Browse，并要求路径结果与稳定 NodeId 一致；
/// 3. 一次批量读取 `UserAccessLevel` / `DataType` / `ValueRank`，确认节点仍存在、
///    当前用户可写且待写入的 Variant 与当前类型兼容。
pub async fn resolve_replay_target(
    client: &ClientHandle,
    scope: &NamespaceScope,
    target: &WriteTarget,
    value: &ua::DataValue,
) -> Result<NodeRef> {
    let namespace_index = scope
        .index_of(&target.namespace_uri)
        .with_context(|| format!("当前 NamespaceArray 中找不到 URI {}", target.namespace_uri))?;
    let rebuilt = target.to_node_id(namespace_index)?;

    if let Some(point_path) = target
        .point_path
        .as_deref()
        .map(str::trim)
        .filter(|path| !path.is_empty())
    {
        let normalized = scope.strip_alias_prefix(point_path);
        let path_node = resolve_point_path(client, namespace_index, normalized).await?;
        ensure!(
            path_node == rebuilt,
            "点位路径 {normalized} 解析到 {path_node}，与稳定节点身份重建的 {rebuilt} 不一致"
        );
    }

    let variant = value.value().context("队列写入条目缺少写入值")?;
    validate_replay_target(client, &rebuilt, variant).await?;
    Ok(rebuilt)
}

async fn resolve_point_path(
    client: &ClientHandle,
    namespace_index: u16,
    path: &str,
) -> Result<NodeRef> {
    let segments = path.split('.').collect::<Vec<_>>();
    ensure!(
        !segments.is_empty() && segments.iter().all(|segment| !segment.is_empty()),
        "点位路径格式无效: {path}"
    );
    match translate_path(client, namespace_index, &segments).await? {
        PathResolution::Found(node_id) => Ok(node_id),
        PathResolution::NotFound(translate_reason) => {
            match browse_path(client, namespace_index, &segments).await? {
                PathResolution::Found(node_id) => Ok(node_id),
                PathResolution::NotFound(browse_reason) => anyhow::bail!(
                    "点位路径 {path} 无法唯一解析（TranslateBrowsePaths: {translate_reason}; Browse: {browse_reason}）"
                ),
            }
        }
    }
}

/// 待写入 Variant 的形态（用于与当前 DataType/ValueRank 做兼容性校验）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PreparedValueShape {
    Boolean,
    Int32,
    UInt32,
    Int64,
    Double,
    String,
    ExtensionObject,
    BooleanArray,
    Int32Array,
    DoubleArray,
    StringArray,
}

impl PreparedValueShape {
    fn of(variant: &ua::Variant) -> Result<Self> {
        if variant.is_empty() {
            bail!("队列写入值为空");
        }
        if variant.to_scalar::<ua::Boolean>().is_some() {
            return Ok(Self::Boolean);
        }
        if variant.to_scalar::<ua::Int32>().is_some() {
            return Ok(Self::Int32);
        }
        if variant.to_scalar::<ua::UInt32>().is_some() {
            return Ok(Self::UInt32);
        }
        if variant.to_scalar::<ua::Int64>().is_some() {
            return Ok(Self::Int64);
        }
        if variant.to_scalar::<ua::Double>().is_some() {
            return Ok(Self::Double);
        }
        if variant.to_scalar::<ua::String>().is_some() {
            return Ok(Self::String);
        }
        if variant.to_scalar::<ua::ExtensionObject>().is_some() {
            return Ok(Self::ExtensionObject);
        }
        if variant.to_array::<ua::Boolean>().is_some() {
            return Ok(Self::BooleanArray);
        }
        if variant.to_array::<ua::Int32>().is_some() {
            return Ok(Self::Int32Array);
        }
        if variant.to_array::<ua::Double>().is_some() {
            return Ok(Self::DoubleArray);
        }
        if variant.to_array::<ua::String>().is_some() {
            return Ok(Self::StringArray);
        }
        bail!("队列写入值类型不受支持: {variant:?}")
    }

    fn is_array(self) -> bool {
        matches!(
            self,
            Self::BooleanArray | Self::Int32Array | Self::DoubleArray | Self::StringArray
        )
    }

    fn expected_type_name(self) -> Option<&'static str> {
        match self {
            Self::Boolean | Self::BooleanArray => Some("Boolean"),
            Self::Int32 | Self::Int32Array => Some("Int32"),
            Self::UInt32 => Some("UInt32"),
            Self::Int64 => Some("Int64"),
            Self::Double | Self::DoubleArray => Some("Double"),
            Self::String | Self::StringArray => Some("String"),
            Self::ExtensionObject => None,
        }
    }

    async fn ensure_compatible(
        self,
        client: &ClientHandle,
        data_type: &ua::NodeId,
        variant: &ua::Variant,
    ) -> Result<()> {
        let Some(expected_name) = self.expected_type_name() else {
            let schema = read_struct_schema(client, data_type)
                .await?
                .with_context(|| {
                    format!("目标节点数据类型已变化：期望结构类型，当前 {data_type}")
                })?;
            let extension = variant
                .to_scalar::<ua::ExtensionObject>()
                .context("队列中的结构写入值缺失")?;
            let (type_id, _) = extension
                .encoded_content_bytestring()
                .context("队列中的结构写入值缺少二进制编码内容")?;
            ensure!(
                schema
                    .encoding_id
                    .as_ref()
                    .is_some_and(|id| id.as_ua_node_id() == type_id),
                "目标节点结构类型编码已变化（写入编码 {type_id}，当前 {:?}）",
                schema.encoding_id
            );
            return Ok(());
        };

        if data_type_name(data_type) == expected_name {
            return Ok(());
        }
        // 自定义枚举在线上按 Int32 标量写入。
        if self == Self::Int32
            && data_type.namespace_index() != 0
            && read_enum_values(client, data_type).await?.is_some()
        {
            return Ok(());
        }
        bail!(
            "目标节点数据类型已变化（写入值类型 {expected_name}，当前 {data_type} / {}）",
            data_type_name(data_type)
        )
    }
}

fn good_attribute<'a>(
    value: &'a open62541::DataValue<ua::Variant>,
    name: &str,
) -> Result<&'a ua::Variant> {
    if let Some(status) = value.status() {
        ensure!(status.is_good(), "目标节点属性 {name} 读取失败: {status:?}");
    }
    value
        .value()
        .with_context(|| format!("目标节点属性 {name} 缺失"))
}

async fn validate_replay_target(
    client: &ClientHandle,
    node_id: &NodeRef,
    variant: &ua::Variant,
) -> Result<()> {
    let shape = PreparedValueShape::of(variant)?;
    let raw_node_id = node_id.to_ua_node_id();
    let attributes = [
        (raw_node_id.clone(), ua::AttributeId::USERACCESSLEVEL),
        (raw_node_id.clone(), ua::AttributeId::DATATYPE),
        (raw_node_id.clone(), ua::AttributeId::VALUERANK),
    ];
    let mut values = client.raw().read_many_attributes(&attributes).await?;
    ensure!(
        values.len() == attributes.len(),
        "读取目标属性返回数量不一致（期望 {}，实际 {}）",
        attributes.len(),
        values.len()
    );
    let value_rank = values.pop().context("缺少 ValueRank 读取结果")?;
    let data_type = values.pop().context("缺少 DataType 读取结果")?;
    let user_access = values.pop().context("缺少 UserAccessLevel 读取结果")?;

    let access = good_attribute(&user_access, "UserAccessLevel")?
        .to_scalar::<ua::Byte>()
        .context("目标节点 UserAccessLevel 属性类型错误")?
        .value();
    ensure!(access & 0x02 != 0, "目标节点当前用户没有写权限");
    let data_type = good_attribute(&data_type, "DataType")?
        .to_scalar::<ua::NodeId>()
        .context("目标节点 DataType 属性类型错误")?
        .clone();
    let value_rank = good_attribute(&value_rank, "ValueRank")?
        .to_scalar::<ua::Int32>()
        .context("目标节点 ValueRank 属性类型错误")?
        .value();
    let expected_rank = if shape.is_array() { 1 } else { -1 };
    ensure!(
        value_rank == expected_rank,
        "目标节点 ValueRank 已变化（写入值要求 {expected_rank}，当前 {value_rank}）"
    );
    shape.ensure_compatible(client, &data_type, variant).await
}

fn block_retryable(
    queue: &mut WriteQueue,
    mut item: QueuedWrite,
    reason: String,
) -> WriteQueueOutcome {
    let label = item.label.clone();
    if !item.mark_retryable() {
        let state = item.state;
        return WriteQueueOutcome::Dropped {
            label,
            state,
            reason: format!("条目状态为 {state}，不可重试: {reason}"),
        };
    }
    queue.push_front(item);
    WriteQueueOutcome::Blocked {
        label,
        state: WriteQueueState::Retryable,
        reason,
    }
}

/// 尝试补发队首的一条写入。
///
/// - 先按本次会话的 `scope` 重新解析并校验目标；解析/校验失败时标记为不可自动发送
///   （`TargetChanged`）并返回 `Dropped`，若只是连接类错误或超时则保持队列顺序等待重试。
/// - 成功：移除并返回 `Wrote`
/// - 可重放错误：保留在队首并返回 `Blocked { state: Retryable, .. }`
/// - 拒绝/结果未知/超时/过期/目标变化：移除并返回 `Dropped`，绝不重放结果未知的写
pub async fn flush_one(
    client: &ClientHandle,
    queue: &mut WriteQueue,
    server: &ServerIdentity,
    scope: &NamespaceScope,
    timeout: Duration,
) -> Option<WriteQueueOutcome> {
    let mut item = match queue.take_sendable(server, SystemTime::now()) {
        TakeOutcome::Empty => return None,
        TakeOutcome::Dropped(outcome) => return Some(outcome),
        TakeOutcome::Send(item) => *item,
    };
    let label = item.label.clone();

    let resolved = match tokio::time::timeout(
        timeout,
        resolve_replay_target(client, scope, &item.target, item.write.value()),
    )
    .await
    {
        Ok(Ok(node_id)) => node_id,
        Ok(Err(error)) => {
            if classify_write_error(&error) == WriteFailureKind::Retryable {
                let reason = format!("重连后目标解析遇到连接错误，未发送: {error:#}");
                return Some(block_retryable(queue, item, reason));
            }
            return Some(WriteQueueOutcome::Dropped {
                label,
                state: WriteQueueState::TargetChanged,
                reason: format!("目标不可自动补发: {error:#}"),
            });
        }
        Err(_) => {
            let reason = format!("重连后目标解析超时（{}ms），未发送", timeout.as_millis());
            return Some(block_retryable(queue, item, reason));
        }
    };
    item.write.set_node_id(resolved);

    match tokio::time::timeout(timeout, write_prepared(client, &item.write)).await {
        Ok(Ok(())) => Some(WriteQueueOutcome::Wrote { label }),
        Ok(Err(error)) => {
            let reason = format!("{error:#}");
            match classify_write_error(&error) {
                WriteFailureKind::Retryable => Some(block_retryable(queue, item, reason)),
                WriteFailureKind::Rejected => Some(WriteQueueOutcome::Dropped {
                    label,
                    state: WriteQueueState::Rejected,
                    reason: format!("服务端拒绝: {reason}"),
                }),
                WriteFailureKind::Unknown => Some(WriteQueueOutcome::Dropped {
                    label,
                    state: WriteQueueState::Unknown,
                    reason: format!("结果未知，未重放: {reason}"),
                }),
            }
        }
        Err(_) => Some(WriteQueueOutcome::Dropped {
            label,
            state: WriteQueueState::Unknown,
            reason: "写入超时，结果未知，未重放".into(),
        }),
    }
}

fn required_object<'a>(map: &'a Map<String, Value>, key: &str) -> Result<&'a Map<String, Value>> {
    map.get(key)
        .and_then(Value::as_object)
        .with_context(|| format!("写入队列条目缺少对象字段 {key}"))
}

fn required_value<'a>(map: &'a Map<String, Value>, key: &str) -> Result<&'a Value> {
    map.get(key)
        .with_context(|| format!("写入队列条目缺少字段 {key}"))
}

fn required_str<'a>(map: &'a Map<String, Value>, key: &str) -> Result<&'a str> {
    map.get(key)
        .and_then(Value::as_str)
        .with_context(|| format!("写入队列条目字段 {key} 必须是字符串"))
}

fn optional_str(map: &Map<String, Value>, key: &str) -> Result<Option<String>> {
    match map.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(text)) => Ok(Some(text.clone())),
        Some(_) => bail!("写入队列条目字段 {key} 必须是字符串或 null"),
    }
}

fn required_array<'a>(map: &'a Map<String, Value>, key: &str) -> Result<&'a Vec<Value>> {
    map.get(key)
        .and_then(Value::as_array)
        .with_context(|| format!("写入队列条目字段 {key} 必须是数组"))
}

fn system_time_to_unix_ms(time: SystemTime) -> Result<u64> {
    let millis = time
        .duration_since(UNIX_EPOCH)
        .context("写入队列条目时间早于 Unix epoch")?
        .as_millis();
    u64::try_from(millis).context("写入队列条目时间超出范围")
}

fn encode_variant(variant: &ua::Variant) -> Result<Value> {
    if variant.is_empty() {
        bail!("写入值为空，无法序列化");
    }
    if let Some(value) = variant.to_scalar::<ua::Boolean>() {
        return Ok(json!({"type": "boolean", "value": value.value()}));
    }
    if let Some(value) = variant.to_scalar::<ua::Int32>() {
        return Ok(json!({"type": "int32", "value": value.value()}));
    }
    if let Some(value) = variant.to_scalar::<ua::UInt32>() {
        return Ok(json!({"type": "uint32", "value": value.value()}));
    }
    if let Some(value) = variant.to_scalar::<ua::Int64>() {
        return Ok(json!({"type": "int64", "value": value.value()}));
    }
    if let Some(value) = variant.to_scalar::<ua::Double>() {
        let number = value.value();
        ensure!(number.is_finite(), "Double 写入值不能是 NaN/Infinity");
        return Ok(json!({"type": "double", "value": number}));
    }
    if let Some(value) = variant.to_scalar::<ua::String>() {
        let text = value.as_str().context("String 写入值不是合法 UTF-8")?;
        return Ok(json!({"type": "string", "value": text}));
    }
    if let Some(value) = variant.to_scalar::<ua::ExtensionObject>() {
        let (type_id, body) = value
            .encoded_content_bytestring()
            .context("结构写入值缺少二进制编码内容")?;
        let bytes = body.as_bytes().context("结构写入值编码内容不可读")?;
        return Ok(json!({
            "type": "extension_object",
            "encoding_node_id": type_id.to_string(),
            "body_hex": encode_hex(bytes),
        }));
    }
    if let Some(values) = variant.to_array::<ua::Double>() {
        let mut items = Vec::new();
        for value in values.iter() {
            let number = value.value();
            ensure!(number.is_finite(), "Double 数组包含 NaN/Infinity");
            items.push(number);
        }
        return Ok(json!({"type": "double_array", "value": items}));
    }
    if let Some(values) = variant.to_array::<ua::Int32>() {
        let items = values.iter().map(|value| value.value()).collect::<Vec<_>>();
        return Ok(json!({"type": "int32_array", "value": items}));
    }
    if let Some(values) = variant.to_array::<ua::Boolean>() {
        let items = values.iter().map(|value| value.value()).collect::<Vec<_>>();
        return Ok(json!({"type": "boolean_array", "value": items}));
    }
    if let Some(values) = variant.to_array::<ua::String>() {
        let mut items = Vec::new();
        for value in values.iter() {
            items.push(
                value
                    .as_str()
                    .context("String 数组包含非法 UTF-8")?
                    .to_owned(),
            );
        }
        return Ok(json!({"type": "string_array", "value": items}));
    }
    bail!("写入队列暂不支持序列化此 Variant 类型: {variant:?}")
}

fn decode_variant(value: &Value) -> Result<ua::Variant> {
    let map = value.as_object().context("写入值必须是 JSON 对象")?;
    let kind = required_str(map, "type")?;
    if kind == "extension_object" {
        let type_id: ua::NodeId = required_str(map, "encoding_node_id")?
            .parse()
            .map_err(|error| anyhow::anyhow!("结构编码节点 NodeId 解析失败: {error}"))?;
        let bytes = decode_hex(required_str(map, "body_hex")?)?;
        return Ok(ua::Variant::scalar(ua::ExtensionObject::from_encoded(
            &type_id, &bytes,
        )));
    }
    let payload = required_value(map, "value")?;
    match kind {
        "boolean" => Ok(ua::Variant::scalar(ua::Boolean::new(
            payload.as_bool().context("boolean 写入值必须是布尔值")?,
        ))),
        "int32" => Ok(ua::Variant::scalar(ua::Int32::new(value_as_i32(payload)?))),
        "uint32" => {
            let number = payload
                .as_u64()
                .and_then(|number| u32::try_from(number).ok())
                .context("uint32 写入值超出范围")?;
            Ok(ua::Variant::scalar(ua::UInt32::new(number)))
        }
        "int64" => Ok(ua::Variant::scalar(ua::Int64::new(
            payload.as_i64().context("int64 写入值必须是整数")?,
        ))),
        "double" => {
            let number = payload.as_f64().context("double 写入值必须是数字")?;
            ensure!(number.is_finite(), "double 写入值不能是 NaN/Infinity");
            Ok(ua::Variant::scalar(ua::Double::new(number)))
        }
        "string" => Ok(ua::Variant::scalar(ua::String::new(
            payload.as_str().context("string 写入值必须是字符串")?,
        )?)),
        "double_array" => {
            let items = required_array(map, "value")?;
            let mut values = Vec::with_capacity(items.len());
            for item in items {
                let number = item.as_f64().context("double_array 元素必须是数字")?;
                ensure!(number.is_finite(), "double_array 包含 NaN/Infinity");
                values.push(ua::Double::new(number));
            }
            Ok(ua::Variant::array(ua::Array::from_slice(&values)))
        }
        "int32_array" => {
            let items = required_array(map, "value")?;
            let mut values = Vec::with_capacity(items.len());
            for item in items {
                values.push(ua::Int32::new(value_as_i32(item)?));
            }
            Ok(ua::Variant::array(ua::Array::from_slice(&values)))
        }
        "boolean_array" => {
            let items = required_array(map, "value")?;
            let mut values = Vec::with_capacity(items.len());
            for item in items {
                values.push(ua::Boolean::new(
                    item.as_bool().context("boolean_array 元素必须是布尔值")?,
                ));
            }
            Ok(ua::Variant::array(ua::Array::from_slice(&values)))
        }
        "string_array" => {
            let items = required_array(map, "value")?;
            let mut values = Vec::with_capacity(items.len());
            for item in items {
                values.push(ua::String::new(
                    item.as_str().context("string_array 元素必须是字符串")?,
                )?);
            }
            Ok(ua::Variant::array(ua::Array::from_slice(&values)))
        }
        other => bail!("未知写入值类型: {other}"),
    }
}

fn value_as_i32(value: &Value) -> Result<i32> {
    let number = value.as_i64().context("Int32 写入值必须是整数")?;
    i32::try_from(number).context("Int32 写入值超出范围")
}

fn encode_hex(bytes: &[u8]) -> String {
    use std::fmt::Write as _;
    let mut output = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        let _ = write!(&mut output, "{byte:02x}");
    }
    output
}

fn decode_hex(text: &str) -> Result<Vec<u8>> {
    ensure!(text.len().is_multiple_of(2), "hex 长度必须为偶数");
    let mut bytes = Vec::with_capacity(text.len() / 2);
    for chunk in text.as_bytes().chunks(2) {
        let chunk = std::str::from_utf8(chunk).context("hex 包含非法 UTF-8 字符")?;
        bytes.push(u8::from_str_radix(chunk, 16).with_context(|| format!("无效 hex: {chunk}"))?);
    }
    Ok(bytes)
}

fn parse_guid(text: &str) -> Result<ua::Guid> {
    let parts = text.split('-').collect::<Vec<_>>();
    ensure!(
        parts.len() == 5 && parts.iter().map(|part| part.len()).eq([8, 4, 4, 4, 12]),
        "GUID 格式无效: {text}"
    );
    let data1 = u32::from_str_radix(parts[0], 16).context("GUID 第 1 段无效")?;
    let data2 = u16::from_str_radix(parts[1], 16).context("GUID 第 2 段无效")?;
    let data3 = u16::from_str_radix(parts[2], 16).context("GUID 第 3 段无效")?;
    let tail = format!("{}{}", parts[3], parts[4]);
    let mut data4 = [0u8; 8];
    for (index, chunk) in tail.as_bytes().chunks(2).enumerate() {
        let chunk = std::str::from_utf8(chunk).context("GUID 尾部包含非法字符")?;
        data4[index] = u8::from_str_radix(chunk, 16).context("GUID 尾部无效")?;
    }
    Ok(ua::Guid::new(data1, data2, data3, data4))
}

#[cfg(test)]
mod tests {
    use super::*;
    use open62541::ua;

    fn server(endpoint: &str, application_uri: Option<&str>) -> ServerIdentity {
        ServerIdentity::new(endpoint, application_uri.map(str::to_owned))
            .with_server_certificate(Some(vec![0x30, 0x82, 0x01]))
    }

    fn target() -> WriteTarget {
        WriteTarget::from_node_id(
            ua::NodeId::numeric(2, 1001),
            "urn:dtsp:opcua:lab",
            Some("Process.Temperature".into()),
        )
        .unwrap()
    }

    fn item(label: &str) -> QueuedWrite {
        QueuedWrite::new(
            label,
            PreparedWrite::new(
                NodeRef::numeric(2, 1001),
                ua::DataValue::new(ua::Variant::scalar(ua::Double::new(1.0))),
            ),
            target(),
            server("opc.tcp://127.0.0.1:4840", Some("urn:server:a")),
            "连接中断",
            UNIX_EPOCH + Duration::from_millis(1_700_000_000_000),
        )
        .with_replay_policy(ReplayPolicy::Idempotent)
    }

    #[test]
    fn queue_is_bounded_and_fifo() {
        let mut queue = WriteQueue::new(2);
        assert!(queue.is_empty());
        assert_eq!(queue.capacity(), 2);

        assert!(queue.push(item("first")));
        assert!(queue.push(item("second")));
        assert!(!queue.push(item("third")));
        assert_eq!(queue.len(), 2);

        assert_eq!(queue.pop_front().unwrap().label, "first");
        assert_eq!(queue.pop_front().unwrap().label, "second");
        assert!(queue.is_empty());
    }

    #[test]
    fn clear_removes_pending_writes() {
        let mut queue = WriteQueue::new(2);
        assert!(queue.push(item("first")));
        queue.clear();
        assert!(queue.is_empty());
    }

    #[test]
    fn zero_capacity_is_clamped_to_one() {
        let mut queue = WriteQueue::new(0);
        assert_eq!(queue.capacity(), 1);
        assert!(queue.push(item("only")));
        assert!(!queue.push(item("overflow")));
    }

    #[test]
    fn server_identity_requires_endpoint_application_uri_and_certificate() {
        let a = server("opc.tcp://host-a:4840", Some("urn:server:a"));
        let a_alias = server("opc.tcp://10.0.0.2:4840", Some("urn:server:a"));
        let b = server("opc.tcp://host-a:4840", Some("urn:server:b"));
        let fallback = ServerIdentity::new("opc.tcp://host:4840", None);
        let fallback_blank = ServerIdentity::new("opc.tcp://host:4840", Some("  ".into()));

        assert!(a.matches(&a));
        assert!(!a.matches(&a_alias), "endpoint 不同不能确认是原 Server");
        assert!(
            !a.matches(&b),
            "endpoint 相同但 ApplicationUri 不同应视为不同 Server"
        );
        assert!(fallback.matches(&fallback_blank));
        assert!(!fallback.matches(&ServerIdentity::new("opc.tcp://host:4841", None)));

        let other_cert = a
            .clone()
            .with_server_certificate(Some(vec![0x30, 0x82, 0x02]));
        assert!(!a.matches(&other_cert), "服务端证书变化应视为不同 Server");
        assert!(
            !a.matches(&ServerIdentity::new(
                "opc.tcp://host-a:4840",
                Some("urn:server:a".into())
            )),
            "一侧缺少证书无法确认同一 Server"
        );
    }

    #[test]
    fn write_target_round_trips_all_node_identifier_types() {
        let cases = [
            (
                ua::NodeId::numeric(2, 1001),
                "numeric",
                "1001",
                ua::NodeId::numeric(2, 1001),
            ),
            (
                ua::NodeId::string(2, "Temperature"),
                "string",
                "Temperature",
                ua::NodeId::string(2, "Temperature"),
            ),
            (
                ua::NodeId::guid(
                    2,
                    ua::Guid::new(0x1234_5678, 0x9abc, 0xdef0, [1, 2, 3, 4, 5, 6, 7, 8]),
                ),
                "guid",
                "12345678-9abc-def0-0102-030405060708",
                ua::NodeId::guid(
                    2,
                    ua::Guid::new(0x1234_5678, 0x9abc, 0xdef0, [1, 2, 3, 4, 5, 6, 7, 8]),
                ),
            ),
            (
                ua::NodeId::byte_string(2, &[0x0a, 0xff]),
                "byte_string",
                "0aff",
                ua::NodeId::byte_string(2, &[0x0a, 0xff]),
            ),
        ];
        for (node_id, expected_type, expected_identifier, expected_node) in cases {
            let target =
                WriteTarget::from_node_id(&node_id, "urn:dtsp:opcua:lab", Some("P.x".into()))
                    .unwrap();
            assert_eq!(target.identifier_type.as_str(), expected_type);
            assert_eq!(target.identifier, expected_identifier);
            assert_eq!(target.namespace_uri, "urn:dtsp:opcua:lab");
            assert_eq!(target.point_path.as_deref(), Some("P.x"));
            assert_eq!(target.to_node_id(2).unwrap(), expected_node);
        }
    }

    #[test]
    fn queued_write_json_round_trip_preserves_identity_and_values() {
        let node_id = ua::NodeId::string(3, "Temperature");
        let target = WriteTarget::from_node_id(
            &node_id,
            "urn:dtsp:opcua:lab",
            Some("Process.Temperature".into()),
        )
        .unwrap();
        let variants = [
            ua::Variant::scalar(ua::Boolean::new(true)),
            ua::Variant::scalar(ua::Int32::new(-7)),
            ua::Variant::scalar(ua::UInt32::new(42)),
            ua::Variant::scalar(ua::Int64::new(9_007_199_254_740_993)),
            ua::Variant::scalar(ua::Double::new(42.5)),
            ua::Variant::scalar(ua::String::new("hello").unwrap()),
            ua::Variant::array(ua::Array::from_slice(&[
                ua::Double::new(1.0),
                ua::Double::new(2.5),
            ])),
            ua::Variant::array(ua::Array::from_slice(&[
                ua::Int32::new(3),
                ua::Int32::new(-4),
            ])),
            ua::Variant::array(ua::Array::from_slice(&[
                ua::Boolean::new(true),
                ua::Boolean::new(false),
            ])),
            ua::Variant::array(ua::Array::from_slice(&[
                ua::String::new("a").unwrap(),
                ua::String::new("b").unwrap(),
            ])),
            ua::Variant::scalar(ua::ExtensionObject::from_encoded(
                &ua::NodeId::numeric(2, 5001),
                &[1, 2, 3, 4],
            )),
        ];
        for variant in variants {
            let original = QueuedWrite::new(
                "Process.Temperature = 42",
                PreparedWrite::new(NodeRef::from(node_id.clone()), ua::DataValue::new(variant)),
                target.clone(),
                server("opc.tcp://127.0.0.1:4840", Some("urn:server:a")),
                "BadServerNotConnected",
                UNIX_EPOCH + Duration::from_millis(1_700_000_000_123),
            )
            .with_replay_policy(ReplayPolicy::Idempotent);
            let json = original.to_json().unwrap();
            assert!(json.contains("\"server_certificate\":\"308201\""));
            let restored = QueuedWrite::from_json(&json).unwrap();
            assert_eq!(restored.label, original.label);
            assert_eq!(restored.server, original.server);
            assert_eq!(restored.target, original.target);
            assert_eq!(restored.reason, original.reason);
            assert_eq!(restored.created_at, original.created_at);
            assert_eq!(restored.state, original.state);
            assert_eq!(restored.replay_policy, original.replay_policy);
            assert_eq!(restored.write.node_id(), original.write.node_id());
            let original_value = encode_variant(original.write.value().value().unwrap()).unwrap();
            let restored_value = encode_variant(restored.write.value().value().unwrap()).unwrap();
            assert_eq!(restored_value, original_value);
        }
    }

    #[test]
    fn unknown_state_survives_json_and_is_never_marked_retryable() {
        let original = item("unknown").with_state(WriteQueueState::Unknown);
        let restored = QueuedWrite::from_json(&original.to_json().unwrap()).unwrap();
        assert_eq!(restored.state, WriteQueueState::Unknown);
        assert!(!restored.is_replayable());
    }

    #[test]
    fn terminal_states_are_never_replayed_or_marked_retryable() {
        let now = UNIX_EPOCH + Duration::from_secs(10_000);
        let current = server("opc.tcp://127.0.0.1:4840", Some("urn:server:a"));
        for state in [
            WriteQueueState::Rejected,
            WriteQueueState::Unknown,
            WriteQueueState::Expired,
            WriteQueueState::TargetChanged,
            WriteQueueState::NonIdempotent,
        ] {
            let mut entry = item("terminal").with_state(state);
            assert!(!entry.mark_retryable(), "{state} 不应能被标为可重试");
            assert_eq!(entry.state, state);
            assert!(!entry.is_replayable());

            let mut queue = WriteQueue::new(4);
            assert!(queue.push(entry));
            match queue.take_sendable(&current, now) {
                TakeOutcome::Dropped(WriteQueueOutcome::Dropped { state: dropped, .. }) => {
                    assert_eq!(dropped, state)
                }
                other => panic!("终态条目应被直接丢弃，实际: {other:?}"),
            }
            assert!(queue.is_empty());
        }

        let mut pending = item("pending");
        assert!(pending.mark_retryable());
        assert_eq!(pending.state, WriteQueueState::Retryable);
    }

    #[test]
    fn foreign_server_entries_are_dropped_without_sending() {
        let now = UNIX_EPOCH + Duration::from_millis(1_000);
        let mut queue = WriteQueue::new(4);
        for label in ["foreign-1", "foreign-2"] {
            let mut entry = item(label);
            entry.created_at = now;
            assert!(queue.push(entry));
        }

        let other = server("opc.tcp://127.0.0.1:4841", Some("urn:server:b"));
        for expected in ["foreign-1", "foreign-2"] {
            match queue.take_sendable(&other, now) {
                TakeOutcome::Dropped(WriteQueueOutcome::Dropped {
                    label,
                    state: WriteQueueState::TargetChanged,
                    ..
                }) => assert_eq!(label, expected),
                outcome => panic!("不同 Server 的条目应以 TargetChanged 丢弃，实际: {outcome:?}"),
            }
        }
        assert!(queue.is_empty());

        let mut alias_entry = item("same-app-uri-alias");
        alias_entry.created_at = now;
        assert!(queue.push(alias_entry));
        let alias = server("opc.tcp://10.0.0.2:4840", Some("urn:server:a"));
        assert!(
            matches!(
                queue.take_sendable(&alias, now),
                TakeOutcome::Dropped(WriteQueueOutcome::Dropped {
                    state: WriteQueueState::TargetChanged,
                    ..
                })
            ),
            "endpoint 不同的同 ApplicationUri 条目也不能自动恢复"
        );

        let mut same_entry = item("same-server");
        same_entry.created_at = now;
        assert!(queue.push(same_entry));
        let same = server("opc.tcp://127.0.0.1:4840", Some("urn:server:a"));
        match queue.take_sendable(&same, now) {
            TakeOutcome::Send(entry) => assert_eq!(entry.label, "same-server"),
            outcome => panic!("同一 Server 的条目应可发送，实际: {outcome:?}"),
        }
    }

    #[test]
    fn expired_entries_are_dropped_before_send() {
        let now = UNIX_EPOCH + Duration::from_secs(1_000);
        let current = server("opc.tcp://127.0.0.1:4840", Some("urn:server:a"));
        let mut queue = WriteQueue::with_max_age(4, Duration::from_secs(30));

        let mut old = item("old");
        old.created_at = now - Duration::from_secs(31);
        let mut fresh = item("fresh");
        fresh.created_at = now - Duration::from_secs(29);
        assert!(queue.push(old));
        assert!(queue.push(fresh));

        match queue.take_sendable(&current, now) {
            TakeOutcome::Dropped(WriteQueueOutcome::Dropped {
                label,
                state: WriteQueueState::Expired,
                ..
            }) => assert_eq!(label, "old"),
            outcome => panic!("过期条目应以 Expired 丢弃，实际: {outcome:?}"),
        }
        assert_eq!(queue.len(), 1);
        match queue.take_sendable(&current, now) {
            TakeOutcome::Send(entry) => assert_eq!(entry.label, "fresh"),
            outcome => panic!("未过期条目应可发送，实际: {outcome:?}"),
        }
    }

    #[test]
    fn default_policy_is_non_idempotent_and_never_replayed() {
        let now = UNIX_EPOCH + Duration::from_secs(1_000);
        let current = server("opc.tcp://127.0.0.1:4840", Some("urn:server:a"));
        let mut entry = QueuedWrite::new(
            "struct field write",
            PreparedWrite::new(
                NodeRef::numeric(2, 1001),
                ua::DataValue::new(ua::Variant::scalar(ua::Double::new(1.0))),
            ),
            target(),
            current.clone(),
            "连接中断",
            now,
        );
        assert_eq!(entry.replay_policy, ReplayPolicy::NonIdempotent);
        assert!(!entry.replay_policy.allows_replay());
        entry.created_at = now;
        let mut queue = WriteQueue::new(4);
        assert!(queue.push(entry));

        match queue.take_sendable(&current, now) {
            TakeOutcome::Dropped(WriteQueueOutcome::Dropped { state, reason, .. }) => {
                assert_eq!(state, WriteQueueState::NonIdempotent);
                assert!(
                    reason.contains("非幂等") || reason.contains("默认不自动重放"),
                    "{reason}"
                );
            }
            outcome => panic!("非幂等条目不得自动重放，实际: {outcome:?}"),
        }
        assert!(queue.is_empty());
    }

    #[test]
    fn old_json_without_replay_policy_defaults_to_non_idempotent() {
        let original = item("legacy").with_replay_policy(ReplayPolicy::Idempotent);
        let mut value: Value = serde_json::from_str(&original.to_json().unwrap()).unwrap();
        value.as_object_mut().unwrap().remove("replay_policy");
        let restored = QueuedWrite::from_json(&value.to_string()).unwrap();
        assert_eq!(restored.replay_policy, ReplayPolicy::NonIdempotent);
        assert!(!restored.replay_policy.allows_replay());
    }
}
