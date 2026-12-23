//! LDS 的最小 OPC UA TCP 帧编解码（SecurityPolicy None）。
//!
//! 复用 `opcua::core` / `opcua::types` 的公开消息与类型编解码，只手工拼装
//! `HEL/ACK/OPN/MSG/CLO` 外层帧与安全头、序列头，避免依赖 async-opcua
//! 未公开的 `SecureChannel` 构造器。

use std::io::Cursor;

use anyhow::{Context, Result, bail};
use opcua::core::comms::message_chunk::{MessageChunkHeader, MessageChunkType, MessageIsFinalType};
use opcua::core::comms::security_header::{
    AsymmetricSecurityHeader, SequenceHeader, SymmetricSecurityHeader,
};
use opcua::core::comms::tcp_types::{
    AcknowledgeMessage, ErrorMessage, HelloMessage, MIN_CHUNK_SIZE,
};
use opcua::core::{Message, RequestMessage, ResponseMessage};
use opcua::types::{
    BinaryDecodable, BinaryEncodable, ContextOwned, DecodingOptions, NodeId, SimpleBinaryDecodable,
    SimpleBinaryEncodable, StatusCode,
};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

/// 单帧上限（16 MiB），防止对端声明超大消息拖垮内存。
pub const MAX_FRAME_SIZE: usize = 16 * 1024 * 1024;
/// ACK 协商的缓冲区上限。
const MAX_BUFFER_SIZE: u32 = 64 * 1024;
/// ACK 协商的最大 chunk 数。
const MAX_CHUNK_COUNT: u32 = 256;
/// 端点 URL 长度上限（与 OPC UA 规范一致）。
const MAX_ENDPOINT_URL_LEN: usize = 4096;

/// 一条完整的 TCP 帧（包含 8 字节消息头和消息体）。
#[derive(Debug, Clone)]
pub struct RawFrame {
    pub bytes: Vec<u8>,
}

impl RawFrame {
    /// 帧类型三元组，例如 `HEL` / `ACK` / `OPN` / `MSG` / `CLO`。
    pub fn kind(&self) -> &[u8] {
        &self.bytes[..3]
    }

    /// chunk 标志字节（`F` / `C` / `A`），非 chunk 帧返回 `None`。
    pub fn chunk_flag(&self) -> Option<u8> {
        (self.bytes.len() >= 4).then_some(self.bytes[3])
    }
}

/// 解析后的 chunk：头部、序列头与业务负载。
#[derive(Debug, Clone)]
pub struct ParsedChunk {
    pub chunk_type: MessageChunkType,
    pub channel_id: u32,
    pub token_id: Option<u32>,
    pub sequence: SequenceHeader,
    pub payload: Vec<u8>,
    pub is_final: bool,
}

/// 读取一条完整帧；对端在帧边界前正常关闭时返回 `None`。
pub async fn read_frame<R>(reader: &mut R) -> Result<Option<RawFrame>>
where
    R: AsyncRead + Unpin,
{
    let mut prefix = [0u8; 4];
    let mut filled = 0;
    while filled < prefix.len() {
        let read = reader
            .read(&mut prefix[filled..])
            .await
            .context("读取 OPC UA TCP 帧头失败")?;
        if read == 0 {
            if filled == 0 {
                return Ok(None);
            }
            bail!("连接在帧头中途关闭");
        }
        filled += read;
    }
    let mut size_buf = [0u8; 4];
    reader
        .read_exact(&mut size_buf)
        .await
        .context("读取 OPC UA TCP 帧长度失败")?;
    let size = u32::from_le_bytes(size_buf) as usize;
    if !(8..=MAX_FRAME_SIZE).contains(&size) {
        bail!("OPC UA TCP 帧长度非法: {size}（允许 8..={MAX_FRAME_SIZE}）");
    }
    let mut bytes = Vec::with_capacity(size);
    bytes.extend_from_slice(&prefix);
    bytes.extend_from_slice(&size_buf);
    let rest = size - 8;
    if rest > 0 {
        let start = bytes.len();
        bytes.resize(size, 0);
        reader
            .read_exact(&mut bytes[start..])
            .await
            .context("读取 OPC UA TCP 帧体失败")?;
    }
    Ok(Some(RawFrame { bytes }))
}

/// 解码 HEL。
pub fn decode_hello(frame: &RawFrame) -> Result<HelloMessage> {
    let options = DecodingOptions::default();
    let mut cursor = Cursor::new(frame.bytes.as_slice());
    let hello = <HelloMessage as SimpleBinaryDecodable>::decode(&mut cursor, &options)
        .context("解码 HEL 失败")?;
    if !hello.is_endpoint_valid_length() {
        bail!("HEL endpointUrl 缺失或超过 {MAX_ENDPOINT_URL_LEN} 字节");
    }
    Ok(hello)
}

fn clamp_buffer(value: u32) -> u32 {
    if value == 0 {
        MAX_BUFFER_SIZE
    } else {
        value.clamp(MIN_CHUNK_SIZE as u32, MAX_BUFFER_SIZE)
    }
}

/// 生成与客户端能力对齐的 ACK 帧字节。
pub fn encode_ack(hello: &HelloMessage) -> Result<Vec<u8>> {
    let receive_buffer_size = clamp_buffer(hello.send_buffer_size);
    let send_buffer_size = clamp_buffer(hello.receive_buffer_size);
    let max_message_size = if hello.max_message_size == 0 {
        MAX_FRAME_SIZE as u32
    } else {
        hello.max_message_size.min(MAX_FRAME_SIZE as u32)
    };
    let max_chunk_count = if hello.max_chunk_count == 0 {
        MAX_CHUNK_COUNT
    } else {
        hello.max_chunk_count.min(MAX_CHUNK_COUNT)
    };
    let ack = AcknowledgeMessage::new(
        0,
        receive_buffer_size,
        send_buffer_size,
        max_message_size,
        max_chunk_count,
    );
    let mut bytes = Vec::new();
    SimpleBinaryEncodable::encode(&ack, &mut bytes).context("编码 ACK 失败")?;
    Ok(bytes)
}

/// 编码 ERR 帧字节。
pub fn encode_error(status: StatusCode, reason: &str) -> Vec<u8> {
    let error = ErrorMessage::new(status, reason);
    let mut bytes = Vec::new();
    let _ = SimpleBinaryEncodable::encode(&error, &mut bytes);
    bytes
}

/// 写出一条完整帧。
pub async fn write_frame<W>(writer: &mut W, bytes: &[u8]) -> Result<()>
where
    W: AsyncWrite + Unpin,
{
    writer.write_all(bytes).await.context("写出帧失败")?;
    writer.flush().await.context("刷新帧失败")
}

/// 解析 OPN / MSG / CLO chunk。
pub fn parse_chunk(frame: &RawFrame) -> Result<ParsedChunk> {
    let options = DecodingOptions::default();
    let mut cursor = Cursor::new(frame.bytes.as_slice());
    let header = <MessageChunkHeader as SimpleBinaryDecodable>::decode(&mut cursor, &options)
        .context("解码 chunk 头失败")?;
    let token_id = match header.message_type {
        MessageChunkType::OpenSecureChannel => {
            let header =
                <AsymmetricSecurityHeader as SimpleBinaryDecodable>::decode(&mut cursor, &options)
                    .context("解码非对称安全头失败")?;
            let policy = header.security_policy_uri.as_ref();
            if policy != "http://opcfoundation.org/UA/SecurityPolicy#None" {
                bail!("独立 LDS 只接受 SecurityPolicy None，收到: {policy}");
            }
            None
        }
        MessageChunkType::Message | MessageChunkType::CloseSecureChannel => {
            let header =
                <SymmetricSecurityHeader as SimpleBinaryDecodable>::decode(&mut cursor, &options)
                    .context("解码对称安全头失败")?;
            Some(header.token_id)
        }
    };
    let sequence = <SequenceHeader as SimpleBinaryDecodable>::decode(&mut cursor, &options)
        .context("解码序列头失败")?;
    let offset = cursor.position() as usize;
    if offset > frame.bytes.len() {
        bail!("chunk 头部长度超过帧长度");
    }
    Ok(ParsedChunk {
        chunk_type: header.message_type,
        channel_id: header.secure_channel_id,
        token_id,
        sequence,
        payload: frame.bytes[offset..].to_vec(),
        is_final: header.is_final == MessageIsFinalType::Final,
    })
}

/// 从 chunk 负载中解码 `RequestMessage`（NodeId + 按 ObjectId 分派）。
pub fn decode_request(payload: &[u8]) -> Result<RequestMessage> {
    let ctx_owned = ContextOwned::default();
    let ctx = ctx_owned.context();
    let mut cursor = Cursor::new(payload);
    let node_id = <NodeId as BinaryDecodable>::decode(&mut cursor, &ctx)
        .context("解码请求类型 NodeId 失败")?;
    let object_id = node_id
        .as_object_id()
        .map_err(|error| anyhow::anyhow!("请求类型 NodeId 不是 ObjectId: {error}"))?;
    RequestMessage::decode_by_object_id(&mut cursor, object_id, &ctx)
        .context("解码 RequestMessage 失败")
}

/// 把响应编码为单个 chunk 帧。
pub fn encode_response(
    response: &ResponseMessage,
    chunk_type: MessageChunkType,
    channel_id: u32,
    token_id: u32,
    request_id: u32,
    sequence_number: u32,
) -> Result<Vec<u8>> {
    let ctx_owned = ContextOwned::default();
    let ctx = ctx_owned.context();
    let mut payload = Vec::new();
    // 消息体前缀是响应类型的 NodeId（ObjectId 编码），随后才是响应体。
    let type_id = response.type_id();
    BinaryEncodable::encode(&type_id, &mut payload, &ctx).context("编码响应类型 NodeId 失败")?;
    BinaryEncodable::encode(response, &mut payload, &ctx).context("编码 ResponseMessage 失败")?;
    let mut body = Vec::new();
    match chunk_type {
        MessageChunkType::OpenSecureChannel => {
            SimpleBinaryEncodable::encode(&AsymmetricSecurityHeader::none(), &mut body)
                .context("编码非对称安全头失败")?;
        }
        MessageChunkType::Message | MessageChunkType::CloseSecureChannel => {
            SimpleBinaryEncodable::encode(&SymmetricSecurityHeader { token_id }, &mut body)
                .context("编码对称安全头失败")?;
        }
    }
    SimpleBinaryEncodable::encode(
        &SequenceHeader {
            sequence_number,
            request_id,
        },
        &mut body,
    )
    .context("编码序列头失败")?;
    body.extend_from_slice(&payload);
    let message_size = u32::try_from(12 + body.len()).context("响应消息过大")?;
    let header = MessageChunkHeader {
        message_type: chunk_type,
        is_final: MessageIsFinalType::Final,
        message_size,
        secure_channel_id: channel_id,
    };
    let mut bytes = Vec::with_capacity(message_size as usize);
    SimpleBinaryEncodable::encode(&header, &mut bytes).context("编码 chunk 头失败")?;
    bytes.extend_from_slice(&body);
    Ok(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;
    use opcua::core::comms::tcp_types::MessageType;
    use opcua::types::{RequestHeader, ResponseHeader};

    #[test]
    fn hello_ack_roundtrip() {
        let hello = HelloMessage::new(
            "opc.tcp://127.0.0.1:4840/UADiscovery",
            MIN_CHUNK_SIZE,
            MIN_CHUNK_SIZE,
            0,
            0,
        );
        let mut frame = Vec::new();
        SimpleBinaryEncodable::encode(&hello, &mut frame).unwrap();
        let raw = RawFrame { bytes: frame };
        assert_eq!(raw.kind(), b"HEL");
        let decoded = decode_hello(&raw).unwrap();
        assert_eq!(
            decoded.endpoint_url.as_ref(),
            "opc.tcp://127.0.0.1:4840/UADiscovery"
        );
        let ack = encode_ack(&decoded).unwrap();
        assert_eq!(&ack[..3], b"ACK");
        let mut cursor = Cursor::new(ack.as_slice());
        let ack = <AcknowledgeMessage as SimpleBinaryDecodable>::decode(
            &mut cursor,
            &DecodingOptions::default(),
        )
        .unwrap();
        assert_eq!(ack.receive_buffer_size, MIN_CHUNK_SIZE as u32);
        assert_eq!(ack.send_buffer_size, MIN_CHUNK_SIZE as u32);
        let _ = MessageType::Hello;
    }

    #[test]
    fn response_chunk_roundtrip() {
        let request_header = RequestHeader::default();
        let response = ResponseMessage::from(opcua::types::FindServersResponse {
            response_header: ResponseHeader::new_good(&request_header),
            servers: None,
        });
        let bytes = encode_response(&response, MessageChunkType::Message, 7, 1, 42, 1).unwrap();
        let raw = RawFrame { bytes };
        let chunk = parse_chunk(&raw).unwrap();
        assert_eq!(chunk.chunk_type, MessageChunkType::Message);
        assert_eq!(chunk.channel_id, 7);
        assert_eq!(chunk.token_id, Some(1));
        assert_eq!(chunk.sequence.request_id, 42);
        assert_eq!(chunk.sequence.sequence_number, 1);
    }
}
