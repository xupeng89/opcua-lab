//! 独立 LDS（DiscoveryServer）与 async-opcua 客户端的端到端测试。

use std::time::Duration;

use comm_config::{DiscoveryConfig, LdsConfig, LdsServiceConfig, OpcuaConfig};
use comm_core::PointStore;
use comm_opcua::DiscoveryServer;
use comm_opcua::lds::{
    LdsRegistrationInfo, find_servers, find_servers_on_network, query_lds, register_server,
};
use comm_opcua::server::{start_server_instance, sync_points_to_store};
use comm_points::PointsConfig;
use tokio::net::TcpListener;
use tokio_util::sync::CancellationToken;

async fn start_test_lds() -> DiscoveryServer {
    let mut config = LdsServiceConfig::default();
    config.server.host = "127.0.0.1".to_owned();
    // 实际监听端口由 listener 决定（0 端口），这里给一个合法非 0 值通过配置校验。
    config.server.port = 4840;
    config.registry.ttl_secs = 60;
    config.registry.cleanup_interval_secs = 1;
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    DiscoveryServer::start_with_listener(config, listener)
        .await
        .unwrap()
}

fn registration(online: bool) -> LdsRegistrationInfo {
    LdsRegistrationInfo {
        server_uri: "urn:opcua-lab:demo".to_owned(),
        product_uri: "urn:opcua-lab:demo".to_owned(),
        server_name: "Demo Server".to_owned(),
        discovery_urls: vec!["opc.tcp://127.0.0.1:4841".to_owned()],
        is_online: online,
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn standalone_lds_serves_find_and_register() {
    let server = start_test_lds().await;
    let url = server.endpoint_url().to_owned();
    assert_eq!(
        server.local_addr().port(),
        url.rsplit(':')
            .next()
            .unwrap()
            .split('/')
            .next()
            .unwrap()
            .parse::<u16>()
            .unwrap()
    );

    // 未注册时注册表快照为空，FindServers 至少返回 LDS 自身。
    assert!(server.registered_servers().await.is_empty());
    let find_url = url.clone();
    let servers =
        tokio::task::spawn_blocking(move || find_servers(&find_url, Duration::from_secs(5)))
            .await
            .unwrap()
            .unwrap();
    assert!(servers.iter().any(|server| {
        server.application_type == "DiscoveryServer" && server.server_uri == "urn:dtsp:opcua:lds"
    }));

    // 注册一台 Server。
    let register_url = url.clone();
    tokio::task::spawn_blocking(move || {
        register_server(&register_url, &registration(true), Duration::from_secs(5))
    })
    .await
    .unwrap()
    .unwrap();

    let find_url = url.clone();
    let servers =
        tokio::task::spawn_blocking(move || find_servers(&find_url, Duration::from_secs(5)))
            .await
            .unwrap()
            .unwrap();
    let demo = servers
        .iter()
        .find(|server| server.server_uri == "urn:opcua-lab:demo")
        .expect("注册的服务器应出现在 FindServers 结果中");
    assert_eq!(demo.display_name(), "Demo Server");
    assert_eq!(demo.discovery_urls, vec!["opc.tcp://127.0.0.1:4841"]);

    // 进程内注册表快照（LDS TUI 数据源）包含这台 Server。
    let snapshot = server.registered_servers().await;
    assert_eq!(snapshot.len(), 1, "{snapshot:?}");
    assert_eq!(snapshot[0].server_uri, "urn:opcua-lab:demo");
    assert_eq!(snapshot[0].server_name, "Demo Server");
    assert_eq!(snapshot[0].server_type, "Server");
    assert_eq!(snapshot[0].discovery_urls, vec!["opc.tcp://127.0.0.1:4841"]);
    assert!(snapshot[0].record_id >= 1);

    // FindServersOnNetwork 返回带 record_id 的记录。
    let network_url = url.clone();
    let records = tokio::task::spawn_blocking(move || {
        find_servers_on_network(&network_url, Duration::from_secs(5))
    })
    .await
    .unwrap()
    .unwrap();
    let record = records
        .iter()
        .find(|record| record.server_name == "Demo Server")
        .expect("注册记录应出现在 FindServersOnNetwork 结果中");
    assert!(record.record_id >= 1);
    assert_eq!(record.discovery_url, "opc.tcp://127.0.0.1:4841");

    // 客户端业务查询入口也能走通（LDS 自身端点可做 GetEndpoints）。
    let lds_config = LdsConfig {
        enabled: true,
        url: Some(url.clone()),
        timeout_ms: Some(5_000),
        ..Default::default()
    };
    let report = query_lds(&lds_config, Duration::from_secs(3))
        .await
        .unwrap();
    assert!(
        report
            .devices
            .iter()
            .any(|device| device.server_uri == "urn:opcua-lab:demo"),
        "query_lds 应包含注册的服务器: {report:?}"
    );

    // 注销后从 FindServers 消失。
    let unregister_url = url.clone();
    tokio::task::spawn_blocking(move || {
        register_server(
            &unregister_url,
            &registration(false),
            Duration::from_secs(5),
        )
    })
    .await
    .unwrap()
    .unwrap();
    let find_url = url.clone();
    let servers =
        tokio::task::spawn_blocking(move || find_servers(&find_url, Duration::from_secs(5)))
            .await
            .unwrap()
            .unwrap();
    assert!(
        servers
            .iter()
            .all(|server| server.server_uri != "urn:opcua-lab:demo")
    );
    assert!(server.registered_servers().await.is_empty());

    server.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn standalone_lds_rejects_empty_server_uri() {
    let server = start_test_lds().await;
    let url = server.endpoint_url().to_owned();
    let bad = LdsRegistrationInfo {
        server_uri: "   ".to_owned(),
        product_uri: "urn:bad".to_owned(),
        server_name: "Bad".to_owned(),
        discovery_urls: vec!["opc.tcp://127.0.0.1:4999".to_owned()],
        is_online: true,
    };
    let error =
        tokio::task::spawn_blocking(move || register_server(&url, &bad, Duration::from_secs(5)))
            .await
            .unwrap()
            .expect_err("空 serverUri 应被 LDS 拒绝");
    let message = format!("{error:#}");
    assert!(
        message.contains("BadServerUriInvalid") || message.contains("ServerUri"),
        "{message}"
    );
    server.shutdown().await;
}
fn free_port() -> u16 {
    std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

fn server_config(port: u16, lds_url: &str) -> OpcuaConfig {
    OpcuaConfig {
        endpoint: format!("opc.tcp://127.0.0.1:{port}/opcua-lab"),
        application_uri: "urn:opcua-lab:lds-registered-server".to_owned(),
        namespace_uris: vec!["urn:opcua-lab:lds-test".to_owned()],
        namespace_aliases: std::collections::HashMap::new(),
        security_policy: "None".to_owned(),
        security_mode: "None".to_owned(),
        subscription: None,
        reliability: None,
        security: None,
        discovery: Some(DiscoveryConfig {
            enabled: true,
            lds: Some(LdsConfig {
                enabled: true,
                url: Some(lds_url.to_owned()),
                timeout_ms: Some(2_000),
                register_interval_secs: Some(5),
                ..Default::default()
            }),
            ..Default::default()
        }),
        events: None,
        lds_server: None,
        mapping_cache_path: None,
    }
}

async fn wait_until_found(url: &str, server_uri: &str, expect_present: bool) {
    for _ in 0..40 {
        let find_url = url.to_owned();
        let servers =
            tokio::task::spawn_blocking(move || find_servers(&find_url, Duration::from_secs(5)))
                .await
                .unwrap()
                .unwrap();
        let present = servers.iter().any(|server| server.server_uri == server_uri);
        if present == expect_present {
            return;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    panic!(
        "等待 LDS 注册状态失败: server_uri={server_uri}, expect_present={expect_present}, url={url}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn opcua_lab_server_registers_and_unregisters_with_standalone_lds() {
    let lds = start_test_lds().await;
    let lds_url = lds.endpoint_url().to_owned();
    let port = free_port();
    let config = server_config(port, &lds_url);
    let points: PointsConfig = toml::from_str(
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
initial_value = 1.5
access = "read_only"
"#,
    )
    .unwrap();
    let store = PointStore::new(64);
    sync_points_to_store(&store, &points).unwrap();
    let cancel = CancellationToken::new();
    let server = start_server_instance(&config, &points, store, cancel.child_token())
        .await
        .expect("启动业务 Server");

    // 注册任务启动即注册，等待 LDS FindServers 可见。
    wait_until_found(&lds_url, "urn:opcua-lab:lds-registered-server", true).await;
    let find_url = lds_url.clone();
    let servers =
        tokio::task::spawn_blocking(move || find_servers(&find_url, Duration::from_secs(5)))
            .await
            .unwrap()
            .unwrap();
    let registered = servers
        .iter()
        .find(|server| server.server_uri == "urn:opcua-lab:lds-registered-server")
        .expect("FindServers 应包含已注册的业务 Server");
    assert_eq!(
        registered.discovery_urls,
        vec![format!("opc.tcp://127.0.0.1:{port}/opcua-lab")]
    );
    assert_eq!(registered.application_type, "Server");

    // 正常停服应先注销，停机后 FindServers 不再返回该 Server。
    server.shutdown().await.expect("停服并注销 LDS");
    wait_until_found(&lds_url, "urn:opcua-lab:lds-registered-server", false).await;
    lds.shutdown().await;
}
