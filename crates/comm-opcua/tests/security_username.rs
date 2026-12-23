//! 安全端点（Basic256Sha256 / SignAndEncrypt）与用户名认证端到端测试。

use std::{collections::HashMap, fs, path::Path, time::Duration};

use comm_config::{OpcuaConfig, SecurityConfig, UserConfig};
use comm_core::PointStore;
use comm_opcua::{
    client::{ClientHandle, NodeRef, SubscriptionOptions, SubscriptionSession},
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

fn role_points() -> PointsConfig {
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
read_roles = ["viewer", "writer"]
write_roles = ["writer"]

[[points]]
id = "secret"
parent = "plant"
browse_name = "Secret"
display_name = "Secret"
data_type = "double"
initial_value = 99.5
access = "read_only"
read_roles = ["writer"]
"#,
    )
    .unwrap()
}

#[tokio::test]
async fn role_based_write_permission_is_enforced_over_secure_session() {
    let root = temp_root("roles");
    let server_uri = "urn:opcua-lab:role-server";
    let client_uri = "urn:opcua-lab:role-client";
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

    let mut server_security = base_security(&server_cert, &server_key, &server_trust);
    server_security.username = None;
    server_security.password = None;
    server_security.users = vec![
        UserConfig {
            username: "viewer".to_owned(),
            password: "view-password".to_owned(),
            role: "viewer".to_owned(),
        },
        UserConfig {
            username: "writer".to_owned(),
            password: "write-password".to_owned(),
            role: "writer".to_owned(),
        },
    ];
    let client_security = base_security(&client_cert, &client_key, &client_trust);

    let server_config = config(port, server_uri, server_security);
    let points = role_points();
    let store = PointStore::new(64);
    sync_points_to_store(&store, &points).unwrap();
    let cancel = CancellationToken::new();
    let server =
        start_server_instance(&server_config, &points, store.clone(), cancel.child_token())
            .await
            .expect("start role server");
    tokio::time::sleep(Duration::from_millis(300)).await;

    let ns = *server
        .shared()
        .namespaces
        .read()
        .unwrap()
        .get("urn:opcua-lab:test")
        .unwrap();
    let node = NodeRef::string(ns, "temp");

    // viewer：可读、不可写。
    let mut viewer_config = config(port, client_uri, client_security.clone());
    let security = viewer_config.security.as_mut().unwrap();
    security.username = Some("viewer".to_owned());
    security.password = Some("view-password".to_owned());
    let viewer = ClientHandle::connect(
        &viewer_config,
        &SecuritySettings::from_config(&viewer_config).unwrap(),
    )
    .await
    .expect("connect viewer");
    assert_eq!(
        viewer.read_value(&node).await.expect("viewer read").value,
        Some(Variant::Double(20.5))
    );
    let secret = NodeRef::string(ns, "secret");
    let denied = viewer
        .read_value(&secret)
        .await
        .expect("viewer read denied response");
    assert_eq!(denied.status, Some(StatusCode::BadUserAccessDenied));
    assert!(denied.value.is_none(), "viewer 不应读到未授权点位值");
    let (tx, _rx) = tokio::sync::mpsc::channel(4);
    let subscribe = SubscriptionSession::start(
        &viewer,
        &[("secret".to_owned(), secret.clone())],
        tx,
        SubscriptionOptions::default(),
    )
    .await;
    assert!(subscribe.is_err(), "viewer 不应能为未授权点位创建监控项");
    if let Ok(status) = viewer.write_value(&node, Variant::Double(99.0)).await {
        assert!(status.is_bad(), "viewer 写入应返回 Bad，实际 {status}");
    }
    assert_eq!(
        store.get("temp").unwrap().value,
        comm_core::PointValue::Double(20.5),
        "viewer 被拒写入后 store 不应改变"
    );
    viewer.disconnect().await.expect("disconnect viewer");

    // writer：可读可写。
    let mut writer_config = config(port, client_uri, client_security);
    let security = writer_config.security.as_mut().unwrap();
    security.username = Some("writer".to_owned());
    security.password = Some("write-password".to_owned());
    let writer = ClientHandle::connect(
        &writer_config,
        &SecuritySettings::from_config(&writer_config).unwrap(),
    )
    .await
    .expect("connect writer");
    assert_eq!(
        writer.read_value(&node).await.expect("writer read").value,
        Some(Variant::Double(20.5))
    );
    assert_eq!(
        writer
            .read_value(&secret)
            .await
            .expect("writer read secret")
            .value,
        Some(Variant::Double(99.5))
    );
    let status = writer
        .write_value(&node, Variant::Double(33.5))
        .await
        .expect("writer write");
    assert_eq!(status, StatusCode::Good);
    assert_eq!(
        store.get("temp").unwrap().value,
        comm_core::PointValue::Double(33.5)
    );
    writer.disconnect().await.expect("disconnect writer");
    server.shutdown().await.expect("shutdown role server");
    let _ = fs::remove_dir_all(&root);
}

fn prepare_secure_dirs(
    root: &Path,
    endpoint: &str,
    server_uri: &str,
    client_uri: &str,
) -> (
    std::path::PathBuf,
    std::path::PathBuf,
    std::path::PathBuf,
    std::path::PathBuf,
) {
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
        generate_self_signed(&CertificateSpec::for_server(endpoint, server_uri).unwrap()).unwrap();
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
    (server_cert, server_key, server_trust, client_trust)
}

#[tokio::test]
async fn anonymous_session_on_secure_endpoint_requires_explicit_allow() {
    let root = temp_root("anonymous-secure");
    let server_uri = "urn:opcua-lab:anon-server";
    let client_uri = "urn:opcua-lab:anon-client";
    let port = free_port();
    let endpoint = format!("opc.tcp://127.0.0.1:{port}/opcua-lab");
    let (server_cert, server_key, server_trust, client_trust) =
        prepare_secure_dirs(&root, &endpoint, server_uri, client_uri);

    // 先以默认 allow_none_sessions=false 启动：安全端点上匿名会话应被拒绝。
    let denied_config = config(
        port,
        server_uri,
        base_security(&server_cert, &server_key, &server_trust),
    );
    let points = points();
    let store = PointStore::new(64);
    sync_points_to_store(&store, &points).unwrap();
    let cancel = CancellationToken::new();
    let denied_server =
        start_server_instance(&denied_config, &points, store.clone(), cancel.child_token())
            .await
            .expect("start deny-anonymous server");
    tokio::time::sleep(Duration::from_millis(300)).await;

    let mut anonymous_client_security = base_security(
        &root.join("client").join("client.der"),
        &root.join("client").join("client.key"),
        &client_trust,
    );
    anonymous_client_security.username = None;
    anonymous_client_security.password = None;
    let anonymous_config = config(port, client_uri, anonymous_client_security.clone());
    let result = ClientHandle::connect(
        &anonymous_config,
        &SecuritySettings::from_config(&anonymous_config).unwrap(),
    )
    .await;
    assert!(result.is_err(), "未显式允许时安全端点不应接受匿名会话");
    denied_server
        .shutdown()
        .await
        .expect("shutdown denied server");

    // allow_none_sessions=true 时安全端点显式声明 ANONYMOUS：匿名客户端可读写。
    let mut server_security = base_security(&server_cert, &server_key, &server_trust);
    server_security.allow_none_sessions = true;
    let allowed_config = config(port, server_uri, server_security);
    let allowed_server = start_server_instance(
        &allowed_config,
        &points,
        store.clone(),
        cancel.child_token(),
    )
    .await
    .expect("start allow-anonymous server");
    tokio::time::sleep(Duration::from_millis(300)).await;

    let anonymous_config = config(port, client_uri, anonymous_client_security);
    let anonymous = ClientHandle::connect(
        &anonymous_config,
        &SecuritySettings::from_config(&anonymous_config).unwrap(),
    )
    .await
    .expect("anonymous secure connect");
    let ns = *allowed_server
        .shared()
        .namespaces
        .read()
        .unwrap()
        .get("urn:opcua-lab:test")
        .unwrap();
    let node = NodeRef::string(ns, "temp");
    assert!(anonymous.is_connected());
    let value = anonymous
        .read_value(&node)
        .await
        .expect("anonymous secure read response");
    assert_eq!(value.status, Some(StatusCode::BadUserAccessDenied));
    assert!(value.value.is_none());
    let status = anonymous
        .write_value(&node, Variant::Double(71.25))
        .await
        .expect("anonymous secure write response");
    assert_eq!(status, StatusCode::BadUserAccessDenied);
    assert_eq!(
        store.get("temp").unwrap().value,
        comm_core::PointValue::Double(20.5),
        "匿名写入被拒后 store 不应改变"
    );

    anonymous
        .disconnect()
        .await
        .expect("disconnect anonymous client");
    allowed_server
        .shutdown()
        .await
        .expect("shutdown allowed server");
    let _ = fs::remove_dir_all(&root);
}
