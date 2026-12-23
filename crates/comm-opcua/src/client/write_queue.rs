//! 断线重连写入队列（迁移版简化实现）。
//!
//! 保留 TUI 依赖的稳定身份（ServerIdentity / WriteTarget）、幂等策略与单条补发语义：
//! 连接类错误且声明为幂等的已预检写入入队，重连后按当前 NamespaceScope 重建 NodeId 补发；
//! 非幂等、结果未知、被拒绝、过期或目标 Server 变化都会丢弃。
//! 与旧版相比不再提供 JSON 持久化/跨进程恢复（异步迁移阶段明确收缩能力）。

use std::collections::VecDeque;
use std::fmt;
use std::str::FromStr;
use std::time::{Duration, SystemTime};

use anyhow::{Context, Result, bail};
use opcua::types::{ByteString, DataValue, Guid, Identifier};
use serde_json::Value;

use crate::client::handle::ClientHandle;
use crate::client::namespace::NamespaceScope;
use crate::client::node_ref::NodeRef;
use crate::client::write::{PreparedWrite, WriteFailureKind, classify_write_error, write_prepared};
use crate::node_mapping::identifier_of;

pub const DEFAULT_WRITE_QUEUE_CAPACITY: usize = 256;
pub const DEFAULT_WRITE_QUEUE_MAX_AGE: Duration = Duration::from_secs(300);

/// 服务端稳定身份：用于判断重连后是否仍为同一 Server。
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

    #[must_use]
    pub fn with_server_certificate(mut self, certificate: Option<Vec<u8>>) -> Self {
        self.server_certificate = certificate.filter(|bytes| !bytes.is_empty());
        self
    }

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
}

/// 写入目标的稳定身份：namespace URI + 标识符类型/值；配置点位额外保留业务点位路径。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WriteTarget {
    pub namespace_uri: String,
    pub identifier_type: NodeIdentifierType,
    pub identifier: String,
    pub point_path: Option<String>,
}

impl WriteTarget {
    pub fn from_node_id(
        node_id: impl Into<NodeRef>,
        namespace_uri: impl Into<String>,
        point_path: Option<String>,
    ) -> Result<Self> {
        let node_id = node_id.into();
        let namespace_uri = namespace_uri.into();
        anyhow::ensure!(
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
            NodeIdentifierType::Guid => {
                let guid = Guid::from_str(&self.identifier)
                    .map_err(|error| anyhow::anyhow!("Guid NodeId 解析失败: {error:?}"))?;
                Ok(NodeRef::from(opcua::types::NodeId::new(
                    namespace_index,
                    Identifier::Guid(guid),
                )))
            }
            NodeIdentifierType::ByteString => {
                let bytes = decode_hex(&self.identifier).context("ByteString NodeId 解析失败")?;
                Ok(NodeRef::from(opcua::types::NodeId::new(
                    namespace_index,
                    Identifier::ByteString(ByteString::from(bytes)),
                )))
            }
        }
    }
}

fn decode_hex(text: &str) -> Result<Vec<u8>> {
    let text = text.trim_start_matches("0x");
    anyhow::ensure!(text.len() % 2 == 0, "十六进制长度必须为偶数");
    let mut bytes = Vec::with_capacity(text.len() / 2);
    for chunk in text.as_bytes().chunks(2) {
        let pair = std::str::from_utf8(chunk)?;
        bytes.push(u8::from_str_radix(pair, 16)?);
    }
    Ok(bytes)
}

/// 写入重放安全策略：默认非幂等。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ReplayPolicy {
    #[default]
    NonIdempotent,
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
}

impl fmt::Display for ReplayPolicy {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// 队列条目状态语义。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WriteQueueState {
    Pending,
    Retryable,
    Rejected,
    Unknown,
    Expired,
    TargetChanged,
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
        }
    }

    #[must_use]
    pub fn is_replayable(self) -> bool {
        matches!(self, Self::Pending | Self::Retryable)
    }
}

impl fmt::Display for WriteQueueState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// 一条待重连补发的写入。
#[derive(Debug, Clone)]
pub struct QueuedWrite {
    pub label: String,
    pub target: WriteTarget,
    pub server: ServerIdentity,
    pub reason: String,
    pub created_at: SystemTime,
    pub state: WriteQueueState,
    pub replay_policy: ReplayPolicy,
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

    #[must_use]
    pub fn with_replay_policy(mut self, replay_policy: ReplayPolicy) -> Self {
        self.replay_policy = replay_policy;
        self
    }

    #[must_use]
    pub fn is_replayable(&self) -> bool {
        self.state.is_replayable()
    }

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
}

/// 重连补发队列（容量受限，满时拒绝入队）。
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

    pub fn clear(&mut self) {
        self.items.clear();
    }

    #[must_use]
    pub fn front(&self) -> Option<&QueuedWrite> {
        self.items.front()
    }
}

/// 单次补发的结果。
#[derive(Debug, Clone)]
pub enum WriteQueueOutcome {
    Wrote {
        label: String,
    },
    Dropped {
        label: String,
        state: WriteQueueState,
        reason: String,
    },
    Blocked {
        label: String,
        state: WriteQueueState,
        reason: String,
    },
}

fn drop_front(
    queue: &mut WriteQueue,
    state: WriteQueueState,
    reason: impl Into<String>,
) -> Option<WriteQueueOutcome> {
    let item = queue.items.pop_front()?;
    Some(WriteQueueOutcome::Dropped {
        label: item.label,
        state,
        reason: reason.into(),
    })
}

/// 尝试补发队首待写项；最多补一条。
pub async fn flush_one(
    client: &ClientHandle,
    queue: &mut WriteQueue,
    server: &ServerIdentity,
    scope: &NamespaceScope,
    timeout: Duration,
) -> Option<WriteQueueOutcome> {
    let Some(front) = queue.items.front() else {
        return None;
    };
    let now = SystemTime::now();
    if front.is_expired(now, queue.max_age) {
        return drop_front(queue, WriteQueueState::Expired, "写入条目已过期");
    }
    if !front.server.matches(server) {
        return drop_front(
            queue,
            WriteQueueState::TargetChanged,
            "重连后的 Server 身份与入队时不一致",
        );
    }
    if !front.is_replayable() {
        return drop_front(queue, WriteQueueState::Rejected, "条目状态不可重放");
    }
    if !front.replay_policy.allows_replay() {
        return drop_front(queue, WriteQueueState::Rejected, "非幂等写入不自动重放");
    }
    let Some(namespace_index) = scope.index_of(&front.target.namespace_uri) else {
        return drop_front(
            queue,
            WriteQueueState::TargetChanged,
            format!(
                "当前 NamespaceArray 中找不到 URI {}",
                front.target.namespace_uri
            ),
        );
    };
    let node_id = match front.target.to_node_id(namespace_index) {
        Ok(node_id) => node_id,
        Err(error) => {
            return drop_front(
                queue,
                WriteQueueState::TargetChanged,
                format!("重建写入目标失败: {error:#}"),
            );
        }
    };
    let mut item = queue.items.pop_front()?;
    item.write.set_node_id(node_id.clone());
    match tokio::time::timeout(timeout, write_prepared(client, &item.write)).await {
        Ok(Ok(())) => Some(WriteQueueOutcome::Wrote { label: item.label }),
        Ok(Err(error)) => match classify_write_error(&error) {
            WriteFailureKind::Retryable => {
                let state = if item.mark_retryable() {
                    item.state
                } else {
                    item.state
                };
                let label = item.label.clone();
                let reason = format!("{error:#}");
                queue.items.push_front(item);
                Some(WriteQueueOutcome::Blocked {
                    label,
                    state,
                    reason,
                })
            }
            WriteFailureKind::Unknown => Some(WriteQueueOutcome::Dropped {
                label: item.label,
                state: WriteQueueState::Unknown,
                reason: format!("写入结果未知: {error:#}"),
            }),
            WriteFailureKind::Rejected => Some(WriteQueueOutcome::Dropped {
                label: item.label,
                state: WriteQueueState::Rejected,
                reason: format!("写入被拒绝: {error:#}"),
            }),
        },
        Err(_) => Some(WriteQueueOutcome::Dropped {
            label: item.label,
            state: WriteQueueState::Unknown,
            reason: format!("写入超时（{:?}），结果未知", timeout),
        }),
    }
}

// 保留旧代码使用的 JSON 类型引用，避免调用方直接依赖 serde_json。
const _: Option<Value> = None;
const _: Option<DataValue> = None;
