//! 最小 MQTT 3.1.1 broker，仅用于测试。
//!
//! 只实现桥接需要的报文：CONNECT/CONNACK、SUBSCRIBE/SUBACK、
//! PUBLISH（QoS 0/1 入站 + QoS 0 出站）、PINGREQ/PINGRESP、DISCONNECT。
//! 不支持 retain、遗嘱、QoS 2；CONNECT 只解析用户名/密码用于断言鉴权字段，
//! 不做真正的准入控制——测试要验证的是桥接行为，不是 broker 兼容性。
//!
//! 为什么不引 `rumqttd`：它会把 CI 的编译时间和依赖面显著拉大，而这里只需要
//! 「能收发一条消息」。这个实现约 200 行，行为可控。

use std::net::SocketAddr;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{broadcast, mpsc};

/// 客户端 CONNECT 里带的鉴权字段。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ConnectCredentials {
    pub username: Option<String>,
    pub password: Option<String>,
}

/// 测试侧持有的 broker 句柄。
pub struct BrokerHandle {
    pub addr: SocketAddr,
    /// 客户端发上来的 publish：`(topic, payload)`。
    pub received: mpsc::UnboundedReceiver<(String, Vec<u8>)>,
    /// 往所有已订阅连接推一条 publish。
    pub inject: broadcast::Sender<(String, Vec<u8>)>,
    /// 已建立的连接数，用于确认客户端真的连上了。
    pub connections: Arc<AtomicUsize>,
    /// 最近一次 CONNECT 的鉴权字段。
    pub credentials: Arc<Mutex<Option<ConnectCredentials>>>,
}

impl BrokerHandle {
    pub async fn next_received(
        &mut self,
        timeout: std::time::Duration,
    ) -> Option<(String, Vec<u8>)> {
        tokio::time::timeout(timeout, self.received.recv())
            .await
            .ok()
            .flatten()
    }
}

pub async fn spawn_broker() -> BrokerHandle {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("绑定测试端口");
    let addr = listener.local_addr().expect("读取端口");
    let (received_tx, received) = mpsc::unbounded_channel();
    let (inject, _) = broadcast::channel(64);
    let connections = Arc::new(AtomicUsize::new(0));
    let credentials = Arc::new(Mutex::new(None));

    let task_inject = inject.clone();
    let task_connections = Arc::clone(&connections);
    let task_credentials = Arc::clone(&credentials);
    tokio::spawn(async move {
        loop {
            let Ok((stream, _)) = listener.accept().await else {
                break;
            };
            task_connections.fetch_add(1, Ordering::Relaxed);
            let received = received_tx.clone();
            let inject = task_inject.subscribe();
            tokio::spawn(session(
                stream,
                received,
                inject,
                task_inject.clone(),
                Arc::clone(&task_credentials),
            ));
        }
    });

    BrokerHandle {
        addr,
        received,
        inject,
        connections,
        credentials,
    }
}

struct Session {
    stream: TcpStream,
    subscriptions: Vec<String>,
    echo: broadcast::Sender<(String, Vec<u8>)>,
    credentials: Arc<Mutex<Option<ConnectCredentials>>>,
}

async fn session(
    stream: TcpStream,
    received: mpsc::UnboundedSender<(String, Vec<u8>)>,
    mut inject: broadcast::Receiver<(String, Vec<u8>)>,
    echo: broadcast::Sender<(String, Vec<u8>)>,
    credentials: Arc<Mutex<Option<ConnectCredentials>>>,
) {
    let mut session = Session {
        stream,
        subscriptions: Vec::new(),
        echo,
        credentials,
    };

    loop {
        let mut packet = PacketReader::new();
        tokio::select! {
            result = read_packet(&mut session.stream, &mut packet) => {
                if result.is_err() {
                    return;
                }
                match packet.kind() {
                    0x10 => {
                        // CONNECT → CONNACK（session present = false，返回码 0）
                        if let Some(found) = parse_connect_credentials(&packet.body) {
                            *session.credentials.lock().unwrap() = Some(found);
                        }
                        if session.write(&[0x20, 0x02, 0x00, 0x00]).await.is_err() {
                            return;
                        }
                    }
                    0x82 => {
                        // SUBSCRIBE → SUBACK，授予 QoS 1
                        let packet_id = packet.u16_at(0);
                        let mut topics = Vec::new();
                        let mut offset = 2;
                        while offset + 2 <= packet.body.len() {
                            let len = u16::from_be_bytes([packet.body[offset], packet.body[offset + 1]]) as usize;
                            offset += 2;
                            if offset + len > packet.body.len() {
                                break;
                            }
                            topics.push(String::from_utf8_lossy(&packet.body[offset..offset + len]).into_owned());
                            offset += len + 1; // 跳过 requested QoS
                        }
                        let mut grant: Vec<u8> = vec![0x90, (2 + topics.len()) as u8, packet_id[0], packet_id[1]];
                        grant.extend(std::iter::repeat_n(0x01, topics.len()));
                        session.subscriptions.extend(topics);
                        if session.write(&grant).await.is_err() {
                            return;
                        }
                    }
                    0x30 | 0x32 | 0x34 => {
                        // 入站 PUBLISH（QoS 0/1/2）
                        let qos = (packet.kind() >> 1) & 0x03;
                        let Some(parsed) = parse_publish(&packet.body, qos) else {
                            return;
                        };
                        let (topic, payload, packet_id) = parsed;
                        let _ = received.send((topic.clone(), payload.to_vec()));
                        let _ = session.echo.send((topic, payload.to_vec()));
                        if let Some(id) = packet_id
                            && session.write(&[0x40, 0x02, id[0], id[1]]).await.is_err()
                        {
                            return;
                        }
                    }
                    0xc0 => {
                        // PINGREQ → PINGRESP
                        if session.write(&[0xd0, 0x00]).await.is_err() {
                            return;
                        }
                    }
                    0xe0 => return, // DISCONNECT
                    other => {
                        eprintln!("[broker] 忽略未支持报文 0x{other:02x}");
                    }
                }
            }
            message = inject.recv() => {
                let Ok((topic, payload)) = message else {
                    return;
                };
                if session.matches(&topic) && session.send_publish(&topic, &payload).await.is_err() {
                    return;
                }
            }
        }
    }
}

impl Session {
    async fn write(&mut self, bytes: &[u8]) -> std::io::Result<()> {
        self.stream.write_all(bytes).await
    }

    fn matches(&self, topic: &str) -> bool {
        self.subscriptions
            .iter()
            .any(|filter| topic_matches(filter, topic))
    }

    async fn send_publish(&mut self, topic: &str, payload: &[u8]) -> std::io::Result<()> {
        let mut body = Vec::with_capacity(2 + topic.len() + payload.len());
        body.extend_from_slice(&(topic.len() as u16).to_be_bytes());
        body.extend_from_slice(topic.as_bytes());
        body.extend_from_slice(payload);

        let mut packet = vec![0x30];
        let mut len = body.len();
        loop {
            let mut byte = (len % 128) as u8;
            len /= 128;
            if len > 0 {
                byte |= 0x80;
            }
            packet.push(byte);
            if len == 0 {
                break;
            }
        }
        packet.extend_from_slice(&body);
        self.write(&packet).await
    }
}

/// MQTT 单层通配 `+` 匹配。
fn topic_matches(filter: &str, topic: &str) -> bool {
    let filter_parts: Vec<&str> = filter.split('/').collect();
    let topic_parts: Vec<&str> = topic.split('/').collect();
    if filter_parts.len() != topic_parts.len() {
        return false;
    }
    filter_parts
        .iter()
        .zip(topic_parts.iter())
        .all(|(filter, topic)| filter == &"+" || filter == topic)
}

type IncomingPublish<'a> = (String, &'a [u8], Option<[u8; 2]>);

fn parse_publish(body: &[u8], qos: u8) -> Option<IncomingPublish<'_>> {
    if body.len() < 2 {
        return None;
    }
    let len = u16::from_be_bytes([body[0], body[1]]) as usize;
    if body.len() < 2 + len {
        return None;
    }
    let topic = String::from_utf8_lossy(&body[2..2 + len]).into_owned();
    let mut offset = 2 + len;
    let packet_id = if qos > 0 {
        let id = [
            body.get(offset).copied().unwrap_or(0),
            body.get(offset + 1).copied().unwrap_or(0),
        ];
        offset += 2;
        Some(id)
    } else {
        None
    };
    body.get(offset..)
        .map(|payload| (topic, payload, packet_id))
}

struct PacketReader {
    kind: u8,
    body: Vec<u8>,
}

impl PacketReader {
    fn new() -> Self {
        Self {
            kind: 0,
            body: Vec::new(),
        }
    }

    fn kind(&self) -> u8 {
        self.kind
    }

    fn u16_at(&self, offset: usize) -> [u8; 2] {
        [
            self.body.get(offset).copied().unwrap_or(0),
            self.body.get(offset + 1).copied().unwrap_or(0),
        ]
    }
}

async fn read_packet(stream: &mut TcpStream, packet: &mut PacketReader) -> std::io::Result<()> {
    let kind = stream.read_u8().await?;
    packet.kind = kind;

    let mut length = 0usize;
    let mut multiplier = 1usize;
    loop {
        let byte = stream.read_u8().await?;
        length += ((byte & 0x7f) as usize) * multiplier;
        if byte & 0x80 == 0 {
            break;
        }
        multiplier *= 128;
        if multiplier > 128 * 128 * 128 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "变长头部过长",
            ));
        }
    }

    packet.body.clear();
    packet.body.resize(length, 0);
    stream.read_exact(&mut packet.body).await?;
    Ok(())
}

/// 从 CONNECT 可变头 + 载荷里取用户名/密码。
///
/// 布局：协议名(len+str)、level(1)、flags(1)、keepalive(2)、
/// client_id(len+str)、[遗嘱 topic+payload]、[username]、[password]。
fn parse_connect_credentials(body: &[u8]) -> Option<ConnectCredentials> {
    let mut offset = 0;
    let protocol_len = usize::from(u16::from_be_bytes([
        *body.get(offset)?,
        *body.get(offset + 1)?,
    ]));
    offset += 2 + protocol_len;
    offset += 1; // protocol level
    let flags = *body.get(offset)?;
    offset += 2; // flags + keepalive 高字节
    offset += 1; // keepalive 低字节

    let read_string = |body: &[u8], offset: &mut usize| -> Option<String> {
        let len = usize::from(u16::from_be_bytes([
            *body.get(*offset)?,
            *body.get(*offset + 1)?,
        ]));
        *offset += 2;
        let bytes = body.get(*offset..*offset + len)?;
        *offset += len;
        Some(String::from_utf8_lossy(bytes).into_owned())
    };

    let _client_id = read_string(body, &mut offset)?;
    if flags & 0x04 != 0 {
        let _will_topic = read_string(body, &mut offset)?;
        let _will_payload = read_string(body, &mut offset)?;
    }
    let username = if flags & 0x80 != 0 {
        Some(read_string(body, &mut offset)?)
    } else {
        None
    };
    let password = if flags & 0x40 != 0 {
        Some(read_string(body, &mut offset)?)
    } else {
        None
    };
    Some(ConnectCredentials { username, password })
}
