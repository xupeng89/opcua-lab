//! 断线重连写入队列。
//!
//! 保留稳定身份（ServerIdentity / WriteTarget）、幂等策略与单条补发语义：
//! 连接类错误且声明为幂等的已预检写入入队，重连后按当前 NamespaceScope 重建 NodeId，
//! 核对业务点位路径并重新读取 UserAccessLevel / DataType / ValueRank 后才补发；
//! 非幂等、结果未知、被拒绝、过期或目标 Server/节点变化都会丢弃。
//! 条目与队列快照支持 JSON 序列化与原子落盘，Client TUI 借此在进程重启后恢复队列。

use std::collections::VecDeque;
use std::fmt;
use std::fs;
use std::path::Path;
use std::str::FromStr;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, bail, ensure};
use opcua::types::{
    Array, ByteString, Guid, Identifier, Variant, VariantScalarTypeId, custom::DynamicStructure,
};
use serde_json::{Map, Value, json};

use crate::client::attributes::{
    EnumValue, StructFieldKind, StructFieldMeta, StructSchema, read_data_type, read_enum_values,
    read_user_access_level, read_value_rank,
};
use crate::client::browse::resolve_path_scoped;
use crate::client::handle::ClientHandle;
use crate::client::namespace::NamespaceScope;
use crate::client::node_ref::NodeRef;
use crate::client::write::{PreparedWrite, WriteFailureKind, classify_write_error, write_prepared};
use crate::node_mapping::identifier_of;
use crate::structure::{CompiledStruct, dynamic_structure_to_json_value};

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
    anyhow::ensure!(text.len().is_multiple_of(2), "十六进制长度必须为偶数");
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
    fn parse(text: &str) -> Result<Self> {
        match text {
            "non_idempotent" => Ok(Self::NonIdempotent),
            "idempotent" => Ok(Self::Idempotent),
            other => bail!("未知写入重放策略: {other}"),
        }
    }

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
    fn parse(text: &str) -> Result<Self> {
        match text {
            "pending" => Ok(Self::Pending),
            "retryable" => Ok(Self::Retryable),
            "rejected" => Ok(Self::Rejected),
            "unknown" => Ok(Self::Unknown),
            "expired" => Ok(Self::Expired),
            "target_changed" => Ok(Self::TargetChanged),
            other => bail!("未知写入队列状态: {other}"),
        }
    }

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
        let variant = self.write.variant().context("写入队列条目缺少写入值")?;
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
            "value": encode_variant(variant, self.write.structure_schema())?,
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

        let cached_node_id: NodeRef = required_str(object, "cached_node_id")?
            .parse::<opcua::types::NodeId>()
            .map(NodeRef::from)
            .map_err(|error| anyhow::anyhow!("cached_node_id 解析失败: {error}"))?;
        let created_at_ms = object
            .get("created_at_unix_ms")
            .and_then(Value::as_u64)
            .context("写入队列条目缺少整数 created_at_unix_ms")?;
        let created_at = UNIX_EPOCH
            .checked_add(Duration::from_millis(created_at_ms))
            .context("created_at_unix_ms 超出范围")?;

        let (variant, structure) = decode_variant(required_value(object, "value")?)?;
        let write = match structure {
            Some(schema) => PreparedWrite::new_with_structure(cached_node_id, variant, schema),
            None => PreparedWrite::new(cached_node_id, variant),
        };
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
            write,
        })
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

    /// 将整个队列序列化为 JSON 快照（稳定身份模型，不含会话状态）。
    pub fn to_json(&self) -> Result<String> {
        let mut items = Vec::with_capacity(self.items.len());
        for item in &self.items {
            items.push(item.to_json_value()?);
        }
        serde_json::to_string(&json!({
            "version": 1,
            "items": items,
        }))
        .context("写入队列序列化失败")
    }

    /// 从 JSON 快照恢复队列；条目数量超过容量或版本不支持时返回错误。
    pub fn from_json(json: &str) -> Result<Self> {
        let value: Value = serde_json::from_str(json).context("写入队列 JSON 解析失败")?;
        let object = value.as_object().context("写入队列必须是 JSON 对象")?;
        let version = object
            .get("version")
            .and_then(Value::as_u64)
            .context("写入队列缺少整数 version")?;
        ensure!(version == 1, "不支持的写入队列版本: {version}");
        let items = object
            .get("items")
            .and_then(Value::as_array)
            .context("写入队列缺少 items 数组")?;
        let mut queue = Self::default();
        ensure!(
            items.len() <= queue.capacity(),
            "写入队列条目数 {} 超过容量 {}",
            items.len(),
            queue.capacity()
        );
        for item in items {
            queue.items.push_back(QueuedWrite::from_json_value(item)?);
        }
        Ok(queue)
    }

    /// 原子写入队列文件（先写临时文件再重命名）；仅持久化稳定身份与写入值。
    pub fn save_to_path(&self, path: &Path) -> Result<()> {
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            fs::create_dir_all(parent)
                .with_context(|| format!("创建写入队列目录失败: {}", parent.display()))?;
        }
        let json = self.to_json()?;
        let mut tmp = path.as_os_str().to_os_string();
        tmp.push(".tmp");
        let tmp_path = Path::new(&tmp);
        fs::write(tmp_path, json)
            .with_context(|| format!("写入队列临时文件写入失败: {}", tmp_path.display()))?;
        if let Err(error) = fs::rename(tmp_path, path) {
            let _ = fs::remove_file(tmp_path);
            return Err(error).with_context(|| format!("写入队列文件替换失败: {}", path.display()));
        }
        Ok(())
    }

    /// 从磁盘恢复队列；文件不存在时返回空队列。
    pub fn load_from_path(path: &Path) -> Result<Self> {
        match fs::read_to_string(path) {
            Ok(json) => Self::from_json(&json)
                .with_context(|| format!("写入队列文件解析失败: {}", path.display())),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(Self::default()),
            Err(error) => {
                Err(error).with_context(|| format!("写入队列文件读取失败: {}", path.display()))
            }
        }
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

/// 待写入 Variant 的形态（用于与当前 DataType/ValueRank 做兼容性校验）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ValueShape {
    Boolean,
    Int32,
    UInt32,
    Int64,
    Double,
    String,
    BooleanArray,
    Int32Array,
    DoubleArray,
    StringArray,
    Structure,
}

impl ValueShape {
    fn of(variant: &Variant, structure: Option<&StructSchema>) -> Result<Self> {
        match variant {
            Variant::Boolean(_) => Ok(Self::Boolean),
            Variant::Int32(_) => Ok(Self::Int32),
            Variant::UInt32(_) => Ok(Self::UInt32),
            Variant::Int64(_) => Ok(Self::Int64),
            Variant::Double(_) => Ok(Self::Double),
            Variant::String(_) => Ok(Self::String),
            Variant::ExtensionObject(_) => {
                ensure!(
                    structure.is_some(),
                    "结构 ExtensionObject 写入缺少结构 schema"
                );
                Ok(Self::Structure)
            }
            Variant::Array(array) if array.dimensions.is_none() => match array.value_type {
                VariantScalarTypeId::Boolean => Ok(Self::BooleanArray),
                VariantScalarTypeId::Int32 => Ok(Self::Int32Array),
                VariantScalarTypeId::Double => Ok(Self::DoubleArray),
                VariantScalarTypeId::String => Ok(Self::StringArray),
                other => bail!("队列写入值数组类型不受支持: {other:?}"),
            },
            other => bail!("队列写入值类型不受支持: {other:?}"),
        }
    }

    fn is_array(self) -> bool {
        matches!(
            self,
            Self::BooleanArray | Self::Int32Array | Self::DoubleArray | Self::StringArray
        )
    }

    fn expected_type_name(self) -> &'static str {
        match self {
            Self::Boolean | Self::BooleanArray => "Boolean",
            Self::Int32 | Self::Int32Array => "Int32",
            Self::UInt32 => "UInt32",
            Self::Int64 => "Int64",
            Self::Double | Self::DoubleArray => "Double",
            Self::String | Self::StringArray => "String",
            Self::Structure => "Structure",
        }
    }
}

/// 重连后按当前会话的 [`NamespaceScope`] 重新解析并校验写入目标。
///
/// 1. 按 `target.namespace_uri` 取当前索引并重建稳定 NodeId；
/// 2. 条目带业务点位路径时按路径逐段 Browse 核对，要求与稳定 NodeId 指向同一节点；
/// 3. 读取 `UserAccessLevel` / `DataType` / `ValueRank`，确认当前用户可写、
///    写入值形态与节点类型及维度一致。
pub async fn resolve_replay_target(
    client: &ClientHandle,
    scope: &NamespaceScope,
    target: &WriteTarget,
    variant: &Variant,
) -> Result<NodeRef> {
    resolve_replay_target_with_schema(client, scope, target, variant, None).await
}

async fn resolve_replay_target_with_schema(
    client: &ClientHandle,
    scope: &NamespaceScope,
    target: &WriteTarget,
    variant: &Variant,
    structure: Option<&StructSchema>,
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
        let resolved = resolve_path_scoped(client, NodeRef::ns0(85), scope, normalized).await?;
        match resolved {
            Some(node) if node == rebuilt => {}
            Some(node) => {
                bail!("点位路径 {normalized} 解析到 {node}，与稳定节点身份重建的 {rebuilt} 不一致")
            }
            None => bail!("点位路径 {normalized} 无法解析（目标可能已删除或重命名）"),
        }
    }

    validate_replay_target(client, &rebuilt, variant, structure).await?;
    Ok(rebuilt)
}

async fn validate_replay_target(
    client: &ClientHandle,
    node_id: &NodeRef,
    variant: &Variant,
    structure: Option<&StructSchema>,
) -> Result<()> {
    let shape = ValueShape::of(variant, structure)?;
    let access = read_user_access_level(client, node_id.clone())
        .await
        .context("读取目标节点 UserAccessLevel 失败")?;
    ensure!(access & 0x02 != 0, "目标节点当前用户没有写权限");
    let value_rank = read_value_rank(client, node_id.clone())
        .await
        .context("读取目标节点 ValueRank 失败")?;
    let expected_rank = if shape.is_array() { 1 } else { -1 };
    ensure!(
        value_rank == expected_rank,
        "目标节点 ValueRank 已变化（写入值要求 {expected_rank}，当前 {value_rank}）"
    );
    let data_type_node = read_data_type(client, node_id.clone())
        .await
        .context("读取目标节点 DataType 失败")?;
    let expected_name = shape.expected_type_name();
    if data_type_node.data_type_name() == expected_name {
        return Ok(());
    }
    // 自定义枚举在线上按 Int32 标量写入。
    if shape == ValueShape::Int32
        && !data_type_node.is_standard()
        && read_enum_values(client, &data_type_node)
            .await
            .ok()
            .flatten()
            .is_some()
    {
        return Ok(());
    }
    if shape == ValueShape::Structure {
        let schema = structure.context("结构写入缺少结构 schema")?;
        let expected = schema
            .type_id
            .as_ref()
            .context("结构 schema 缺少 DataType NodeId")?;
        ensure!(
            &data_type_node == expected,
            "目标节点数据类型已变化（写入结构类型 {expected}，当前 {data_type_node}）"
        );
        return Ok(());
    }
    bail!(
        "目标节点数据类型已变化（写入值类型 {expected_name}，当前 {} / {}）",
        data_type_node,
        data_type_node.data_type_name()
    )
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
    queue.items.push_front(item);
    WriteQueueOutcome::Blocked {
        label,
        state: WriteQueueState::Retryable,
        reason,
    }
}

/// 尝试补发队首待写项；最多补一条。
///
/// 先按本次会话的 `scope` 重新解析并校验目标；连接类错误或超时保留队首等待重试，
/// 目标变化/权限不足/类型变化等标记 `TargetChanged` 丢弃，绝不误写其他节点。
pub async fn flush_one(
    client: &ClientHandle,
    queue: &mut WriteQueue,
    server: &ServerIdentity,
    scope: &NamespaceScope,
    timeout: Duration,
) -> Option<WriteQueueOutcome> {
    let front = queue.items.front()?;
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
    if let Err(error) = front.target.to_node_id(namespace_index) {
        return drop_front(
            queue,
            WriteQueueState::TargetChanged,
            format!("重建写入目标失败: {error:#}"),
        );
    }
    let Some(variant) = front.write.variant().cloned() else {
        return drop_front(
            queue,
            WriteQueueState::TargetChanged,
            "队列写入条目缺少写入值",
        );
    };
    let structure = front.write.structure_schema().cloned();
    let resolved = match tokio::time::timeout(
        timeout,
        resolve_replay_target_with_schema(
            client,
            scope,
            &front.target,
            &variant,
            structure.as_ref(),
        ),
    )
    .await
    {
        Ok(Ok(node_id)) => node_id,
        Ok(Err(error)) if classify_write_error(&error) == WriteFailureKind::Retryable => {
            let item = queue.items.pop_front()?;
            return Some(block_retryable(
                queue,
                item,
                format!("重连后目标解析遇到连接错误，未发送: {error:#}"),
            ));
        }
        Ok(Err(error)) => {
            return drop_front(
                queue,
                WriteQueueState::TargetChanged,
                format!("目标不可自动补发: {error:#}"),
            );
        }
        Err(_) => {
            let item = queue.items.pop_front()?;
            return Some(block_retryable(
                queue,
                item,
                format!("重连后目标解析超时（{}ms），未发送", timeout.as_millis()),
            ));
        }
    };
    let mut item = queue.items.pop_front()?;
    item.write.set_node_id(resolved);
    match tokio::time::timeout(timeout, write_prepared(client, &item.write)).await {
        Ok(Ok(())) => Some(WriteQueueOutcome::Wrote { label: item.label }),
        Ok(Err(error)) => match classify_write_error(&error) {
            WriteFailureKind::Retryable => {
                let reason = format!("{error:#}");
                Some(block_retryable(queue, item, reason))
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

fn required_object<'a>(map: &'a Map<String, Value>, key: &str) -> Result<&'a Map<String, Value>> {
    map.get(key)
        .and_then(Value::as_object)
        .with_context(|| format!("缺少对象字段 {key}"))
}

fn required_value<'a>(map: &'a Map<String, Value>, key: &str) -> Result<&'a Value> {
    map.get(key).with_context(|| format!("缺少字段 {key}"))
}

fn required_str<'a>(map: &'a Map<String, Value>, key: &str) -> Result<&'a str> {
    map.get(key)
        .and_then(Value::as_str)
        .with_context(|| format!("缺少字符串字段 {key}"))
}

fn optional_str(map: &Map<String, Value>, key: &str) -> Result<Option<String>> {
    match map.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(text)) => Ok(Some(text.clone())),
        Some(_) => bail!("字段 {key} 必须是字符串或 null"),
    }
}

fn required_array<'a>(map: &'a Map<String, Value>, key: &str) -> Result<&'a Vec<Value>> {
    map.get(key)
        .and_then(Value::as_array)
        .with_context(|| format!("字段 {key} 必须是数组"))
}

fn system_time_to_unix_ms(time: SystemTime) -> Result<u64> {
    let millis = time
        .duration_since(UNIX_EPOCH)
        .context("写入队列条目时间早于 Unix epoch")?
        .as_millis();
    u64::try_from(millis).context("写入队列条目时间超出范围")
}

fn encode_struct_schema(schema: &StructSchema) -> Result<Value> {
    let fields = schema
        .fields
        .iter()
        .map(|field| -> Result<Value> {
            let kind = match field.kind {
                StructFieldKind::Boolean => "boolean",
                StructFieldKind::Int32 => "int32",
                StructFieldKind::Int64 => "int64",
                StructFieldKind::Double => "double",
                StructFieldKind::String => "string",
                StructFieldKind::DoubleArray => "double_array",
                StructFieldKind::Int32Array => "int32_array",
                StructFieldKind::Enum => "enum",
                StructFieldKind::Structure => "structure",
                StructFieldKind::StructureArray => "structure_array",
            };
            let enum_values = field
                .enum_values
                .iter()
                .map(|entry| json!({"value": entry.value, "label": &entry.label}))
                .collect::<Vec<_>>();
            let structure = field
                .structure
                .as_deref()
                .map(encode_struct_schema)
                .transpose()?;
            Ok(json!({
                "name": &field.name,
                "kind": kind,
                "enum_values": enum_values,
                "type_id": field.type_id.as_ref().map(ToString::to_string),
                "structure": structure,
                "optional": field.optional,
            }))
        })
        .collect::<Result<Vec<_>>>()?;
    Ok(json!({
        "type_id": schema.type_id.as_ref().map(ToString::to_string),
        "encoding_id": schema.encoding_id.as_ref().map(ToString::to_string),
        "fields": fields,
    }))
}

fn decode_node_ref(value: &Value, label: &str) -> Result<NodeRef> {
    value
        .as_str()
        .with_context(|| format!("{label} 必须是 NodeId 字符串"))?
        .parse::<opcua::types::NodeId>()
        .map(NodeRef::from)
        .map_err(|error| anyhow::anyhow!("{label} 解析失败: {error}"))
}

fn decode_struct_schema(value: &Value) -> Result<StructSchema> {
    let object = value.as_object().context("结构 schema 必须是 JSON 对象")?;
    let type_id = match object.get("type_id") {
        None | Some(Value::Null) => None,
        Some(value) => Some(decode_node_ref(value, "schema.type_id")?),
    };
    let encoding_id = match object.get("encoding_id") {
        None | Some(Value::Null) => None,
        Some(value) => Some(decode_node_ref(value, "schema.encoding_id")?),
    };
    let raw_fields = required_array(object, "fields")?;
    let mut fields = Vec::with_capacity(raw_fields.len());
    for raw_field in raw_fields {
        let field = raw_field.as_object().context("结构字段必须是 JSON 对象")?;
        let kind = match required_str(field, "kind")? {
            "boolean" => StructFieldKind::Boolean,
            "int32" => StructFieldKind::Int32,
            "int64" => StructFieldKind::Int64,
            "double" => StructFieldKind::Double,
            "string" => StructFieldKind::String,
            "double_array" => StructFieldKind::DoubleArray,
            "int32_array" => StructFieldKind::Int32Array,
            "enum" => StructFieldKind::Enum,
            "structure" => StructFieldKind::Structure,
            "structure_array" => StructFieldKind::StructureArray,
            other => bail!("未知结构字段类型: {other}"),
        };
        let structure = match field.get("structure") {
            None | Some(Value::Null) => None,
            Some(raw) => Some(Box::new(decode_struct_schema(raw)?)),
        };
        if matches!(
            kind,
            StructFieldKind::Structure | StructFieldKind::StructureArray
        ) && structure.is_none()
        {
            bail!("structure / structure_array 字段缺少嵌套结构 schema");
        }
        if !matches!(
            kind,
            StructFieldKind::Structure | StructFieldKind::StructureArray
        ) && structure.is_some()
        {
            bail!("只有 structure / structure_array 字段才能携带嵌套结构 schema");
        }
        let enum_values = match field.get("enum_values") {
            None | Some(Value::Null) => Vec::new(),
            Some(Value::Array(items)) => items
                .iter()
                .map(|item| {
                    let entry = item.as_object().context("枚举值必须是 JSON 对象")?;
                    Ok(EnumValue {
                        value: value_as_i32(required_value(entry, "value")?)?,
                        label: required_str(entry, "label")?.to_owned(),
                    })
                })
                .collect::<Result<Vec<_>>>()?,
            Some(_) => bail!("enum_values 必须是数组"),
        };
        let type_id = match field.get("type_id") {
            None | Some(Value::Null) => None,
            Some(value) => Some(decode_node_ref(value, "field.type_id")?),
        };
        let optional = match field.get("optional") {
            None | Some(Value::Null) => false,
            Some(Value::Bool(flag)) => *flag,
            Some(_) => bail!("field.optional 必须是布尔值"),
        };
        fields.push(StructFieldMeta {
            name: required_str(field, "name")?.to_owned(),
            kind,
            enum_values,
            type_id,
            structure,
            optional,
        });
    }
    let schema = StructSchema {
        fields,
        type_id,
        encoding_id,
    };
    CompiledStruct::from_schema(&schema)?;
    Ok(schema)
}

fn encode_variant(variant: &Variant, structure: Option<&StructSchema>) -> Result<Value> {
    match variant {
        Variant::ExtensionObject(object) => {
            let schema =
                structure.context("结构 ExtensionObject 写入缺少结构 schema，无法序列化")?;
            let dynamic = object
                .inner_as::<DynamicStructure>()
                .context("结构 ExtensionObject 写入无法解码为 DynamicStructure")?;
            let value = dynamic_structure_to_json_value(schema, dynamic)
                .context("结构写入值包含不支持的字段类型")?;
            Ok(json!({
                "type": "structure",
                "schema": encode_struct_schema(schema)?,
                "value": value,
            }))
        }
        Variant::Empty => bail!("写入值为空，无法序列化"),
        Variant::Boolean(value) => Ok(json!({"type": "boolean", "value": value})),
        Variant::Int32(value) => Ok(json!({"type": "int32", "value": value})),
        Variant::UInt32(value) => Ok(json!({"type": "uint32", "value": value})),
        Variant::Int64(value) => Ok(json!({"type": "int64", "value": value})),
        Variant::Double(value) => {
            ensure!(value.is_finite(), "Double 写入值不能是 NaN/Infinity");
            Ok(json!({"type": "double", "value": value}))
        }
        Variant::String(value) => Ok(json!({
            "type": "string",
            "value": AsRef::<str>::as_ref(value),
        })),
        Variant::Array(array) if array.dimensions.is_none() => {
            let kind = match array.value_type {
                VariantScalarTypeId::Double => "double_array",
                VariantScalarTypeId::Int32 => "int32_array",
                VariantScalarTypeId::Boolean => "boolean_array",
                VariantScalarTypeId::String => "string_array",
                other => bail!("写入队列暂不支持序列化此数组类型: {other:?}"),
            };
            let mut items = Vec::with_capacity(array.values.len());
            for value in &array.values {
                match value {
                    Variant::Double(number) if kind == "double_array" => {
                        ensure!(number.is_finite(), "Double 数组包含 NaN/Infinity");
                        items.push(json!(number));
                    }
                    Variant::Int32(number) if kind == "int32_array" => items.push(json!(number)),
                    Variant::Boolean(flag) if kind == "boolean_array" => items.push(json!(flag)),
                    Variant::String(text) if kind == "string_array" => {
                        items.push(json!(AsRef::<str>::as_ref(text)))
                    }
                    _ => bail!("数组元素类型与 value_type 不一致"),
                }
            }
            Ok(json!({"type": kind, "value": items}))
        }
        other => bail!("写入队列暂不支持序列化此 Variant 类型: {other:?}"),
    }
}

fn decode_variant(value: &Value) -> Result<(Variant, Option<StructSchema>)> {
    let map = value.as_object().context("写入值必须是 JSON 对象")?;
    let kind = required_str(map, "type")?;
    let payload = required_value(map, "value")?;
    if kind == "structure" {
        let schema = decode_struct_schema(required_value(map, "schema")?)?;
        let payload_object = payload
            .as_object()
            .context("structure 写入值必须是 JSON 对象")?;
        let compiled = CompiledStruct::from_schema(&schema)?;
        let variant =
            compiled.parse_json_variant(&Value::Object(payload_object.clone()).to_string())?;
        return Ok((variant, Some(schema)));
    }
    let variant = match kind {
        "boolean" => Variant::Boolean(required_bool(payload, "boolean")?),
        "int32" => Variant::Int32(value_as_i32(payload)?),
        "uint32" => {
            let number = payload
                .as_u64()
                .and_then(|number| u32::try_from(number).ok())
                .context("uint32 写入值超出范围")?;
            Variant::UInt32(number)
        }
        "int64" => Variant::Int64(payload.as_i64().context("int64 写入值必须是整数")?),
        "double" => {
            let number = payload.as_f64().context("double 写入值必须是数字")?;
            ensure!(number.is_finite(), "double 写入值不能是 NaN/Infinity");
            Variant::Double(number)
        }
        "string" => Variant::String(
            payload
                .as_str()
                .context("string 写入值必须是字符串")?
                .into(),
        ),
        "double_array" | "int32_array" | "boolean_array" | "string_array" => {
            let items = required_array(map, "value")?;
            let mut values = Vec::with_capacity(items.len());
            let scalar_type = match kind {
                "double_array" => {
                    for item in items {
                        let number = item.as_f64().context("double_array 元素必须是数字")?;
                        ensure!(number.is_finite(), "double_array 包含 NaN/Infinity");
                        values.push(Variant::Double(number));
                    }
                    VariantScalarTypeId::Double
                }
                "int32_array" => {
                    for item in items {
                        values.push(Variant::Int32(value_as_i32(item)?));
                    }
                    VariantScalarTypeId::Int32
                }
                "boolean_array" => {
                    for item in items {
                        values.push(Variant::Boolean(required_bool(item, "boolean_array 元素")?));
                    }
                    VariantScalarTypeId::Boolean
                }
                "string_array" => {
                    for item in items {
                        values.push(Variant::String(
                            item.as_str()
                                .context("string_array 元素必须是字符串")?
                                .into(),
                        ));
                    }
                    VariantScalarTypeId::String
                }
                _ => unreachable!(),
            };
            let array = Array::new(scalar_type, values).context("数组写入值类型不一致")?;
            Variant::Array(Box::new(array))
        }
        other => bail!("未知写入值类型: {other}"),
    };
    Ok((variant, None))
}

fn required_bool(value: &Value, label: &str) -> Result<bool> {
    value
        .as_bool()
        .with_context(|| format!("{label} 必须是布尔值"))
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

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_server() -> ServerIdentity {
        ServerIdentity::new("opc.tcp://127.0.0.1:4840", Some("urn:server:a".into()))
            .with_server_certificate(Some(vec![0x30, 0x82, 0x01]))
    }

    fn sample_target() -> WriteTarget {
        WriteTarget::from_node_id(
            NodeRef::numeric(2, 1001),
            "urn:opcua-lab:test",
            Some("Process.Temperature".into()),
        )
        .unwrap()
    }

    fn sample_item(variant: Variant) -> QueuedWrite {
        QueuedWrite::new(
            "Process.Temperature = 1",
            PreparedWrite::new(NodeRef::numeric(2, 1001), variant),
            sample_target(),
            sample_server(),
            "连接中断",
            UNIX_EPOCH + Duration::from_millis(1_700_000_000_000),
        )
        .with_replay_policy(ReplayPolicy::Idempotent)
    }

    fn sample_struct_schema() -> StructSchema {
        StructSchema {
            fields: vec![
                StructFieldMeta {
                    name: "Enabled".into(),
                    kind: StructFieldKind::Boolean,
                    enum_values: Vec::new(),
                    type_id: Some(NodeRef::from(opcua::types::NodeId::from(
                        opcua::types::DataTypeId::Boolean,
                    ))),
                    structure: None,
                    optional: false,
                },
                StructFieldMeta {
                    name: "Gain".into(),
                    kind: StructFieldKind::Double,
                    enum_values: Vec::new(),
                    type_id: Some(NodeRef::from(opcua::types::NodeId::from(
                        opcua::types::DataTypeId::Double,
                    ))),
                    structure: None,
                    optional: false,
                },
                StructFieldMeta {
                    name: "Mode".into(),
                    kind: StructFieldKind::Enum,
                    enum_values: vec![
                        EnumValue {
                            value: 0,
                            label: "Idle".into(),
                        },
                        EnumValue {
                            value: 10,
                            label: "Running".into(),
                        },
                    ],
                    type_id: Some(NodeRef::string(2, "ProcessMode")),
                    structure: None,
                    optional: false,
                },
            ],
            type_id: Some(NodeRef::string(2, "ControllerConfig")),
            encoding_id: Some(NodeRef::string(
                2,
                "ControllerConfig__Encoding_DefaultBinary",
            )),
        }
    }

    #[test]
    fn queued_write_json_round_trips_structure_value() {
        let schema = sample_struct_schema();
        let compiled = CompiledStruct::from_schema(&schema).unwrap();
        let variant = compiled
            .parse_json_variant(r#"{"Enabled":true,"Gain":1.5,"Mode":"Running"}"#)
            .unwrap();
        let item = QueuedWrite::new(
            "controller = {...}",
            PreparedWrite::new_with_structure(NodeRef::string(2, "controller"), variant, schema),
            sample_target(),
            sample_server(),
            "连接中断",
            UNIX_EPOCH + Duration::from_millis(1_700_000_000_000),
        )
        .with_replay_policy(ReplayPolicy::Idempotent);
        let json = item.to_json().unwrap();
        let parsed: Value = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed["value"]["type"], "structure");
        assert_eq!(
            parsed["value"]["value"]["Mode"],
            Value::from(10),
            "结构值应按字段名序列化，枚举保留数值"
        );

        let restored = QueuedWrite::from_json(&json).unwrap();
        assert!(restored.write.structure_schema().is_some());
        let restored_variant = restored.write.variant().expect("restored variant");
        let Variant::ExtensionObject(object) = restored_variant else {
            panic!("恢复后的结构写入应为 ExtensionObject");
        };
        let dynamic = object
            .inner_as::<DynamicStructure>()
            .expect("恢复后的结构写入应可解码");
        assert_eq!(
            dynamic.get_field_by_name("Enabled"),
            Some(&Variant::Boolean(true))
        );
        assert_eq!(
            dynamic.get_field_by_name("Gain"),
            Some(&Variant::Double(1.5))
        );
        assert_eq!(dynamic.get_field_by_name("Mode"), Some(&Variant::Int32(10)));
    }

    #[test]
    fn queued_write_json_round_trips_nested_structure_value() {
        let inner_schema = StructSchema {
            fields: vec![StructFieldMeta {
                name: "X".into(),
                kind: StructFieldKind::Double,
                enum_values: Vec::new(),
                type_id: Some(NodeRef::from(opcua::types::NodeId::from(
                    opcua::types::DataTypeId::Double,
                ))),
                structure: None,
                optional: false,
            }],
            type_id: Some(NodeRef::string(2, "InnerConfig")),
            encoding_id: Some(NodeRef::string(2, "InnerConfig__Encoding_DefaultBinary")),
        };
        let schema = StructSchema {
            fields: vec![
                StructFieldMeta {
                    name: "Inner".into(),
                    kind: StructFieldKind::Structure,
                    enum_values: Vec::new(),
                    type_id: Some(NodeRef::string(2, "InnerConfig")),
                    structure: Some(Box::new(inner_schema)),
                    optional: false,
                },
                StructFieldMeta {
                    name: "Count".into(),
                    kind: StructFieldKind::Int32,
                    enum_values: Vec::new(),
                    type_id: Some(NodeRef::from(opcua::types::NodeId::from(
                        opcua::types::DataTypeId::Int32,
                    ))),
                    structure: None,
                    optional: false,
                },
            ],
            type_id: Some(NodeRef::string(2, "OuterConfig")),
            encoding_id: Some(NodeRef::string(2, "OuterConfig__Encoding_DefaultBinary")),
        };
        let compiled = CompiledStruct::from_schema(&schema).unwrap();
        let variant = compiled
            .parse_json_variant(r#"{"Inner":{"X":1.25},"Count":4}"#)
            .unwrap();
        let item = QueuedWrite::new(
            "nested = {...}",
            PreparedWrite::new_with_structure(NodeRef::string(2, "nested"), variant, schema),
            sample_target(),
            sample_server(),
            "连接中断",
            UNIX_EPOCH + Duration::from_millis(1_700_000_000_000),
        )
        .with_replay_policy(ReplayPolicy::Idempotent);
        let json = item.to_json().unwrap();
        let parsed: Value = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed["value"]["type"], "structure");
        assert_eq!(parsed["value"]["value"]["Inner"]["X"], Value::from(1.25));
        assert_eq!(
            parsed["value"]["schema"]["fields"][0]["kind"],
            Value::String("structure".into())
        );
        assert_eq!(
            parsed["value"]["schema"]["fields"][0]["structure"]["type_id"],
            Value::String("ns=2;s=InnerConfig".into())
        );

        let restored = QueuedWrite::from_json(&json).unwrap();
        let restored_variant = restored.write.variant().expect("restored variant");
        let Variant::ExtensionObject(object) = restored_variant else {
            panic!("恢复后的嵌套结构写入应为 ExtensionObject");
        };
        let dynamic = object
            .inner_as::<DynamicStructure>()
            .expect("恢复后的结构写入应可解码");
        let Some(Variant::ExtensionObject(inner_object)) = dynamic.get_field_by_name("Inner")
        else {
            panic!("Inner 应为 ExtensionObject");
        };
        let inner = inner_object
            .inner_as::<DynamicStructure>()
            .expect("Inner 应可解码为 DynamicStructure");
        assert_eq!(inner.get_field_by_name("X"), Some(&Variant::Double(1.25)));
        assert_eq!(dynamic.get_field_by_name("Count"), Some(&Variant::Int32(4)));
    }

    #[test]
    fn queued_write_json_round_trips_optional_structure_fields() {
        let mut schema = sample_struct_schema();
        schema.fields[1].optional = true;
        let compiled = CompiledStruct::from_schema(&schema).unwrap();
        let variant = compiled
            .parse_json_variant(r#"{"Enabled":true,"Mode":"Running"}"#)
            .unwrap();
        let item = QueuedWrite::new(
            "controller = {...}",
            PreparedWrite::new_with_structure(NodeRef::string(2, "controller"), variant, schema),
            sample_target(),
            sample_server(),
            "连接中断",
            UNIX_EPOCH + Duration::from_millis(1_700_000_000_000),
        )
        .with_replay_policy(ReplayPolicy::Idempotent);
        let json = item.to_json().unwrap();
        let parsed: Value = serde_json::from_str(&json).unwrap();
        assert_eq!(
            parsed["value"]["schema"]["fields"][1]["optional"],
            Value::Bool(true)
        );
        assert_eq!(parsed["value"]["value"]["Gain"], Value::Null);

        let restored = QueuedWrite::from_json(&json).unwrap();
        let restored_schema = restored.write.structure_schema().unwrap();
        assert!(restored_schema.fields[1].optional);
        let restored_variant = restored.write.variant().expect("restored variant");
        let Variant::ExtensionObject(object) = restored_variant else {
            panic!("恢复后的结构写入应为 ExtensionObject");
        };
        let dynamic = object
            .inner_as::<DynamicStructure>()
            .expect("恢复后的结构写入应可解码");
        assert_eq!(dynamic.get_field_by_name("Gain"), Some(&Variant::Empty));
        assert_eq!(dynamic.get_field_by_name("Mode"), Some(&Variant::Int32(10)));
    }

    #[test]
    fn queued_write_json_round_trips_structure_array_fields() {
        let schema = StructSchema {
            fields: vec![
                StructFieldMeta {
                    name: "Curve".into(),
                    kind: StructFieldKind::DoubleArray,
                    enum_values: Vec::new(),
                    type_id: Some(NodeRef::from(opcua::types::NodeId::from(
                        opcua::types::DataTypeId::Double,
                    ))),
                    structure: None,
                    optional: false,
                },
                StructFieldMeta {
                    name: "Codes".into(),
                    kind: StructFieldKind::Int32Array,
                    enum_values: Vec::new(),
                    type_id: Some(NodeRef::from(opcua::types::NodeId::from(
                        opcua::types::DataTypeId::Int32,
                    ))),
                    structure: None,
                    optional: false,
                },
            ],
            type_id: Some(NodeRef::string(2, "TrendConfig")),
            encoding_id: Some(NodeRef::string(2, "TrendConfig__Encoding_DefaultBinary")),
        };
        let compiled = CompiledStruct::from_schema(&schema).unwrap();
        let variant = compiled
            .parse_json_variant(r#"{"Curve":[1.5,2.0],"Codes":[3,-4]}"#)
            .unwrap();
        let item = QueuedWrite::new(
            "trend = {...}",
            PreparedWrite::new_with_structure(NodeRef::string(2, "trend"), variant, schema),
            sample_target(),
            sample_server(),
            "连接中断",
            UNIX_EPOCH + Duration::from_millis(1_700_000_000_000),
        )
        .with_replay_policy(ReplayPolicy::Idempotent);
        let json = item.to_json().unwrap();
        let parsed: Value = serde_json::from_str(&json).unwrap();
        assert_eq!(
            parsed["value"]["schema"]["fields"][0]["kind"],
            Value::String("double_array".into())
        );
        assert_eq!(
            parsed["value"]["schema"]["fields"][1]["kind"],
            Value::String("int32_array".into())
        );

        let restored = QueuedWrite::from_json(&json).unwrap();
        let restored_schema = restored.write.structure_schema().unwrap();
        assert_eq!(restored_schema.fields[0].kind, StructFieldKind::DoubleArray);
        assert_eq!(restored_schema.fields[1].kind, StructFieldKind::Int32Array);
        let restored_variant = restored.write.variant().expect("restored variant");
        let Variant::ExtensionObject(object) = restored_variant else {
            panic!("恢复后的结构写入应为 ExtensionObject");
        };
        let dynamic = object
            .inner_as::<DynamicStructure>()
            .expect("恢复后的结构写入应可解码");
        let Some(Variant::Array(curve)) = dynamic.get_field_by_name("Curve") else {
            panic!("Curve 应为数组");
        };
        assert_eq!(curve.value_type, VariantScalarTypeId::Double);
        assert_eq!(
            curve.values,
            vec![Variant::Double(1.5), Variant::Double(2.0)]
        );
        let Some(Variant::Array(codes)) = dynamic.get_field_by_name("Codes") else {
            panic!("Codes 应为数组");
        };
        assert_eq!(codes.value_type, VariantScalarTypeId::Int32);
        assert_eq!(codes.values, vec![Variant::Int32(3), Variant::Int32(-4)]);
    }

    #[test]
    fn queued_write_json_round_trips_nested_structure_array_fields() {
        let device_schema = StructSchema {
            fields: vec![
                StructFieldMeta {
                    name: "Name".into(),
                    kind: StructFieldKind::String,
                    enum_values: Vec::new(),
                    type_id: Some(NodeRef::from(opcua::types::NodeId::from(
                        opcua::types::DataTypeId::String,
                    ))),
                    structure: None,
                    optional: false,
                },
                StructFieldMeta {
                    name: "Gain".into(),
                    kind: StructFieldKind::Double,
                    enum_values: Vec::new(),
                    type_id: Some(NodeRef::from(opcua::types::NodeId::from(
                        opcua::types::DataTypeId::Double,
                    ))),
                    structure: None,
                    optional: false,
                },
            ],
            type_id: Some(NodeRef::string(2, "DeviceConfig")),
            encoding_id: Some(NodeRef::string(2, "DeviceConfig__Encoding_DefaultBinary")),
        };
        let schema = StructSchema {
            fields: vec![StructFieldMeta {
                name: "Devices".into(),
                kind: StructFieldKind::StructureArray,
                enum_values: Vec::new(),
                type_id: Some(NodeRef::string(2, "DeviceConfig")),
                structure: Some(Box::new(device_schema)),
                optional: false,
            }],
            type_id: Some(NodeRef::string(2, "RackConfig")),
            encoding_id: Some(NodeRef::string(2, "RackConfig__Encoding_DefaultBinary")),
        };
        let compiled = CompiledStruct::from_schema(&schema).unwrap();
        let variant = compiled
            .parse_json_variant(r#"{"Devices":[{"Name":"A","Gain":1.5},{"Name":"B","Gain":2.5}]}"#)
            .unwrap();
        let item = QueuedWrite::new(
            "rack = {...}",
            PreparedWrite::new_with_structure(NodeRef::string(2, "rack"), variant, schema),
            sample_target(),
            sample_server(),
            "连接中断",
            UNIX_EPOCH + Duration::from_millis(1_700_000_000_000),
        )
        .with_replay_policy(ReplayPolicy::Idempotent);
        let json = item.to_json().unwrap();
        let parsed: Value = serde_json::from_str(&json).unwrap();
        assert_eq!(
            parsed["value"]["schema"]["fields"][0]["kind"],
            Value::String("structure_array".into())
        );
        assert_eq!(
            parsed["value"]["schema"]["fields"][0]["structure"]["type_id"],
            Value::String("ns=2;s=DeviceConfig".into())
        );

        let restored = QueuedWrite::from_json(&json).unwrap();
        let restored_schema = restored.write.structure_schema().unwrap();
        assert_eq!(
            restored_schema.fields[0].kind,
            StructFieldKind::StructureArray
        );
        let restored_variant = restored.write.variant().expect("restored variant");
        let Variant::ExtensionObject(object) = restored_variant else {
            panic!("恢复后的结构写入应为 ExtensionObject");
        };
        let dynamic = object
            .inner_as::<DynamicStructure>()
            .expect("恢复后的结构写入应可解码");
        let Some(Variant::Array(devices)) = dynamic.get_field_by_name("Devices") else {
            panic!("Devices 应为字段数组");
        };
        assert_eq!(devices.value_type, VariantScalarTypeId::ExtensionObject);
        let Variant::ExtensionObject(first) = &devices.values[0] else {
            panic!("Devices 元素应为 ExtensionObject");
        };
        let first = first
            .inner_as::<DynamicStructure>()
            .expect("Devices 元素应可解码为 DynamicStructure");
        assert_eq!(
            first.get_field_by_name("Name"),
            Some(&Variant::String("A".into()))
        );
        assert_eq!(first.get_field_by_name("Gain"), Some(&Variant::Double(1.5)));
    }

    #[test]
    fn queued_write_json_round_trips_scalar_and_array_values() {
        let variants = [
            Variant::Boolean(true),
            Variant::Int32(-7),
            Variant::UInt32(42),
            Variant::Int64(9_007_199_254_740_993),
            Variant::Double(2.5),
            Variant::String("hello".into()),
            Variant::Array(Box::new(
                Array::new(
                    VariantScalarTypeId::Double,
                    vec![Variant::Double(1.0), Variant::Double(2.5)],
                )
                .unwrap(),
            )),
            Variant::Array(Box::new(
                Array::new(
                    VariantScalarTypeId::Int32,
                    vec![Variant::Int32(1), Variant::Int32(-2)],
                )
                .unwrap(),
            )),
        ];
        for variant in variants {
            let original = sample_item(variant);
            let restored = QueuedWrite::from_json(&original.to_json().unwrap()).unwrap();
            assert_eq!(restored.label, original.label);
            assert_eq!(restored.target, original.target);
            assert!(restored.server.matches(&original.server));
            assert_eq!(restored.created_at, original.created_at);
            assert_eq!(restored.state, original.state);
            assert_eq!(restored.replay_policy, original.replay_policy);
            assert_eq!(restored.write.node_id(), original.write.node_id());
            assert_eq!(
                restored.write.variant().cloned(),
                original.write.variant().cloned()
            );
        }
    }

    #[test]
    fn queue_json_and_file_round_trip() {
        let mut queue = WriteQueue::new(4);
        assert!(queue.push(sample_item(Variant::Double(1.0))));
        assert!(queue.push(sample_item(Variant::String("second".into()))));
        let restored = WriteQueue::from_json(&queue.to_json().unwrap()).unwrap();
        assert_eq!(restored.len(), 2);
        let front = restored.front().unwrap();
        assert_eq!(front.label, "Process.Temperature = 1");

        let dir = std::env::temp_dir().join(format!(
            "opcua-lab-write-queue-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let path = dir.join("write_queue.json");
        assert!(WriteQueue::load_from_path(&path).unwrap().is_empty());
        queue.save_to_path(&path).unwrap();
        let loaded = WriteQueue::load_from_path(&path).unwrap();
        assert_eq!(loaded.len(), 2);
        assert_eq!(
            loaded.front().unwrap().write.variant().cloned(),
            Some(Variant::Double(1.0))
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn queue_json_rejects_oversized_or_invalid_snapshots() {
        assert!(WriteQueue::from_json(r#"{"version":2,"items":[]}"#).is_err());
        assert!(WriteQueue::from_json(r#"{"version":1,"items":{}}"#).is_err());
        let invalid = json!({
            "type": "double",
            "value": "not-a-number",
        });
        assert!(decode_variant(&invalid).is_err());
    }
}
