//! 安全端点（Basic256Sha256 / SignAndEncrypt）与用户名认证端到端测试。

use std::{collections::HashMap, fs, path::Path, time::Duration};

use comm_config::{OpcuaConfig, SecurityConfig};
use comm_core::PointStore;
use comm_opcua::{
    client::{ClientHandle, NodeRef},
    security::{CertificateSpec, SecuritySettings, generate_self_signed, write_generated},
    server::{start_server_instance, sync_points_to_store},
};
use comm_points::PointsConfig;
use opcua::types::{StatusCode, Variant};
use tokio_util::sync::CancellationToken;

fn free_port() -> u16 {
    std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

fn temp_root(tag: &str) -> std::path::PathBuf {
    let root = std::env::temp_dir().join(format!(
        "opcua-lab-test-{tag}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    fs::create_dir_all(&root).unwrap();
    root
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

fn config(port: u16, application_uri: &str, security: SecurityConfig) -> OpcuaConfig {
    OpcuaConfig {
        endpoint: format!("opc.tcp://127.0.0.1:{port}/opcua-lab"),
        application_uri: application_uri.to_owned(),
        namespace_uris: vec!["urn:opcua-lab:test".to_owned()],
        namespace_aliases: HashMap::new(),
        security_policy: "Basic256Sha256".to_owned(),
        security_mode: "SignAndEncrypt".to_owned(),
        subscription: None,
        reliability: None,
        security: Some(security),
        discovery: None,
        events: None,
        lds_server: None,
        mapping_cache_path: None,
    }
}

fn base_security(cert: &Path, key: &Path, trust: &Path) -> SecurityConfig {
    SecurityConfig {
        certificate: Some(cert.display().to_string()),
        private_key: Some(key.display().to_string()),
        certificate_groups: Vec::new(),
        active_certificate_group: None,
        trust_list: Some(trust.display().to_string()),
        crl_list: None,
        rejected_dir: None,
        accept_all: false,
        username: Some("operator".to_owned()),
        password: Some("secret".to_owned()),
        users: Vec::new(),
        allow_none_sessions: false,
    }
}

#[tokio::test]
async fn secure_signed_encrypted_session_with_username_auth() {
    let root = temp_root("secure");
    let server_uri = "urn:opcua-lab:secure-server";
    let client_uri = "urn:opcua-lab:secure-client";
    let port = free_port();
    let endpoint = format!("opc.tcp://127.0.0.1:{port}/opcua-lab");

    let server_dir = root.join("server");
    let client_dir = root.join("client");
    let server_trust = root.join("server-trust");
    let client_trust = root.join("client-trust");
    for dir in [&server_dir, &client_dir, &server_trust, &client_trust] {
        fs::create_dir_all(dir).unwrap();
    }

    let server_cert = server_dir.join("server.der");
    let server_key = server_dir.join("server.key");
    let server_generated =
        generate_self_signed(&CertificateSpec::for_server(&endpoint, server_uri).unwrap()).unwrap();
    write_generated(&server_cert, &server_key, &server_generated, false).unwrap();

    let client_cert = client_dir.join("client.der");
    let client_key = client_dir.join("client.key");
    let client_generated = generate_self_signed(&CertificateSpec::for_client(client_uri)).unwrap();
    write_generated(&client_cert, &client_key, &client_generated, false).unwrap();

    fs::write(
        server_trust.join("client.der"),
        &client_generated.certificate_der,
    )
    .unwrap();
    fs::write(
        client_trust.join("server.der"),
        &server_generated.certificate_der,
    )
    .unwrap();

    let server_config = config(
        port,
        server_uri,
        base_security(&server_cert, &server_key, &server_trust),
    );
    let client_config = config(
        port,
        client_uri,
        base_security(&client_cert, &client_key, &client_trust),
    );
    let points = points();
    let store = PointStore::new(64);
    sync_points_to_store(&store, &points).unwrap();
    let cancel = CancellationToken::new();
    let server =
        start_server_instance(&server_config, &points, store.clone(), cancel.child_token())
            .await
            .expect("start secure server");
    tokio::time::sleep(Duration::from_millis(300)).await;

    let security = SecuritySettings::from_config(&client_config).unwrap();
    let client = ClientHandle::connect(&client_config, &security)
        .await
        .expect("connect secure client");
    let ns = *server
        .shared()
        .namespaces
        .read()
        .unwrap()
        .get("urn:opcua-lab:test")
        .unwrap();
    let node = NodeRef::string(ns, "temp");
    let value = client.read_value(&node).await.expect("secure read");
    assert_eq!(value.status, Some(StatusCode::Good));
    assert_eq!(value.value, Some(Variant::Double(20.5)));

    let status = client
        .write_value(&node, Variant::Double(63.5))
        .await
        .expect("secure write");
    assert_eq!(status, StatusCode::Good);
    assert_eq!(
        store.get("temp").unwrap().value,
        comm_core::PointValue::Double(63.5)
    );

    client.disconnect().await.expect("disconnect secure client");
    server.shutdown().await.expect("shutdown secure server");

    // 错误密码应连接失败。
    let mut bad = client_config.clone();
    bad.security.as_mut().unwrap().password = Some("wrong".to_owned());
    bad.security_policy = "Basic256Sha256".to_owned();
    let bad_security = SecuritySettings::from_config(&bad).unwrap();
    let result = ClientHandle::connect(&bad, &bad_security).await;
    assert!(result.is_err(), "错误密码不应建立会话");
    let _ = fs::remove_dir_all(&root);
}
