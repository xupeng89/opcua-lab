//! 网络中断故障注入：客户端经可控 TCP 代理连接服务端，代理在 OPC UA TCP 分块上做
//! 客户端/服务端端口等长改写，随后切断已有连接并短暂拒绝新连接，验证 ManagedConnection
//! 能检测链路中断、自动重连并恢复订阅推送。

use std::{
    collections::HashMap,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use comm_config::OpcuaConfig;
use comm_core::{PointQuality, PointStore, PointValue};
use comm_opcua::{
    managed::{ConnectionEvent, ManagedConnection, run_managed_connection},
    reliability::ReliabilitySettings,
    security::SecuritySettings,
    server::{start_server_instance, sync_points_to_store},
};
use comm_points::PointsConfig;
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    sync::{broadcast, mpsc},
};
use tokio_util::sync::CancellationToken;

/// 选两个十进制位数相同的空闲端口：代理做等长字节替换时不能改变 OPC UA 消息长度。
fn free_rewritable_ports() -> (u16, u16) {
    for _ in 0..64 {
        let first = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let second = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let a = first.local_addr().unwrap().port();
        let b = second.local_addr().unwrap().port();
        if a != b && a.to_string().len() == b.to_string().len() {
            drop(first);
            drop(second);
            return (a, b);
        }
    }
    panic!("找不到位数相同的两个空闲端口");
}

fn points() -> PointsConfig {
    toml::from_str(
        r#"
[[objects]]
id = "plant"
browse_name = "Plant"
display_name = "Plant"

[[points]]
id = "temp"
parent = "plant"
browse_name = "Temperature"
display_name = "Temperature"
data_type = "double"
initial_value = 20.5
access = "read_write"
"#,
    )
    .unwrap()
}

fn config(port: u16) -> OpcuaConfig {
    OpcuaConfig {
        endpoint: format!("opc.tcp://127.0.0.1:{port}/opcua-lab"),
        application_uri: "urn:opcua-lab:network-recovery-test".to_owned(),
        namespace_uris: vec!["urn:opcua-lab:test".to_owned()],
        namespace_aliases: HashMap::new(),
        security_policy: "None".to_owned(),
        security_mode: "None".to_owned(),
        subscription: None,
        reliability: None,
        security: None,
        discovery: None,
        events: None,
        lds_server: None,
        mapping_cache_path: None,
    }
}

/// 在完整 OPC UA TCP 分块缓冲中做原地等长替换。
fn replace_bytes_in_place(buffer: &mut [u8], needle: &[u8], replacement: &[u8]) {
    debug_assert_eq!(needle.len(), replacement.len());
    let mut index = 0;
    while index + needle.len() <= buffer.len() {
        if &buffer[index..index + needle.len()] == needle {
            buffer[index..index + needle.len()].copy_from_slice(replacement);
            index += needle.len();
        } else {
            index += 1;
        }
    }
}

/// 按 OPC UA TCP 分块帧（8 字节头 + message size）攒完整块再转发并做等长端口替换，
/// 避免尾部保留字节导致响应卡住，也避免端口字符串跨 read 边界被漏改。
async fn pump_with_rewrite<R, W>(
    mut reader: R,
    mut writer: W,
    needle: Vec<u8>,
    replacement: Vec<u8>,
) where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    const MAX_CHUNK_SIZE: usize = 64 * 1024 * 1024;
    let mut buffer = [0u8; 8192];
    let mut pending: Vec<u8> = Vec::new();
    loop {
        match reader.read(&mut buffer).await {
            Ok(0) | Err(_) => break,
            Ok(read) => {
                pending.extend_from_slice(&buffer[..read]);
                loop {
                    if pending.len() < 8 {
                        break;
                    }
                    let size = u32::from_le_bytes(pending[4..8].try_into().unwrap()) as usize;
                    if !(8..=MAX_CHUNK_SIZE).contains(&size) {
                        // 非 OPC UA 帧时退化为原样转发，避免代理自身死循环。
                        let rest = std::mem::take(&mut pending);
                        if writer.write_all(&rest).await.is_err() {
                            return;
                        }
                        break;
                    }
                    if pending.len() < size {
                        break;
                    }
                    let mut chunk: Vec<u8> = pending.drain(..size).collect();
                    replace_bytes_in_place(&mut chunk, &needle, &replacement);
                    if writer.write_all(&chunk).await.is_err() {
                        return;
                    }
                }
            }
        }
    }
    if !pending.is_empty() {
        let _ = writer.write_all(&pending).await;
    }
    let _ = writer.shutdown().await;
}

struct FaultyProxy {
    paused: Arc<AtomicBool>,
    cut_tx: broadcast::Sender<()>,
    shutdown: CancellationToken,
}

impl FaultyProxy {
    async fn start(proxy_port: u16, target_port: u16) -> Self {
        let listener = std::net::TcpListener::bind(("127.0.0.1", proxy_port)).unwrap();
        listener.set_nonblocking(true).unwrap();
        let listener = TcpListener::from_std(listener).unwrap();
        let paused = Arc::new(AtomicBool::new(false));
        let (cut_tx, _) = broadcast::channel(8);
        let shutdown = CancellationToken::new();
        let accept_paused = Arc::clone(&paused);
        let accept_cut = cut_tx.clone();
        let accept_shutdown = shutdown.clone();
        let server_port_needle = format!(":{target_port}");
        let proxy_port_replacement = format!(":{proxy_port}");
        tokio::spawn(async move {
            loop {
                tokio::select! {
                    _ = accept_shutdown.cancelled() => break,
                    accepted = listener.accept() => {
                        let Ok((inbound, _)) = accepted else { break };
                        if accept_paused.load(Ordering::SeqCst) {
                            // 模拟网络中断期间连接失败：接受后立即关闭。
                            drop(inbound);
                            continue;
                        }
                        let mut cut_rx = accept_cut.subscribe();
                        let needle = server_port_needle.as_bytes().to_vec();
                        let replacement = proxy_port_replacement.as_bytes().to_vec();
                        tokio::spawn(async move {
                            let Ok(outbound) = TcpStream::connect(("127.0.0.1", target_port)).await else {
                                return;
                            };
                            let _ = inbound.set_nodelay(true);
                            let _ = outbound.set_nodelay(true);
                            let (client_read, client_write) = inbound.into_split();
                            let (server_read, server_write) = outbound.into_split();
                            // 客户端看到的端点端口是代理端口；服务端校验端点 URL 端口，所以两个方向都做等长还原/改写。
                            let client_to_server = pump_with_rewrite(
                                client_read,
                                server_write,
                                replacement.clone(),
                                needle.clone(),
                            );
                            let server_to_client = pump_with_rewrite(
                                server_read,
                                client_write,
                                needle,
                                replacement,
                            );

                            tokio::select! {
                                _ = async {
                                    tokio::join!(client_to_server, server_to_client);
                                } => {}
                                _ = cut_rx.recv() => {}
                            }
                            // 离开作用域即关闭两端 socket，客户端会看到链路中断。
                        });
                    }
                }
            }
        });
        Self {
            paused,
            cut_tx,
            shutdown,
        }
    }

    fn pause_and_cut(&self) {
        self.paused.store(true, Ordering::SeqCst);
        let _ = self.cut_tx.send(());
    }

    fn resume(&self) {
        self.paused.store(false, Ordering::SeqCst);
    }

    fn stop(&self) {
        self.paused.store(false, Ordering::SeqCst);
        let _ = self.cut_tx.send(());
        self.shutdown.cancel();
    }
}

async fn wait_for_update(
    rx: &mut mpsc::Receiver<ConnectionEvent>,
    expected: &str,
    deadline: tokio::time::Instant,
) {
    loop {
        let event = tokio::time::timeout_at(deadline, rx.recv())
            .await
            .unwrap_or_else(|_| panic!("等待订阅值 {expected} 超时"))
            .expect("事件通道关闭");
        if let ConnectionEvent::PointUpdate { update, .. } = event
            && update.value.as_deref() == Some(expected)
        {
            return;
        }
    }
}

#[tokio::test]
async fn managed_connection_recovers_after_network_cut() {
    let (server_port, proxy_port) = free_rewritable_ports();
    let server_config = config(server_port);
    let points = points();
    let store = PointStore::new(64);
    sync_points_to_store(&store, &points).unwrap();
    let cancel = CancellationToken::new();
    let server =
        start_server_instance(&server_config, &points, store.clone(), cancel.child_token())
            .await
            .expect("start server");
    tokio::time::sleep(Duration::from_millis(300)).await;

    let proxy = FaultyProxy::start(proxy_port, server_port).await;
    let client_config = config(proxy_port);
    let security = SecuritySettings::from_config(&client_config).unwrap();
    let reliability = ReliabilitySettings {
        connect_timeout: Duration::from_secs(1),
        probe_timeout: Duration::from_millis(300),
        heartbeat_interval: Duration::from_millis(200),
        heartbeat_timeout: Duration::from_millis(300),
        max_heartbeat_failures: 2,
        stale_after: Default::default(),
        session_recovery: Duration::from_secs(5),
    };
    let connection = ManagedConnection {
        id: "proxy".to_owned(),
        endpoint: client_config.endpoint.clone(),
        namespace_uris: client_config.namespace_uris.clone(),
        namespace_aliases: HashMap::new(),
        subscription: Default::default(),
        reliability,
        security,
        discovery: None,
    };
    let (tx, mut rx) = mpsc::channel(1024);
    let task = tokio::spawn(run_managed_connection(connection, tx));

    // 阶段一：经代理建立连接并收到首次订阅推送。
    let mut connected = 0u32;
    let mut saw_loss = false;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while connected == 0 {
        let event = tokio::time::timeout_at(deadline, rx.recv())
            .await
            .expect("等待首次 Connected 超时")
            .expect("事件通道关闭");
        if matches!(event, ConnectionEvent::Connected { .. }) {
            connected += 1;
        }
    }
    let _ = store.update_with_quality_at(
        "temp",
        PointValue::Double(22.5),
        PointQuality::Good,
        Some(std::time::SystemTime::now()),
    );
    wait_for_update(
        &mut rx,
        "22.5",
        tokio::time::Instant::now() + Duration::from_secs(3),
    )
    .await;

    // 阶段二：代理切断链路并在 900ms 内拒绝新建连接，模拟短时网络中断。
    proxy.pause_and_cut();
    tokio::time::sleep(Duration::from_millis(900)).await;
    proxy.resume();

    // 阶段三：等待连接恢复（内部会话恢复或外层重连均可），随后验证订阅仍有效。
    let deadline = tokio::time::Instant::now() + Duration::from_secs(15);
    while connected < 2 {
        let event = tokio::time::timeout_at(deadline, rx.recv())
            .await
            .expect("等待网络恢复后的 Connected 超时")
            .expect("事件通道关闭");
        match event {
            ConnectionEvent::Connected { .. } => connected += 1,
            ConnectionEvent::Disconnected { .. } | ConnectionEvent::Recovering { .. } => {
                saw_loss = true;
            }
            _ => {}
        }
    }
    assert!(
        saw_loss,
        "网络中断后应至少观察到 Disconnected 或 Recovering 事件"
    );
    assert!(connected >= 2, "网络恢复后应至少完成两次 Connected");

    // 阶段四：断线期间可能丢弃少量在途通知，因此连续写入不同数值，直到收到任意一次重连后的推送。
    let update_deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    let mut received_post_recovery = false;
    for attempt in 0..20u32 {
        let value = 66.5 + f64::from(attempt) * 0.1;
        let _ = store.update_with_quality_at(
            "temp",
            PointValue::Double(value),
            PointQuality::Good,
            Some(std::time::SystemTime::now()),
        );
        let step = (tokio::time::Instant::now() + Duration::from_millis(350)).min(update_deadline);
        while tokio::time::Instant::now() < step {
            match tokio::time::timeout_at(step, rx.recv()).await {
                Ok(Some(ConnectionEvent::PointUpdate { update, .. }))
                    if update.quality == PointQuality::Good
                        && update
                            .value
                            .as_deref()
                            .and_then(|raw| raw.parse::<f64>().ok())
                            .is_some_and(|got| got >= 66.5) =>
                {
                    received_post_recovery = true;
                    break;
                }
                Ok(Some(_)) => continue,
                Ok(None) => panic!("事件通道关闭"),
                Err(_) => break,
            }
        }
        if received_post_recovery {
            break;
        }
    }
    assert!(received_post_recovery, "重连后等待订阅推送超时");

    // 订阅通道恢复后，再写一个稳定终值并断言能收到精确值。
    let _ = store.update_with_quality_at(
        "temp",
        PointValue::Double(88.5),
        PointQuality::Good,
        Some(std::time::SystemTime::now()),
    );
    wait_for_update(
        &mut rx,
        "88.5",
        tokio::time::Instant::now() + Duration::from_secs(4),
    )
    .await;
    task.abort();
    let _ = task.await;
    proxy.stop();
    server.shutdown().await.expect("shutdown server");
}

/// 长网络分区 + 连续短断链：分区 6s 超过会话恢复窗口，随后再做 2 轮 500ms 断链抖动，
/// 验证 ManagedConnection 持续重连并恢复订阅推送。
#[tokio::test]
async fn managed_connection_survives_long_partition_and_reconnect_churn() {
    let (server_port, proxy_port) = free_rewritable_ports();
    let server_config = config(server_port);
    let points = points();
    let store = PointStore::new(64);
    sync_points_to_store(&store, &points).unwrap();
    let cancel = CancellationToken::new();
    let server =
        start_server_instance(&server_config, &points, store.clone(), cancel.child_token())
            .await
            .expect("start server");
    tokio::time::sleep(Duration::from_millis(300)).await;

    let proxy = FaultyProxy::start(proxy_port, server_port).await;
    let client_config = config(proxy_port);
    let security = SecuritySettings::from_config(&client_config).unwrap();
    let reliability = ReliabilitySettings {
        connect_timeout: Duration::from_secs(1),
        probe_timeout: Duration::from_millis(300),
        heartbeat_interval: Duration::from_millis(200),
        heartbeat_timeout: Duration::from_millis(300),
        max_heartbeat_failures: 2,
        stale_after: Default::default(),
        session_recovery: Duration::from_secs(2),
    };
    let connection = ManagedConnection {
        id: "long-partition".to_owned(),
        endpoint: client_config.endpoint.clone(),
        namespace_uris: client_config.namespace_uris.clone(),
        namespace_aliases: HashMap::new(),
        subscription: Default::default(),
        reliability,
        security,
        discovery: None,
    };
    let (tx, mut rx) = mpsc::channel(1024);
    let task = tokio::spawn(run_managed_connection(connection, tx));

    let mut connected = 0u32;
    let mut saw_loss = false;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while connected == 0 {
        let event = tokio::time::timeout_at(deadline, rx.recv())
            .await
            .expect("等待首次 Connected 超时")
            .expect("事件通道关闭");
        if matches!(event, ConnectionEvent::Connected { .. }) {
            connected += 1;
        }
    }
    let _ = store.update_with_quality_at(
        "temp",
        PointValue::Double(22.5),
        PointQuality::Good,
        Some(std::time::SystemTime::now()),
    );
    wait_for_update(
        &mut rx,
        "22.5",
        tokio::time::Instant::now() + Duration::from_secs(3),
    )
    .await;

    // 阶段一：6s 网络分区（超过 session_recovery=2s），恢复后等待重新 Connected。
    proxy.pause_and_cut();
    tokio::time::sleep(Duration::from_millis(6000)).await;
    proxy.resume();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
    while connected < 2 {
        let event = tokio::time::timeout_at(deadline, rx.recv())
            .await
            .expect("等待长分区恢复后的 Connected 超时")
            .expect("事件通道关闭");
        match event {
            ConnectionEvent::Connected { .. } => connected += 1,
            ConnectionEvent::Disconnected { .. } | ConnectionEvent::Recovering { .. } => {
                saw_loss = true;
            }
            _ => {}
        }
    }
    assert!(saw_loss, "长分区应观察到 Disconnected/Recovering");
    tokio::time::sleep(Duration::from_millis(300)).await;
    let update_deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    let mut recovered_push = false;
    for attempt in 0..15u32 {
        let value = 70.5 + f64::from(attempt) * 0.1;
        let _ = store.update_with_quality_at(
            "temp",
            PointValue::Double(value),
            PointQuality::Good,
            Some(std::time::SystemTime::now()),
        );
        let step = (tokio::time::Instant::now() + Duration::from_millis(350)).min(update_deadline);
        while tokio::time::Instant::now() < step {
            match tokio::time::timeout_at(step, rx.recv()).await {
                Ok(Some(ConnectionEvent::PointUpdate { update, .. }))
                    if update.quality == PointQuality::Good
                        && update
                            .value
                            .as_deref()
                            .and_then(|raw| raw.parse::<f64>().ok())
                            .is_some_and(|got| got >= 70.5) =>
                {
                    recovered_push = true;
                    break;
                }
                Ok(Some(_)) => continue,
                Ok(None) => panic!("事件通道关闭"),
                Err(_) => break,
            }
        }
        if recovered_push {
            break;
        }
    }
    assert!(recovered_push, "长分区恢复后等待订阅推送超时");

    // 阶段二：连续短断链抖动（模拟高丢包/频繁链路重置），每轮恢复后订阅仍可推送。
    for cycle in 0..2u32 {
        let before = connected;
        proxy.pause_and_cut();
        tokio::time::sleep(Duration::from_millis(500)).await;
        proxy.resume();
        let deadline = tokio::time::Instant::now() + Duration::from_secs(15);
        while connected <= before {
            let event = tokio::time::timeout_at(deadline, rx.recv())
                .await
                .expect("等待断链抖动后的 Connected 超时")
                .expect("事件通道关闭");
            match event {
                ConnectionEvent::Connected { .. } => connected += 1,
                ConnectionEvent::Disconnected { .. } | ConnectionEvent::Recovering { .. } => {
                    saw_loss = true;
                }
                _ => {}
            }
        }
        tokio::time::sleep(Duration::from_millis(300)).await;
        let expected = 91.5 + f64::from(cycle) * 10.0;
        let cycle_deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        let mut cycle_push = false;
        for attempt in 0..20u32 {
            let value = expected + f64::from(attempt) * 0.1;
            let _ = store.update_with_quality_at(
                "temp",
                PointValue::Double(value),
                PointQuality::Good,
                Some(std::time::SystemTime::now()),
            );
            let step =
                (tokio::time::Instant::now() + Duration::from_millis(350)).min(cycle_deadline);
            while tokio::time::Instant::now() < step {
                match tokio::time::timeout_at(step, rx.recv()).await {
                    Ok(Some(ConnectionEvent::PointUpdate { update, .. }))
                        if update.quality == PointQuality::Good
                            && update
                                .value
                                .as_deref()
                                .and_then(|raw| raw.parse::<f64>().ok())
                                .is_some_and(|got| got >= expected) =>
                    {
                        cycle_push = true;
                        break;
                    }
                    Ok(Some(_)) => continue,
                    Ok(None) => panic!("事件通道关闭"),
                    Err(_) => break,
                }
            }
            if cycle_push {
                break;
            }
        }
        assert!(cycle_push, "第 {cycle} 轮断链恢复后等待订阅推送超时");
    }
    assert!(saw_loss, "断链抖动应观察到 Disconnected/Recovering");
    assert!(
        connected >= 4,
        "首次连接 + 长分区恢复 + 2 轮抖动应至少产生 4 次 Connected，实际 {connected}"
    );

    task.abort();
    let _ = task.await;
    proxy.stop();
    server.shutdown().await.expect("shutdown server");
}
