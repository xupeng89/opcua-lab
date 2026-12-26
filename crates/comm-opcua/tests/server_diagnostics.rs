//! Server 诊断会话计数回归：`server_session_count` 必须反映真实活跃会话数。

use std::{collections::HashMap, time::Duration};

use comm_config::OpcuaConfig;
use comm_core::PointStore;
use comm_opcua::{
    SESSION_COUNT_NODE_ID,
    client::{ClientHandle, NodeRef},
    security::SecuritySettings,
    server::{RunningServer, start_server_instance, sync_points_to_store},
};
use comm_points::PointsConfig;
use opcua::types::{StatusCode, VariableId, Variant};
use tokio_util::sync::CancellationToken;

fn free_port() -> u16 {
    std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

fn test_points() -> PointsConfig {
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
access = "read_only"
"#,
    )
    .unwrap()
}

fn test_config(port: u16) -> OpcuaConfig {
    OpcuaConfig {
        endpoint: format!("opc.tcp://127.0.0.1:{port}/opcua-lab"),
        application_uri: "urn:opcua-lab:server-diagnostics-test".to_owned(),
        namespace_uris: vec!["urn:opcua-lab:server-diagnostics".to_owned()],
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

fn internal_current_session_count(server: &RunningServer) -> u32 {
    server
        .handle()
        .info()
        .diagnostics
        .get(VariableId::Server_ServerDiagnostics_ServerDiagnosticsSummary_CurrentSessionCount)
        .and_then(|value| value.value)
        .and_then(|variant| match variant {
            Variant::UInt32(count) => Some(count),
            _ => None,
        })
        .unwrap_or(0)
}

async fn wait_for_internal_session_count(server: &RunningServer, expected: u32) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        let count = internal_current_session_count(server);
        if count == expected {
            return;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "等待内部会话数恢复到 {expected} 超时，当前 {count}"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

async fn wait_for_node_session_count(client: &ClientHandle, node: &NodeRef, expected: i64) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        let value = client.read_value(node).await.expect("read session count");
        assert_eq!(value.status, Some(StatusCode::Good));
        let count = match value.value {
            Some(Variant::Int64(count)) => count,
            other => panic!("会话数节点应为 Int64，实际 {other:?}"),
        };
        if count == expected {
            return;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "等待 server_session_count={expected} 超时，当前 {count}"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

#[tokio::test]
async fn session_count_diagnostic_tracks_connected_clients() {
    let port = free_port();
    let config = test_config(port);
    let points = test_points();
    let store = PointStore::new(16);
    sync_points_to_store(&store, &points).unwrap();
    let cancel = CancellationToken::new();
    let server = start_server_instance(&config, &points, store.clone(), cancel.child_token())
        .await
        .expect("start server");
    tokio::time::sleep(Duration::from_millis(100)).await;

    // 仅由 builder.diagnostics_enabled(true) 驱动的内部汇总计数：无客户端时应为 0。
    assert_eq!(internal_current_session_count(&server), 0);

    let security = SecuritySettings::from_config(&config).unwrap();
    let client_one = ClientHandle::connect(&config, &security)
        .await
        .expect("connect first client");
    let ns = *server
        .shared()
        .namespaces
        .read()
        .unwrap()
        .get("urn:opcua-lab:server-diagnostics")
        .expect("primary namespace registered");
    let node = NodeRef::string(ns, SESSION_COUNT_NODE_ID);

    // 读取端自身的会话必须计入总数；Server TUI 以 count - 1 展示其他客户端。
    wait_for_node_session_count(&client_one, &node, 1).await;

    let client_two = ClientHandle::connect(&config, &security)
        .await
        .expect("connect second client");
    wait_for_node_session_count(&client_one, &node, 2).await;

    client_two
        .disconnect()
        .await
        .expect("disconnect second client");
    wait_for_node_session_count(&client_one, &node, 1).await;

    client_one
        .disconnect()
        .await
        .expect("disconnect first client");
    wait_for_internal_session_count(&server, 0).await;

    server.shutdown().await.expect("shutdown server");
}
