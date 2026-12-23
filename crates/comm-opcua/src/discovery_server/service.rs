//! DiscoveryServer 连接处理与请求分派。

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use opcua::core::comms::message_chunk::MessageChunkType;
use opcua::core::comms::tcp_types::HelloMessage;
use opcua::core::{RequestMessage, ResponseMessage};
use opcua::types::{
    ActivateSessionRequest, ActivateSessionResponse, ApplicationDescription, ApplicationType,
    Array, AttributeId, ByteString, ChannelSecurityToken, CloseSessionRequest,
    CloseSessionResponse, CreateSessionRequest, CreateSessionResponse, DateTime,
    EndpointDescription, FindServersOnNetworkRequest, FindServersOnNetworkResponse,
    FindServersRequest, FindServersResponse, GetEndpointsRequest, GetEndpointsResponse,
    LocalizedText, MessageSecurityMode, NodeId, OpenSecureChannelRequest,
    OpenSecureChannelResponse, ReadRequest, ReadResponse, RegisterServer2Request,
    RegisterServer2Response, RegisterServerRequest, RegisterServerResponse, RequestHeader,
    ResponseHeader, SecurityTokenRequestType, ServiceFault, StatusCode, UAString, Variant,
    VariantScalarTypeId,
};
use tokio::net::TcpStream;
use tokio::sync::Mutex;

use crate::discovery_server::framing::{
    ParsedChunk, RawFrame, decode_hello, decode_request, encode_ack, encode_error, encode_response,
    parse_chunk, read_frame, write_frame,
};
use crate::discovery_server::registry::Registry;

/// 安全无关的 LDS 共享状态。
pub(crate) struct SharedState {
    pub config: comm_config::LdsServiceConfig,
    pub registry: Mutex<Registry>,
    pub local_addr: std::net::SocketAddr,
    pub next_channel_id: AtomicU32,
    pub next_session_id: AtomicU32,
}

impl SharedState {
    pub fn new(config: comm_config::LdsServiceConfig, local_addr: std::net::SocketAddr) -> Self {
        Self {
            config,
            registry: Mutex::new(Registry::new()),
            local_addr,
            next_channel_id: AtomicU32::new(0),
            next_session_id: AtomicU32::new(0),
        }
    }

    pub fn endpoint_path(&self) -> String {
        self.config.endpoint_path()
    }

    /// 按配置与请求 host 生成对外公布的 endpointUrl。
    pub fn endpoint_url(&self, request_endpoint_url: Option<&str>) -> String {
        let configured = self
            .config
            .server
            .advertised_host
            .as_deref()
            .map(str::trim)
            .filter(|host| !host.is_empty())
            .map(str::to_owned);
        let from_request = request_endpoint_url
            .and_then(extract_endpoint_host)
            .filter(|host| !host.is_empty() && !is_wildcard_host(host));
        let listen_host = {
            let host = self.config.server.host.trim();
            (!is_wildcard_host(host)).then(|| host.to_owned())
        };
        let host = configured
            .or(from_request)
            .or(listen_host)
            .unwrap_or_else(|| "127.0.0.1".to_owned());
        let authority = if host.contains(':') && !host.starts_with('[') {
            format!("[{host}]")
        } else {
            host
        };
        format!(
            "opc.tcp://{authority}:{}{}",
            self.local_addr.port(),
            self.endpoint_path()
        )
    }

    pub fn application_description(&self, endpoint_url: &str) -> ApplicationDescription {
        ApplicationDescription {
            application_uri: UAString::from(self.config.application.application_uri.trim()),
            product_uri: UAString::from(self.config.application.product_uri.trim()),
            application_name: LocalizedText::new("", self.config.application.name.trim()),
            application_type: ApplicationType::DiscoveryServer,
            gateway_server_uri: UAString::null(),
            discovery_profile_uri: UAString::null(),
            discovery_urls: Some(vec![UAString::from(endpoint_url)]),
        }
    }

    pub fn endpoint_description(&self, endpoint_url: &str) -> EndpointDescription {
        EndpointDescription {
            endpoint_url: UAString::from(endpoint_url),
            server: self.application_description(endpoint_url),
            server_certificate: ByteString::null(),
            security_mode: MessageSecurityMode::None,
            security_policy_uri: UAString::from("http://opcfoundation.org/UA/SecurityPolicy#None"),
            user_identity_tokens: Some(vec![opcua::types::UserTokenPolicy::anonymous()]),
            transport_profile_uri: UAString::from(
                "http://opcfoundation.org/UA-Profile/Transport/uatcp-uasc-uabinary",
            ),
            security_level: 0,
        }
    }

    pub fn ttl(&self) -> Option<Duration> {
        let secs = self.config.registry.ttl_secs;
        (secs > 0).then(|| Duration::from_secs(secs))
    }
}

fn is_wildcard_host(host: &str) -> bool {
    matches!(host.trim(), "0.0.0.0" | "::" | "[::]" | "*")
}

fn extract_endpoint_host(url: &str) -> Option<String> {
    let rest = url.strip_prefix("opc.tcp://")?;
    let authority = rest.split('/').next()?;
    if authority.is_empty() {
        return None;
    }
    if let Some(stripped) = authority.strip_prefix('[') {
        return stripped.split(']').next().map(str::to_owned);
    }
    Some(authority.split(':').next().unwrap_or(authority).to_owned())
}

struct ConnectionState {
    hello_endpoint_url: Option<String>,
    channel_id: u32,
    token_id: u32,
    next_sequence: u32,
    sessions: HashSet<NodeId>,
    pending_payloads: HashMap<u32, Vec<u8>>,
}

impl ConnectionState {
    fn new() -> Self {
        Self {
            hello_endpoint_url: None,
            channel_id: 0,
            token_id: 0,
            next_sequence: 1,
            sessions: HashSet::new(),
            pending_payloads: HashMap::new(),
        }
    }

    fn take_sequence(&mut self) -> u32 {
        let sequence = self.next_sequence;
        self.next_sequence = sequence.wrapping_add(1).max(1);
        sequence
    }

    fn request_endpoint_url(&self, request_url: Option<&str>) -> String {
        let from_request = request_url.filter(|url| !url.is_empty());
        from_request
            .or(self.hello_endpoint_url.as_deref())
            .unwrap_or("")
            .to_owned()
    }
}

/// 处理单个客户端 TCP 连接，直到对端关闭、协议失败或 LDS 停服。
pub(crate) async fn handle_connection(
    stream: TcpStream,
    state: Arc<SharedState>,
    cancel: tokio_util::sync::CancellationToken,
) {
    let (mut reader, mut writer) = stream.into_split();
    let mut connection = ConnectionState::new();
    loop {
        let frame = tokio::select! {
            _ = cancel.cancelled() => break,
            frame = read_frame(&mut reader) => match frame {
                Ok(Some(frame)) => frame,
                Ok(None) => break,
                Err(error) => {
                    tracing::debug!("LDS 读取连接帧结束: {error:#}");
                    break;
                }
            },
        };
        match frame.kind() {
            b"HEL" => {
                let hello = match decode_hello(&frame) {
                    Ok(hello) => hello,
                    Err(error) => {
                        tracing::debug!("LDS 解码 HEL 失败: {error:#}");
                        let _ = write_frame(
                            &mut writer,
                            &encode_error(
                                StatusCode::BadTcpMessageTypeInvalid,
                                "invalid HEL message",
                            ),
                        )
                        .await;
                        break;
                    }
                };
                if let Err(error) = handle_hello(&hello, &mut writer).await {
                    tracing::debug!("LDS 处理 HEL 失败: {error:#}");
                    break;
                }
                connection.hello_endpoint_url = Some(hello.endpoint_url.to_string());
            }
            b"OPN" => {
                match handle_open_secure_channel(&frame, &state, &mut connection, &mut writer).await
                {
                    Ok(()) => {}
                    Err(error) => {
                        tracing::debug!("LDS 处理 OPN 失败: {error:#}");
                        let _ = write_frame(
                            &mut writer,
                            &encode_error(
                                StatusCode::BadSecurityPolicyRejected,
                                &format!("{error:#}"),
                            ),
                        )
                        .await;
                        break;
                    }
                }
            }
            b"MSG" => {
                let Some(response) =
                    handle_message(&frame, &state, &mut connection, &mut writer).await
                else {
                    break;
                };
                if let Err(error) = response {
                    tracing::debug!("LDS 处理 MSG 失败: {error:#}");
                    let _ = write_frame(
                        &mut writer,
                        &encode_error(StatusCode::BadTcpMessageTypeInvalid, "invalid message"),
                    )
                    .await;
                    break;
                }
            }
            b"CLO" => break,
            b"ERR" => break,
            _ => {
                let _ = write_frame(
                    &mut writer,
                    &encode_error(StatusCode::BadTcpMessageTypeInvalid, "unknown message type"),
                )
                .await;
                break;
            }
        }
    }
}

async fn handle_hello<W>(hello: &HelloMessage, writer: &mut W) -> Result<()>
where
    W: tokio::io::AsyncWrite + Unpin,
{
    let ack = encode_ack(hello)?;
    write_frame(writer, &ack).await
}

async fn handle_open_secure_channel<W>(
    frame: &RawFrame,
    state: &Arc<SharedState>,
    connection: &mut ConnectionState,
    writer: &mut W,
) -> Result<()>
where
    W: tokio::io::AsyncWrite + Unpin,
{
    let chunk = parse_chunk(frame).context("解析 OPN chunk 失败")?;
    let request = decode_request(&chunk.payload).context("解码 OpenSecureChannelRequest 失败")?;
    let RequestMessage::OpenSecureChannel(request) = request else {
        anyhow::bail!("OPN chunk 中不是 OpenSecureChannelRequest");
    };
    let response = build_open_secure_channel_response(&request, state, connection, &chunk)?;
    let bytes = encode_response(
        &ResponseMessage::from(response),
        MessageChunkType::OpenSecureChannel,
        connection.channel_id,
        connection.token_id,
        chunk.sequence.request_id,
        connection.take_sequence(),
    )?;
    write_frame(writer, &bytes).await
}

fn build_open_secure_channel_response(
    request: &OpenSecureChannelRequest,
    state: &Arc<SharedState>,
    connection: &mut ConnectionState,
    chunk: &ParsedChunk,
) -> Result<OpenSecureChannelResponse> {
    if request.security_mode != MessageSecurityMode::None {
        anyhow::bail!(
            "独立 LDS 只支持 MessageSecurityMode None，收到 {:?}",
            request.security_mode
        );
    }
    match request.request_type {
        SecurityTokenRequestType::Issue => {
            let channel_id = state
                .next_channel_id
                .fetch_add(1, Ordering::SeqCst)
                .wrapping_add(1)
                .max(1);
            connection.channel_id = channel_id;
            connection.token_id = 1;
        }
        SecurityTokenRequestType::Renew => {
            if connection.channel_id == 0 {
                anyhow::bail!("收到 Renew 但连接尚未建立安全通道");
            }
            if chunk.channel_id != 0 && chunk.channel_id != connection.channel_id {
                anyhow::bail!(
                    "Renew 的 channelId {} 与当前连接 {} 不一致",
                    chunk.channel_id,
                    connection.channel_id
                );
            }
            connection.token_id = connection.token_id.wrapping_add(1).max(1);
        }
    }
    let revised_lifetime = if request.requested_lifetime == 0 {
        3_600_000
    } else {
        request.requested_lifetime.min(3_600_000)
    };
    Ok(OpenSecureChannelResponse {
        response_header: ResponseHeader::new_good(&request.request_header),
        server_protocol_version: 0,
        security_token: ChannelSecurityToken {
            channel_id: connection.channel_id,
            token_id: connection.token_id,
            created_at: DateTime::now(),
            revised_lifetime,
        },
        server_nonce: ByteString::null(),
    })
}

/// 处理一条完整的 MSG 请求并写回响应。
///
/// 返回 `None` 表示连接应关闭；`Some(Err(..))` 表示协议层错误（由调用方发 ERR 后关闭）。
async fn handle_message<W>(
    frame: &RawFrame,
    state: &Arc<SharedState>,
    connection: &mut ConnectionState,
    writer: &mut W,
) -> Option<Result<()>>
where
    W: tokio::io::AsyncWrite + Unpin,
{
    let chunk = parse_chunk(frame).ok()?;
    if connection.channel_id == 0 || chunk.channel_id != connection.channel_id {
        return Some(Err(anyhow::anyhow!(
            "MSG channelId {} 与当前连接 {} 不一致",
            chunk.channel_id,
            connection.channel_id
        )));
    }
    if chunk.token_id != Some(connection.token_id) {
        return Some(Err(anyhow::anyhow!(
            "MSG tokenId {:?} 与当前连接 {} 不一致",
            chunk.token_id,
            connection.token_id
        )));
    }
    let request_id = chunk.sequence.request_id;
    if !chunk.is_final {
        connection
            .pending_payloads
            .entry(request_id)
            .or_default()
            .extend_from_slice(&chunk.payload);
        return Some(Ok(()));
    }
    let payload = if let Some(mut pending) = connection.pending_payloads.remove(&request_id) {
        pending.extend_from_slice(&chunk.payload);
        pending
    } else {
        chunk.payload
    };
    let request = match decode_request(&payload) {
        Ok(request) => request,
        Err(error) => {
            tracing::debug!("LDS 解码请求失败: {error:#}");
            return Some(Err(error));
        }
    };
    let response = dispatch_request(&request, state, connection).await;
    let bytes = match encode_response(
        &response,
        MessageChunkType::Message,
        connection.channel_id,
        connection.token_id,
        request_id,
        connection.take_sequence(),
    ) {
        Ok(bytes) => bytes,
        Err(error) => return Some(Err(error)),
    };
    Some(write_frame(writer, &bytes).await)
}

fn service_fault(request_header: &RequestHeader, status: StatusCode) -> ResponseMessage {
    ResponseMessage::from(ServiceFault {
        response_header: ResponseHeader::new_service_result(request_header, status),
    })
}

fn good_header(request_header: &RequestHeader) -> ResponseHeader {
    ResponseHeader::new_good(request_header)
}

async fn dispatch_request(
    request: &RequestMessage,
    state: &Arc<SharedState>,
    connection: &mut ConnectionState,
) -> ResponseMessage {
    let request_header = request.request_header();
    match request {
        RequestMessage::GetEndpoints(request) => {
            ResponseMessage::from(build_get_endpoints_response(request, state, connection))
        }
        RequestMessage::FindServers(request) => {
            let response = build_find_servers_response(request, state, connection).await;
            ResponseMessage::from(response)
        }
        RequestMessage::FindServersOnNetwork(request) => {
            let response = build_find_servers_on_network_response(request, state, connection).await;
            ResponseMessage::from(response)
        }
        RequestMessage::RegisterServer(request) => match register_server(request, state).await {
            Ok(()) => ResponseMessage::from(RegisterServerResponse {
                response_header: good_header(request_header),
            }),
            Err(status) => service_fault(request_header, status),
        },
        RequestMessage::RegisterServer2(request) => match register_server_2(request, state).await {
            Ok(response) => ResponseMessage::from(response),
            Err(status) => service_fault(request_header, status),
        },
        RequestMessage::CreateSession(request) => {
            ResponseMessage::from(create_session(request, state, connection))
        }
        RequestMessage::ActivateSession(request) => {
            if !connection
                .sessions
                .contains(&request_header.authentication_token)
            {
                return service_fault(request_header, StatusCode::BadSessionIdInvalid);
            }
            ResponseMessage::from(activate_session(request))
        }
        RequestMessage::CloseSession(request) => {
            if !connection
                .sessions
                .remove(&request_header.authentication_token)
            {
                return service_fault(request_header, StatusCode::BadSessionIdInvalid);
            }
            ResponseMessage::from(close_session(request))
        }
        RequestMessage::Read(request) => {
            if !connection
                .sessions
                .contains(&request_header.authentication_token)
            {
                return service_fault(request_header, StatusCode::BadSessionIdInvalid);
            }
            ResponseMessage::from(read_nodes(request, state))
        }
        RequestMessage::Cancel(request) => ResponseMessage::from(opcua::types::CancelResponse {
            response_header: good_header(&request.request_header),
            cancel_count: 0,
        }),
        _ => service_fault(request_header, StatusCode::BadServiceUnsupported),
    }
}

fn build_get_endpoints_response(
    request: &GetEndpointsRequest,
    state: &Arc<SharedState>,
    connection: &ConnectionState,
) -> GetEndpointsResponse {
    let base_url = connection.request_endpoint_url(Some(request.endpoint_url.as_ref()));
    let endpoint_url = state.endpoint_url(Some(base_url.as_str()));
    GetEndpointsResponse {
        response_header: good_header(&request.request_header),
        endpoints: Some(vec![state.endpoint_description(&endpoint_url)]),
    }
}

async fn build_find_servers_response(
    request: &FindServersRequest,
    state: &Arc<SharedState>,
    connection: &ConnectionState,
) -> FindServersResponse {
    let base_url = connection.request_endpoint_url(Some(request.endpoint_url.as_ref()));
    let endpoint_url = state.endpoint_url(Some(base_url.as_str()));
    let self_description = state.application_description(&endpoint_url);
    let registry = state.registry.lock().await;
    let servers = registry.find_servers(&self_description, request.server_uris.as_deref());
    FindServersResponse {
        response_header: good_header(&request.request_header),
        servers: Some(servers),
    }
}

async fn build_find_servers_on_network_response(
    request: &FindServersOnNetworkRequest,
    state: &Arc<SharedState>,
    connection: &ConnectionState,
) -> FindServersOnNetworkResponse {
    let _ = connection;
    let registry = state.registry.lock().await;
    let servers = registry.find_servers_on_network(
        request.starting_record_id,
        request.max_records_to_return,
        request.server_capability_filter.as_deref(),
    );
    FindServersOnNetworkResponse {
        response_header: good_header(&request.request_header),
        last_counter_reset_time: registry.last_counter_reset_time(),
        servers: Some(servers),
    }
}

async fn register_server(
    request: &RegisterServerRequest,
    state: &Arc<SharedState>,
) -> Result<(), StatusCode> {
    let mut registry = state.registry.lock().await;
    registry.register(
        request.server.clone(),
        Instant::now(),
        state.ttl(),
        state.config.registry.max_servers,
    )
}

async fn register_server_2(
    request: &RegisterServer2Request,
    state: &Arc<SharedState>,
) -> Result<RegisterServer2Response, StatusCode> {
    register_server(
        &RegisterServerRequest {
            request_header: request.request_header.clone(),
            server: request.server.clone(),
        },
        state,
    )
    .await?;
    let count = request.discovery_configuration.as_ref().map_or(0, Vec::len);
    Ok(RegisterServer2Response {
        response_header: good_header(&request.request_header),
        configuration_results: Some(vec![StatusCode::Good; count]),
        diagnostic_infos: None,
    })
}

fn create_session(
    request: &CreateSessionRequest,
    state: &Arc<SharedState>,
    connection: &mut ConnectionState,
) -> CreateSessionResponse {
    let id = state
        .next_session_id
        .fetch_add(1, Ordering::SeqCst)
        .wrapping_add(1)
        .max(1);
    let session_id = NodeId::new(0, id);
    // 用高位区分 authenticationToken 与 sessionId，避免被猜测复用。
    let authentication_token = NodeId::new(0, 0x8000_0000u32.wrapping_add(id));
    connection.sessions.insert(authentication_token.clone());
    let requested = request.requested_session_timeout;
    let revised_timeout = if requested.is_finite() && requested > 0.0 {
        requested.clamp(1_000.0, 3_600_000.0)
    } else {
        60_000.0
    };
    let base_url = connection.request_endpoint_url(Some(request.endpoint_url.as_ref()));
    let endpoint_url = state.endpoint_url(Some(base_url.as_str()));
    CreateSessionResponse {
        response_header: good_header(&request.request_header),
        session_id,
        authentication_token,
        revised_session_timeout: revised_timeout,
        server_nonce: ByteString::null(),
        server_certificate: ByteString::null(),
        server_endpoints: Some(vec![state.endpoint_description(&endpoint_url)]),
        server_software_certificates: None,
        server_signature: Default::default(),
        max_request_message_size: 16 * 1024 * 1024,
    }
}

fn activate_session(request: &ActivateSessionRequest) -> ActivateSessionResponse {
    ActivateSessionResponse {
        response_header: good_header(&request.request_header),
        server_nonce: ByteString::null(),
        results: Some(Vec::new()),
        diagnostic_infos: None,
    }
}

fn close_session(request: &CloseSessionRequest) -> CloseSessionResponse {
    CloseSessionResponse {
        response_header: good_header(&request.request_header),
    }
}

fn read_nodes(request: &ReadRequest, state: &Arc<SharedState>) -> ReadResponse {
    let results = request
        .nodes_to_read
        .as_ref()
        .map(|nodes| {
            nodes
                .iter()
                .map(|node| read_node_value(&node.node_id, node.attribute_id, state))
                .collect()
        })
        .unwrap_or_default();
    ReadResponse {
        response_header: good_header(&request.request_header),
        results: Some(results),
        diagnostic_infos: None,
    }
}

fn read_node_value(
    node_id: &NodeId,
    attribute_id: u32,
    state: &Arc<SharedState>,
) -> opcua::types::DataValue {
    if attribute_id != AttributeId::Value as u32 {
        return data_value_status(StatusCode::BadAttributeIdInvalid);
    }
    if node_id.namespace != 0 {
        return data_value_status(StatusCode::BadNodeIdUnknown);
    }
    let Some(id) = node_id.as_u32() else {
        return data_value_status(StatusCode::BadNodeIdUnknown);
    };
    match id {
        2254 => {
            // ServerArray：本 LDS 的 ApplicationUri。
            let values = vec![Variant::String(UAString::from(
                state.config.application.application_uri.trim(),
            ))];
            string_array_value(values)
        }
        2255 => {
            // NamespaceArray。
            string_array_value(vec![Variant::String(UAString::from(
                "http://opcfoundation.org/UA/",
            ))])
        }
        2258 => opcua::types::DataValue::new_now(Variant::DateTime(Box::new(DateTime::now()))),
        // ServerStatus.State: 0 = Running
        2259 => opcua::types::DataValue::new_now(Variant::Int32(0)),
        // ServerStatus.ServiceLevel
        2267 => opcua::types::DataValue::new_now(Variant::Byte(255)),
        _ => data_value_status(StatusCode::BadNodeIdUnknown),
    }
}

fn string_array_value(values: Vec<Variant>) -> opcua::types::DataValue {
    match Array::new(VariantScalarTypeId::String, values) {
        Ok(array) => opcua::types::DataValue::new_now(Variant::Array(Box::new(array))),
        Err(_) => data_value_status(StatusCode::BadInternalError),
    }
}

fn data_value_status(status: StatusCode) -> opcua::types::DataValue {
    opcua::types::DataValue {
        status: Some(status),
        ..Default::default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn endpoint_url_prefers_advertised_host() {
        let mut config = comm_config::LdsServiceConfig::default();
        config.server.host = "0.0.0.0".to_owned();
        config.server.port = 4840;
        config.server.advertised_host = Some("192.168.1.20".to_owned());
        let state = SharedState::new(config, "127.0.0.1:4840".parse().unwrap());
        assert_eq!(
            state.endpoint_url(Some("opc.tcp://10.0.0.2:4840/UADiscovery")),
            "opc.tcp://192.168.1.20:4840/UADiscovery"
        );
    }

    #[test]
    fn endpoint_url_uses_request_host_when_wildcard_bind() {
        let config = comm_config::LdsServiceConfig::default();
        let state = SharedState::new(config, "127.0.0.1:4840".parse().unwrap());
        assert_eq!(
            state.endpoint_url(Some("opc.tcp://10.0.0.2:4840/UADiscovery")),
            "opc.tcp://10.0.0.2:4840/UADiscovery"
        );
        assert_eq!(
            state.endpoint_url(None),
            "opc.tcp://127.0.0.1:4840/UADiscovery"
        );
    }
}
