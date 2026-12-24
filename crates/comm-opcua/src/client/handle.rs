//! 客户端会话句柄：封装 async-opcua `Client` / `Session` / `SessionEventLoop` 的生命周期。
//!
//! 业务层只持有 `ClientHandle`，不接触 async-opcua 类型。内部的 `Session` 与
//! `SessionEventLoop` 由 `TaskManager` 统一持有；EventLoop 停止后该句柄立即
//! 进入 `Failed`/`Disconnected`，业务层不会再拿到一个不可用的 Session。

use crate::{
    error::OpcuaError,
    runtime::{ConnectionManager, TaskManager},
    security::SecuritySettings,
};
use comm_config::OpcuaConfig;
use comm_core::{CommunicationEvent, ConnectionState};
use opcua::{
    client::{ClientBuilder, IdentityToken, Session, SessionPollResult},
    types::{EndpointDescription, NodeId, StatusCode, UserTokenPolicy, UserTokenType, Variant},
};
use std::{
    collections::HashSet,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};
use tokio::sync::broadcast;
use tokio_util::sync::CancellationToken;

/// 业务层 OPC UA 客户端句柄。
pub struct ClientHandle {
    session: Arc<Session>,
    connection: ConnectionManager,
    tasks: TaskManager,
    last_error: Arc<Mutex<Option<OpcuaError>>>,
    endpoint: String,
    application_uri: String,
    closed: AtomicBool,
    /// 已安装动态类型加载器的结构编码节点（避免重复注册）。
    known_struct_encodings: Mutex<HashSet<NodeId>>,
    /// 保持临时 PKI 目录在整个会话期间存在（清理在 Drop 中）。
    _pki: crate::security::PkiLayout,
    _drop_guard: opcua::client::SessionDropGuard,
}

/// 兼容旧命名。
pub type AsyncClient = ClientHandle;

impl ClientHandle {
    /// 按配置与安全设置连接 OPC UA 服务器。
    pub async fn connect(
        opcua: &OpcuaConfig,
        security: &SecuritySettings,
    ) -> Result<Self, OpcuaError> {
        let reliability =
            crate::reliability::ReliabilitySettings::from_config(opcua.reliability.as_ref())
                .map_err(|error| OpcuaError::Configuration(format!("{error:#}")))?;

        let username = security
            .username
            .clone()
            .or_else(|| security.users.first().map(|user| user.username.clone()));
        let password = security
            .password
            .clone()
            .or_else(|| security.users.first().map(|user| user.password.clone()));
        let credentials = username.clone().zip(password.clone());
        let (identity, token_id, token_policy) = match credentials.clone() {
            Some((user, pass)) => (
                IdentityToken::new_user_name(user.clone(), pass.clone()),
                "opcua-lab-user".to_owned(),
                UserTokenPolicy {
                    policy_id: "opcua-lab-user".into(),
                    token_type: UserTokenType::UserName,
                    issued_token_type: Default::default(),
                    issuer_endpoint_url: Default::default(),
                    security_policy_uri: Default::default(),
                },
            ),
            _ => (
                IdentityToken::Anonymous,
                "anonymous".to_owned(),
                UserTokenPolicy::anonymous(),
            ),
        };

        let pki = security
            .prepare_pki_dir("client", false)
            .map_err(|error| OpcuaError::Configuration(format!("{error:#}")))?;
        let mut builder = ClientBuilder::new()
            .application_name("opcua-lab-client")
            .application_uri(&opcua.application_uri)
            .create_sample_keypair(false)
            .pki_dir(pki.pki_dir())
            .certificate_validator(security.file_validator())
            .trust_server_certs(false)
            .verify_server_certs(true)
            .session_retry_initial(Duration::from_millis(500))
            .session_retry_max(Duration::from_secs(30))
            .session_retry_limit(10)
            .request_timeout(reliability.connect_timeout)
            .keep_alive_interval(reliability.heartbeat_interval)
            .max_failed_keep_alive_count(u64::from(reliability.max_heartbeat_failures))
            .recreate_subscriptions(true);

        if security.certificate.is_some() && security.private_key.is_some() {
            builder = builder
                .certificate_path(pki.certificate_rel.clone())
                .private_key_path(pki.private_key_rel.clone());
        }
        if let Some((user, pass)) = credentials {
            builder = builder.user_token(
                &token_id,
                opcua::client::ClientUserToken::user_pass(user, pass),
            );
        }

        let mut client = builder
            .client()
            .map_err(|errors| OpcuaError::Configuration(errors.join("; ")))?;

        let endpoint = EndpointDescription::from((
            opcua.endpoint.as_str(),
            security.policy.uri(),
            security.mode.to_ua(),
            token_policy,
        ));
        let connection = ConnectionManager::new(opcua.application_uri.clone(), &opcua.endpoint);
        connection
            .transition(ConnectionState::Connecting, None, 0, None)
            .map_err(OpcuaError::Internal)?;

        let (session, event_loop) = tokio::time::timeout(
            reliability.connect_timeout,
            client.connect_to_matching_endpoint(endpoint, identity),
        )
        .await
        .map_err(|_| {
            let _ = connection.transition(
                ConnectionState::Failed,
                Some("连接超时".to_owned()),
                0,
                None,
            );
            OpcuaError::Timeout(format!("连接 {} 超时", opcua.endpoint))
        })?
        .map_err(|error| {
            let mapped = classify_status(error.status(), format!("连接端点失败: {error}"));
            let _ =
                connection.transition(ConnectionState::Failed, Some(mapped.to_string()), 0, None);
            mapped
        })?;

        let last_error: Arc<Mutex<Option<OpcuaError>>> = Arc::new(Mutex::new(None));
        let tasks = TaskManager::new();
        let cancel = CancellationToken::new();
        let driver_last_error = Arc::clone(&last_error);
        let driver_connection = connection.clone();
        let driver_cancel = cancel.clone();
        tasks
            .spawn("session_event_loop", async move {
                let mut stream = Box::pin(event_loop.enter());
                let mut attempt: u32 = 0;
                loop {
                    tokio::select! {
                        biased;
                        _ = driver_cancel.cancelled() => break Ok(()),
                        item = futures_util::StreamExt::next(&mut stream) => {
                            match item {
                                None => {
                                    let _ = driver_connection.transition(
                                        ConnectionState::Disconnected,
                                        None,
                                        0,
                                        None,
                                    );
                                    break Ok(());
                                }
                                Some(Err(code)) => {
                                    let error = classify_status(code, format!("会话/通道失败: {code}"));
                                    *driver_last_error.lock().unwrap_or_else(|e| e.into_inner()) = Some(error.clone());
                                    let _ = driver_connection.transition(
                                        ConnectionState::Failed,
                                        Some(error.to_string()),
                                        attempt,
                                        None,
                                    );
                                    break Err(error);
                                }
                                Some(Ok(event)) => match event {
                                    SessionPollResult::BeginConnect => {
                                        let state = driver_connection.state();
                                        let next = if state == ConnectionState::Reconnecting {
                                            ConnectionState::Reconnecting
                                        } else {
                                            ConnectionState::Connecting
                                        };
                                        attempt += u32::from(state == ConnectionState::Reconnecting);
                                        let _ = driver_connection.transition(
                                            next,
                                            None,
                                            attempt,
                                            None,
                                        );
                                    }
                                    SessionPollResult::Reconnected(mode) => {
                                        attempt = 0;
                                        let _ = driver_connection.transition(
                                            ConnectionState::Connected,
                                            None,
                                            0,
                                            None,
                                        );
                                        tracing::info!(?mode, "OPC UA 会话已连接/重激活");
                                    }
                                    SessionPollResult::ConnectionLost(code) => {
                                        attempt = 1;
                                        let message = format!("连接丢失: {code}");
                                        tracing::warn!("{message}");
                                        let _ = driver_connection.transition(
                                            ConnectionState::Reconnecting,
                                            Some(message),
                                            attempt,
                                            None,
                                        );
                                    }
                                    SessionPollResult::ReconnectFailed(code) => {
                                        attempt = attempt.saturating_add(1);
                                        let _ = driver_connection.transition(
                                            ConnectionState::Reconnecting,
                                            Some(format!("重连失败: {code}")),
                                            attempt,
                                            None,
                                        );
                                    }
                                    SessionPollResult::FinishedDisconnect => {
                                        let _ = driver_connection.transition(
                                            ConnectionState::Closing,
                                            None,
                                            0,
                                            None,
                                        );
                                        let _ = driver_connection.transition(
                                            ConnectionState::Disconnected,
                                            None,
                                            0,
                                            None,
                                        );
                                    }
                                    _ => {}
                                },
                            }
                        }
                    }
                }
            })
            .map_err(OpcuaError::Internal)?;

        let connected =
            tokio::time::timeout(reliability.connect_timeout, session.wait_for_connection())
                .await
                .unwrap_or(false);

        if !connected {
            cancel.cancel();
            let _ = tasks
                .cancel("session_event_loop", Duration::from_secs(1))
                .await;
            let error = last_error
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clone()
                .unwrap_or_else(|| OpcuaError::Connect {
                    endpoint: opcua.endpoint.clone(),
                    message: "会话未建立（证书/认证/超时/端点不匹配）".to_owned(),
                });
            let _ =
                connection.transition(ConnectionState::Failed, Some(error.to_string()), 0, None);
            return Err(error);
        }
        let _ = connection.transition(ConnectionState::Connected, None, 0, None);

        let drop_guard = session.close_on_drop();
        Ok(Self {
            session,
            connection,
            tasks,
            last_error,
            endpoint: opcua.endpoint.clone(),
            application_uri: opcua.application_uri.clone(),
            closed: AtomicBool::new(false),
            known_struct_encodings: Mutex::new(HashSet::new()),
            _pki: pki,
            _drop_guard: drop_guard,
        })
    }

    pub(crate) fn session(&self) -> &Arc<Session> {
        &self.session
    }

    /// 记录某结构编码节点已安装动态加载器；已记录过返回 `true`。
    pub(crate) fn struct_type_registered(&self, encoding_id: &NodeId) -> bool {
        let mut registered = self
            .known_struct_encodings
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        !registered.insert(encoding_id.clone())
    }

    pub fn connection(&self) -> &ConnectionManager {
        &self.connection
    }

    pub fn endpoint(&self) -> &str {
        &self.endpoint
    }

    pub fn application_uri(&self) -> &str {
        &self.application_uri
    }

    pub fn is_connected(&self) -> bool {
        self.connection.is_connected() && !self.closed.load(Ordering::Acquire)
    }

    pub fn subscribe_events(&self) -> broadcast::Receiver<CommunicationEvent> {
        self.connection.subscribe_events()
    }

    pub fn last_error(&self) -> Option<OpcuaError> {
        self.last_error
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    /// 会话标识指纹（用于识别服务端是否新建了会话）。
    pub fn session_token_fingerprint(&self) -> String {
        format!(
            "{}:{}",
            self.session.session_id(),
            self.session.server_session_id()
        )
    }

    pub fn tasks(&self) -> &TaskManager {
        &self.tasks
    }

    /// 优雅断开：关闭会话、取消 EventLoop 任务并等待退出。
    pub async fn disconnect(&self) -> Result<(), OpcuaError> {
        if self.closed.swap(true, Ordering::AcqRel) {
            return Ok(());
        }
        let _ = self
            .connection
            .transition(ConnectionState::Closing, None, 0, None);
        let _ = tokio::time::timeout(Duration::from_secs(3), self.session.disconnect()).await;
        let _ = self
            .tasks
            .cancel("session_event_loop", Duration::from_secs(2))
            .await;
        let _ = self
            .connection
            .transition(ConnectionState::Disconnected, None, 0, None);
        Ok(())
    }

    /// 读取单个节点值。
    pub async fn read_value(
        &self,
        node_id: &NodeId,
    ) -> Result<opcua::types::DataValue, OpcuaError> {
        let results = self
            .session
            .read(
                &[opcua::types::ReadValueId {
                    node_id: node_id.clone(),
                    attribute_id: opcua::types::AttributeId::Value as u32,
                    ..Default::default()
                }],
                opcua::types::TimestampsToReturn::Both,
                0.0,
            )
            .await
            .map_err(|error| classify_status(error.status(), format!("读取失败: {error}")))?;
        results
            .into_iter()
            .next()
            .ok_or_else(|| OpcuaError::Internal("服务端未返回 Read 结果".to_owned()))
    }

    /// 写入单个节点值。
    pub async fn write_value(
        &self,
        node_id: &NodeId,
        value: Variant,
    ) -> Result<StatusCode, OpcuaError> {
        let results = self
            .session
            .write(&[opcua::types::WriteValue {
                node_id: node_id.clone(),
                attribute_id: opcua::types::AttributeId::Value as u32,
                value: opcua::types::DataValue::new_now(value),
                ..Default::default()
            }])
            .await
            .map_err(|error| classify_status(error.status(), format!("写入失败: {error}")))?;
        results
            .into_iter()
            .next()
            .ok_or_else(|| OpcuaError::Internal("服务端未返回 Write 结果".to_owned()))
    }

    /// 读取标准 `Server/ServerStatus/State`（ns=0;i=2259），用于连接与心跳活性探测。
    pub async fn probe_server_state(&self) -> Result<Variant, OpcuaError> {
        let data_value = self
            .read_value(&NodeId::new(0, crate::SERVER_STATUS_STATE_NODE_ID))
            .await?;
        let status = data_value.status.unwrap_or(StatusCode::Good);
        if status.is_bad() {
            return Err(classify_status(status, "ServerStatus.State 探测失败"));
        }
        data_value
            .value
            .ok_or_else(|| OpcuaError::Internal("ServerStatus.State 没有值".to_owned()))
    }
}

impl Drop for ClientHandle {
    fn drop(&mut self) {
        self.session.disable_reconnects();
        self._drop_guard.arc().disable_reconnects();
    }
}

/// 把 async-opcua 状态码分类为业务错误（安全/认证失败不降级为普通断线）。
pub fn classify_status(code: StatusCode, context: impl Into<String>) -> OpcuaError {
    let context = context.into();
    if OpcuaError::is_security_status(code) {
        OpcuaError::Security(format!("{context} [{code}]"))
    } else if OpcuaError::is_auth_status(code) {
        OpcuaError::Authentication(format!("{context} [{code}]"))
    } else if code == StatusCode::BadTimeout {
        OpcuaError::Timeout(context)
    } else {
        OpcuaError::status(code, context)
    }
}
