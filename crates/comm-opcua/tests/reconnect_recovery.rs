//! 断线重连与会话/订阅恢复：服务端关闭再于同端口重启后，ManagedConnection 应重新连上并恢复点位推送。

use std::{collections::HashMap, time::Duration};

use comm_config::OpcuaConfig;
use comm_core::{PointQuality, PointStore, PointValue};
use comm_opcua::{
    managed::{ConnectionEvent, ManagedConnection, run_managed_connection},
    reliability::ReliabilitySettings,
    security::SecuritySettings,
    server::{start_server_instance, sync_points_to_store},
};
use comm_points::PointsConfig;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

fn free_port() -> u16 {
    std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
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
        application_uri: "urn:opcua-lab:reconnect-test".to_owned(),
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

#[tokio::test]
async fn managed_connection_reconnects_and_restores_subscription() {
    let port = free_port();
    let config = config(port);
    let points = points();
    let store = PointStore::new(64);
    sync_points_to_store(&store, &points).unwrap();

    let cancel1 = CancellationToken::new();
    let server1 = start_server_instance(&config, &points, store.clone(), cancel1.child_token())
        .await
        .expect("start first server");
    tokio::time::sleep(Duration::from_millis(300)).await;

    let security = SecuritySettings::from_config(&config).unwrap();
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
        id: "main".to_owned(),
        endpoint: config.endpoint.clone(),
        namespace_uris: config.namespace_uris.clone(),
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
    let mut saw_update_after_recovery = false;

    // 阶段一：首次连接并确认订阅工作。
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while connected == 0 {
        let event = tokio::time::timeout_at(deadline, rx.recv())
            .await
            .expect("等待首次 Connected 超时")
            .expect("事件通道关闭");
        if let ConnectionEvent::Connected { .. } = event {
            connected += 1;
        }
    }
    let _ = store.update_with_quality_at(
        "temp",
        PointValue::Double(22.5),
        PointQuality::Good,
        Some(std::time::SystemTime::now()),
    );
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    loop {
        let event = tokio::time::timeout_at(deadline, rx.recv())
            .await
            .expect("首轮订阅更新超时")
            .expect("事件通道关闭");
        if let ConnectionEvent::PointUpdate { update, .. } = event
            && update.value.as_deref() == Some("22.5")
        {
            break;
        }
    }

    // 阶段二：关闭服务端，等待心跳/会话失败被检测到，再在相同端口重启。
    server1.shutdown().await.expect("shutdown first server");
    tokio::time::sleep(Duration::from_millis(1200)).await;

    let cancel2 = CancellationToken::new();
    let server2 = start_server_instance(&config, &points, store.clone(), cancel2.child_token())
        .await
        .expect("restart server on same port");

    // 阶段三：等待重新连接与恢复后订阅推送。
    let deadline = tokio::time::Instant::now() + Duration::from_secs(15);
    while connected < 2 {
        let event = tokio::time::timeout_at(deadline, rx.recv())
            .await
            .expect("等待重连 Connected 超时")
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
        "重连前应至少观察到 Disconnected 或 Recovering 事件"
    );
    assert!(connected >= 2, "应至少完成两次 Connected");

    tokio::time::sleep(Duration::from_millis(600)).await;
    let _ = store.update_with_quality_at(
        "temp",
        PointValue::Double(55.5),
        PointQuality::Good,
        Some(std::time::SystemTime::now()),
    );
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while !saw_update_after_recovery {
        let event = tokio::time::timeout_at(deadline, rx.recv())
            .await
            .expect("重连后订阅推送超时")
            .expect("事件通道关闭");
        if let ConnectionEvent::PointUpdate { update, .. } = event
            && update.value.as_deref() == Some("55.5")
        {
            saw_update_after_recovery = true;
        }
    }

    task.abort();
    let _ = task.await;
    server2.shutdown().await.expect("shutdown restarted server");
    let _ = cancel1;
    let _ = cancel2;
}
