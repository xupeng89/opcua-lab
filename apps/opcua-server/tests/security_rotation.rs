//! T13 安全材料运维验收：信任提升 → --check-security → 安全连接 →
//! CA 签发叶子轮换 → 重启连接 → 恢复证书/私钥/信任目录 → --check-security 与连接恢复。

use std::{
    collections::HashMap,
    fs,
    path::{Path, PathBuf},
    process::Command,
    time::Duration,
};

use comm_config::{OpcuaConfig, OpcuaConnections, OpcuaRole, SecurityConfig};
use comm_core::PointStore;
use comm_opcua::{
    client::{ClientHandle, NodeRef},
    security::{
        CertificateSpec, SecuritySettings, create_local_ca, inspect, issue_leaf,
        plan_server_rotation, rotate_server_leaf, write_generated,
    },
    server::{start_server_instance, sync_points_to_store},
};
use comm_points::load_points;
use opcua::types::{StatusCode, Variant};
use tokio_util::sync::CancellationToken;

const SERVER_URI: &str = "urn:opcua-lab:t13-server";
const CLIENT_URI: &str = "urn:opcua-lab:t13-client";

fn free_port() -> u16 {
    std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

fn temp_root(tag: &str) -> PathBuf {
    let root = std::env::temp_dir().join(format!(
        "opcua-lab-t13-{tag}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    fs::create_dir_all(&root).unwrap();
    root
}

fn copy_dir(source: &Path, target: &Path) {
    fs::create_dir_all(target).unwrap();
    for entry in fs::read_dir(source).unwrap() {
        let entry = entry.unwrap();
        let path = entry.path();
        if path.is_file() {
            fs::copy(&path, target.join(entry.file_name())).unwrap();
        }
    }
}

fn write_server_config(
    path: &Path,
    port: u16,
    certificate: &Path,
    private_key: &Path,
    trust: &Path,
    rejected: &Path,
) {
    let content = format!(
        r#"[application]
name = "T13 Security Rotation"
config_version = 1

[[connections]]
id = "opcua-main"
protocol = "opcua"
role = "server"
enabled = true

[connections.opcua]
endpoint = "opc.tcp://127.0.0.1:{port}"
application_uri = "{SERVER_URI}"
namespace_uri = "urn:opcua-lab:test"
security_policy = "Basic256Sha256"
security_mode = "SignAndEncrypt"

[connections.opcua.security]
certificate = "{}"
private_key = "{}"
trust_list = "{}"
rejected_dir = "{}"
username = "operator"
password = "secret"
"#,
        certificate.display(),
        private_key.display(),
        trust.display(),
        rejected.display()
    );
    fs::write(path, content).unwrap();
}

fn load_server_config(path: &Path) -> OpcuaConfig {
    let connections = OpcuaConnections::load(path, OpcuaRole::Server).unwrap();
    connections
        .iter()
        .next()
        .expect("应存在启用的安全 Server 连接")
        .opcua
        .clone()
}

fn client_config(port: u16, certificate: &Path, private_key: &Path, trust: &Path) -> OpcuaConfig {
    OpcuaConfig {
        endpoint: format!("opc.tcp://127.0.0.1:{port}"),
        application_uri: CLIENT_URI.to_owned(),
        namespace_uris: vec!["urn:opcua-lab:test".to_owned()],
        namespace_aliases: HashMap::new(),
        security_policy: "Basic256Sha256".to_owned(),
        security_mode: "SignAndEncrypt".to_owned(),
        subscription: None,
        reliability: None,
        security: Some(SecurityConfig {
            certificate: Some(certificate.display().to_string()),
            private_key: Some(private_key.display().to_string()),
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
        }),
        discovery: None,
        events: None,
        lds_server: None,
        mapping_cache_path: None,
    }
}

fn run_cli(args: &[&str]) -> std::process::Output {
    Command::new(env!("CARGO_BIN_EXE_opcua-server"))
        .args(args)
        .output()
        .expect("运行 opcua-server CLI 失败")
}

fn assert_cli_success(output: &std::process::Output, context: &str) {
    assert!(
        output.status.success(),
        "{context} 失败：status={} stdout={} stderr={}",
        output.status,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

fn output_text(output: &std::process::Output) -> String {
    format!(
        "{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    )
}

async fn connect_and_verify(
    server_config: &OpcuaConfig,
    client_config: &OpcuaConfig,
    points: &comm_points::PointsConfig,
    expected_value: f64,
) {
    let store = PointStore::new(64);
    sync_points_to_store(&store, points).unwrap();
    let cancel = CancellationToken::new();
    let server = start_server_instance(server_config, points, store.clone(), cancel.child_token())
        .await
        .expect("启动安全 Server 失败");
    tokio::time::sleep(Duration::from_millis(250)).await;

    let ns = *server
        .shared()
        .namespaces
        .read()
        .unwrap()
        .get("urn:opcua-lab:test")
        .unwrap();
    let security = SecuritySettings::from_config(client_config).unwrap();
    let client = ClientHandle::connect(client_config, &security)
        .await
        .expect("安全客户端连接失败");
    let value = client
        .read_value(&NodeRef::string(ns, "temp"))
        .await
        .expect("安全客户端读取失败");
    assert_eq!(value.status, Some(StatusCode::Good));
    assert_eq!(value.value, Some(Variant::Double(expected_value)));

    client.disconnect().await.expect("客户端断开失败");
    server.shutdown().await.expect("Server 优雅关闭失败");
}

#[tokio::test]
async fn trust_promotion_rotation_and_restore_stay_checkable_and_connectable() {
    if Command::new("openssl").arg("version").output().is_err() {
        panic!("T13 验收需要 openssl 生成 CA/轮换叶子证书");
    }
    let root = temp_root("material");
    let config_dir = root.join("config");
    let pki = root.join("pki");
    let server_trust = pki.join("trust-server");
    let rejected = pki.join("rejected");
    for dir in [&config_dir, &pki, &server_trust, &rejected] {
        fs::create_dir_all(dir).unwrap();
    }
    let server_toml = config_dir.join("server.toml");
    let points_path = config_dir.join("points.toml");
    fs::write(
        &points_path,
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
    .unwrap();
    let points = load_points(&points_path).unwrap();

    let ca = create_local_ca(&pki, "T13 Rotation CA", "DTSP", "CN", 3650).unwrap();
    let port = free_port();
    let endpoint = format!("opc.tcp://127.0.0.1:{port}");
    let server_cert = pki.join("server.der");
    let server_key = pki.join("server.key");
    let server_generated = issue_leaf(
        &ca,
        &CertificateSpec::for_server(&endpoint, SERVER_URI).unwrap(),
    )
    .unwrap();
    write_generated(&server_cert, &server_key, &server_generated, false).unwrap();

    let client_cert = pki.join("client.der");
    let client_key = pki.join("client.key");
    let client_generated = issue_leaf(&ca, &CertificateSpec::for_client(CLIENT_URI)).unwrap();
    write_generated(&client_cert, &client_key, &client_generated, false).unwrap();
    let client_trust = pki.join("client-trust");
    fs::create_dir_all(&client_trust).unwrap();
    fs::copy(&ca.certificate_path, client_trust.join("ca.der")).unwrap();

    // 客户端证书先进入 rejected 目录，模拟被拒后通过 CLI --trust 提升信任。
    let rejected_file = rejected.join("CN[client].der");
    fs::write(&rejected_file, &client_generated.certificate_der).unwrap();
    write_server_config(
        &server_toml,
        port,
        &server_cert,
        &server_key,
        &server_trust,
        &rejected,
    );

    // 1) CLI --trust 必须同时写入叶子证书与签发 CA，且保留 rejected 原文件。
    let trust_output = run_cli(&[
        "--config",
        server_toml.to_str().unwrap(),
        "--points",
        points_path.to_str().unwrap(),
        "--trust",
        rejected_file.to_str().unwrap(),
    ]);
    assert_cli_success(&trust_output, "--trust");
    let trust_text = output_text(&trust_output);
    assert!(trust_text.contains("叶子证书"), "{trust_text}");
    assert!(trust_text.contains("重启 Server"), "{trust_text}");
    assert!(rejected_file.is_file(), "rejected 原文件必须保留");
    let trust_names = fs::read_dir(&server_trust)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .collect::<Vec<_>>();
    assert!(
        trust_names.iter().any(|name| name.starts_with("issuer-")),
        "{trust_names:?}"
    );
    assert!(
        trust_names.iter().any(|name| name.starts_with("trusted-")),
        "{trust_names:?}"
    );

    // 2) 提升后 --check-security 通过，且客户端可建立安全会话读取点位。
    let check_output = run_cli(&[
        "--config",
        server_toml.to_str().unwrap(),
        "--points",
        points_path.to_str().unwrap(),
        "--check-security",
    ]);
    assert_cli_success(&check_output, "--check-security（信任后）");
    let server_config = load_server_config(&server_toml);
    let client = client_config(port, &client_cert, &client_key, &client_trust);
    connect_and_verify(&server_config, &client, &points, 20.5).await;

    // 3) 用本地 CA 轮换服务端叶子证书（带旧证书/私钥备份）；重启后客户端凭 CA 信任仍可连接。
    let rotation = plan_server_rotation(
        &SecuritySettings::from_config(&server_config).unwrap(),
        &endpoint,
        SERVER_URI,
    )
    .unwrap();
    let outcome = rotate_server_leaf(&rotation).unwrap();
    let old_cert_backup = outcome.certificate_backup.clone();
    let old_key_backup = outcome.private_key_backup.clone();
    let original_fingerprint = inspect(&server_generated.certificate_der)
        .unwrap()
        .sha256_fingerprint;
    assert_ne!(outcome.new_info.sha256_fingerprint, original_fingerprint);
    let rotated_port = free_port();
    write_server_config(
        &server_toml,
        rotated_port,
        &server_cert,
        &server_key,
        &server_trust,
        &rejected,
    );
    let server_config = load_server_config(&server_toml);
    let client = client_config(rotated_port, &client_cert, &client_key, &client_trust);
    connect_and_verify(&server_config, &client, &points, 20.5).await;

    // 4) 模拟运维回滚：从备份恢复旧证书/私钥与信任目录，再检查 --check-security 与连接。
    let trust_backup = pki.join("trust-server.backup");
    copy_dir(&server_trust, &trust_backup);
    fs::copy(&old_cert_backup, &server_cert).unwrap();
    fs::copy(&old_key_backup, &server_key).unwrap();
    for entry in fs::read_dir(&server_trust).unwrap() {
        fs::remove_file(entry.unwrap().path()).unwrap();
    }
    copy_dir(&trust_backup, &server_trust);
    let restored_port = free_port();
    write_server_config(
        &server_toml,
        restored_port,
        &server_cert,
        &server_key,
        &server_trust,
        &rejected,
    );
    let check_output = run_cli(&[
        "--config",
        server_toml.to_str().unwrap(),
        "--points",
        points_path.to_str().unwrap(),
        "--check-security",
    ]);
    assert_cli_success(&check_output, "--check-security（恢复后）");
    let server_config = load_server_config(&server_toml);
    let client = client_config(restored_port, &client_cert, &client_key, &client_trust);
    connect_and_verify(&server_config, &client, &points, 20.5).await;

    let _ = fs::remove_dir_all(root);
}
