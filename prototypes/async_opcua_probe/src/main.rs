//! Minimal prototype validating async-opcua 0.20.1 before migrating opcua-lab.
//!
//! Usage:
//!   cargo run              # full self-contained probe (async-opcua client <-> async-opcua server)
//!   cargo run -- serve     # start probe server and run until Ctrl-C (for third-party client interop)
//!   cargo run -- connect <endpoint>  # browse/read a third-party server (for asyncua interop)

mod client;
mod server;

use std::{
    path::PathBuf,
    time::{Duration, Instant},
};

use anyhow::Context;
use opcua::{
    client::IdentityToken,
    crypto::SecurityPolicy,
    server::address_space::AccessLevel,
    types::{AttributeId, DataTypeId, MessageSecurityMode, NodeId, ReadValueId, StatusCode, TimestampsToReturn, Variant},
};
use client::{build_client, trust_certificate, ProbeClient};
use server::{RunningProbeServer, ANONYMOUS_ID, PROBE_NAMESPACE, USER_NAME, USER_PASSWORD};

#[derive(Default)]
struct Report {
    rows: Vec<(String, bool, String)>,
}

impl Report {
    fn check(&mut self, name: &str, ok: bool, detail: impl Into<String>) {
        let detail = detail.into();
        println!("[{}] {name}: {detail}", if ok { "PASS" } else { "FAIL" });
        self.rows.push((name.to_owned(), ok, detail));
    }

    fn passed(&self) -> bool {
        self.rows.iter().all(|r| r.1)
    }
}

fn temp_dir(name: &str) -> anyhow::Result<PathBuf> {
    let dir = std::env::temp_dir().join(format!(
        "async_opcua_probe_{name}_{}_{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or_default()
    ));
    std::fs::create_dir_all(&dir)?;
    Ok(dir)
}

async fn self_test() -> anyhow::Result<()> {
    let mut report = Report::default();
    let server_pki = temp_dir("server")?;
    let client_pki = temp_dir("client")?;

    let server = RunningProbeServer::start(server_pki.clone(), "127.0.0.1:0").await?;
    let ids = server.node_ids.clone();
    let endpoint = server.endpoint.clone();
    println!("server endpoint: {endpoint}");

    // 1. Plain connect + browse + read + write
    let plain_client = build_client(&client_pki, true)?;
    let probe = ProbeClient::connect(
        plain_client,
        &endpoint,
        SecurityPolicy::None,
        MessageSecurityMode::None,
        IdentityToken::Anonymous,
    )
    .await
    .context("plain connect")?;
    report.check("connect_plain", true, format!("endpoint={endpoint}"));

    let objects = NodeId::new(0, 85u32);
    let children = probe.browse_children(&objects).await?;
    let found_probe = children
        .iter()
        .find(|(name, _)| name == "Probe")
        .map(|(_, id)| id.clone());
    report.check(
        "browse_objects",
        found_probe.as_ref() == Some(&ids.object),
        format!("children={}", children.len()),
    );
    let probe_children = probe.browse_children(&ids.object).await?;
    let names: Vec<_> = probe_children.iter().map(|(n, _)| n.as_str()).collect();
    report.check(
        "browse_probe_object",
        names.contains(&"Value") && names.contains(&"ReadOnly") && names.contains(&"Counter"),
        format!("children={names:?}"),
    );

    let value = probe.read_value(&ids.value).await?;
    report.check(
        "read_value",
        value.value == Some(Variant::Double(25.0)) && value.status() == StatusCode::Good,
        format!("value={:?} status={:?}", value.value, value.status()),
    );
    let multi = probe
        .session
        .read(
            &[ids.value.clone(), ids.read_only.clone(), ids.counter.clone()]
                .into_iter()
                .map(|node_id| ReadValueId {
                    node_id,
                    attribute_id: AttributeId::Value as u32,
                    ..Default::default()
                })
                .collect::<Vec<_>>(),
            TimestampsToReturn::Both,
            0.0,
        )
        .await?;
    report.check(
        "read_multi",
        multi.len() == 3
            && multi[0].value == Some(Variant::Double(25.0))
            && multi[1].value == Some(Variant::Int32(7)),
        format!("len={} first={:?}", multi.len(), multi[0].value),
    );

    let status = probe.write_double(&ids.value, 42.5).await?;
    let readback = probe.read_value(&ids.value).await?;
    report.check(
        "write_value",
        status == StatusCode::Good && readback.value == Some(Variant::Double(42.5)),
        format!("status={status} readback={:?}", readback.value),
    );

    // 2. Subscription + monitored item notification
    let (sub_id, mut rx, statuses) = probe
        .subscribe(vec![ids.value.clone(), ids.counter.clone()])
        .await
        .context("subscribe")?;
    report.check(
        "create_subscription",
        statuses.iter().all(|s| s.is_good()),
        format!("sub_id={sub_id} item_statuses={statuses:?}"),
    );
    let write_status = probe.write_double(&ids.value, 55.25).await?;
    report.check("write_for_subscription", write_status == StatusCode::Good, format!("status={write_status}"));

    let mut got_value = false;
    let mut counter_updates = 0usize;
    let deadline = Instant::now() + Duration::from_secs(4);
    while Instant::now() < deadline && !(got_value && counter_updates >= 2) {
        match tokio::time::timeout(Duration::from_millis(300), rx.recv()).await {
            Ok(Some(event)) => {
                if event.node_id == ids.value && event.value.value == Some(Variant::Double(55.25)) {
                    got_value = true;
                }
                if event.node_id == ids.counter {
                    counter_updates += 1;
                }
            }
            Ok(None) => break,
            Err(_) => {}
        }
    }
    report.check(
        "monitored_item_datachange",
        got_value,
        format!("value_notification_received={got_value}"),
    );
    report.check(
        "monitored_item_server_push",
        counter_updates >= 2,
        format!("counter_updates={counter_updates}"),
    );

    // 3. Error semantics
    let ro_status = probe.write_double(&ids.read_only, 1.0).await?;
    report.check(
        "write_readonly_rejected",
        ro_status == StatusCode::BadNotWritable || ro_status == StatusCode::BadTypeMismatch,
        format!("status={ro_status}"),
    );
    let wrong_type = probe
        .session
        .write(&[opcua::types::WriteValue {
            node_id: ids.value.clone(),
            attribute_id: AttributeId::Value as u32,
            value: opcua::types::DataValue::new_now(Variant::Int32(1)),
            ..Default::default()
        }])
        .await?;
    report.check(
        "write_type_mismatch_rejected",
        wrong_type.first() == Some(&StatusCode::BadTypeMismatch),
        format!("status={wrong_type:?}"),
    );
    let out_of_range = probe.write_double(&ids.value, 150.0).await?;
    report.check(
        "write_out_of_range_rejected",
        out_of_range == StatusCode::BadOutOfRange,
        format!("status={out_of_range}"),
    );
    let bad_node = ids.unknown.clone();
    let unknown = probe.write_double(&bad_node, 1.0).await?;
    report.check(
        "write_unknown_node_rejected",
        unknown == StatusCode::BadNodeIdUnknown,
        format!("status={unknown}"),
    );
    let read_unknown = probe.read_value(&bad_node).await?;
    report.check(
        "read_unknown_node_rejected",
        read_unknown.status() == StatusCode::BadNodeIdUnknown,
        format!("status={:?}", read_unknown.status()),
    );

    probe.disconnect().await?;
    report.check("disconnect", true, "session closed");

    // 4. Security: strict validation, explicit trust, username/password, wrong password, anonymous denial
    let rejected_pki = temp_dir("rejected")?;
    let rejected_client = build_client(&rejected_pki, false)?;
    // Server explicitly trusts the client, so the handshake reaches client-side validation.
    trust_certificate(&server_pki, &rejected_pki.join("own/cert.der"))?;
    let rejected = ProbeClient::connect(
        rejected_client,
        &endpoint,
        SecurityPolicy::Basic256Sha256,
        MessageSecurityMode::SignAndEncrypt,
        IdentityToken::new_user_name(USER_NAME, USER_PASSWORD),
    )
    .await;
    report.check(
        "secure_untrusted_server_cert_rejected",
        rejected.is_err(),
        format!("result={}", if rejected.is_err() { "rejected" } else { "connected" }),
    );

    let trusted_pki = temp_dir("trusted")?;
    let trusted_client = build_client(&trusted_pki, false)?;
    trust_certificate(&server_pki, &trusted_pki.join("own/cert.der"))?;
    trust_certificate(&trusted_pki, &server_pki.join("own/cert.der"))?;
    let secure = ProbeClient::connect(
        trusted_client,
        &endpoint,
        SecurityPolicy::Basic256Sha256,
        MessageSecurityMode::SignAndEncrypt,
        IdentityToken::new_user_name(USER_NAME, USER_PASSWORD),
    )
    .await
    .context("secure connect with explicit trust and username auth")?;
    let secure_value = secure.read_value(&ids.value).await?;
    report.check(
        "secure_connect_and_read",
        secure_value.status() == StatusCode::Good,
        format!("policy=Basic256Sha256 mode=SignAndEncrypt value={:?}", secure_value.value),
    );
    let secure_write = secure.write_double(&ids.value, 66.6).await?;
    report.check(
        "secure_write",
        secure_write == StatusCode::Good,
        format!("status={secure_write}"),
    );

    let wrong_password = ProbeClient::connect(
        build_client(&trusted_pki, false)?,
        &endpoint,
        SecurityPolicy::Basic256Sha256,
        MessageSecurityMode::SignAndEncrypt,
        IdentityToken::new_user_name(USER_NAME, "wrong-password"),
    )
    .await;
    report.check(
        "username_wrong_password_rejected",
        wrong_password.is_err(),
        format!("result={}", if wrong_password.is_err() { "rejected" } else { "connected" }),
    );

    let anonymous_secure = ProbeClient::connect(
        build_client(&trusted_pki, false)?,
        &endpoint,
        SecurityPolicy::Basic256Sha256,
        MessageSecurityMode::SignAndEncrypt,
        IdentityToken::Anonymous,
    )
    .await;
    report.check(
        "anonymous_on_secure_endpoint_rejected",
        anonymous_secure.is_err(),
        format!("result={}", if anonymous_secure.is_err() { "rejected" } else { "connected" }),
    );
    secure.disconnect().await?;

    // 5. Shutdown and resource release
    let port = server
        .endpoint
        .trim_start_matches("opc.tcp://")
        .trim_end_matches('/')
        .rsplit(':')
        .next()
        .and_then(|p| p.parse::<u16>().ok())
        .context("parse port")?;
    server.shutdown().await?;
    report.check("server_shutdown", true, "cancellation token + server task joined");
    tokio::time::sleep(Duration::from_millis(100)).await;
    let rebound = tokio::net::TcpListener::bind(("127.0.0.1", port)).await;
    report.check(
        "server_port_released",
        rebound.is_ok(),
        format!("rebind_port_{port}={}", rebound.is_ok()),
    );

    let failed: Vec<_> = report.rows.iter().filter(|r| !r.1).collect();
    println!(
        "\nprobe summary: {} checks, {} passed, {} failed",
        report.rows.len(),
        report.rows.len() - failed.len(),
        failed.len()
    );
    if !report.passed() {
        anyhow::bail!("probe failed: {:?}", failed.iter().map(|r| &r.0).collect::<Vec<_>>());
    }
    Ok(())
}

async fn serve() -> anyhow::Result<()> {
    let pki = temp_dir("serve")?;
    let server = RunningProbeServer::start(pki, "127.0.0.1:48410").await?;
    println!("PROBE_SERVER_READY {}", server.endpoint);
    println!("namespace={PROBE_NAMESPACE} user={USER_NAME}");
    let _ = ANONYMOUS_ID;
    let _ = AccessLevel::CURRENT_READ;
    let _ = DataTypeId::Double;
    let _ = USER_PASSWORD;
    tokio::signal::ctrl_c().await?;
    server.shutdown().await?;
    Ok(())
}

async fn find_child(probe: &ProbeClient, parent: &NodeId, name: &str) -> anyhow::Result<NodeId> {
    let children = probe.browse_children(parent).await?;
    if let Some((_, id)) = children.iter().find(|(n, _)| n == name) {
        return Ok(id.clone());
    }
    let names: Vec<_> = children.iter().map(|(n, _)| n.as_str()).collect();
    anyhow::bail!("child {name} not found, children={names:?}");
}

async fn interop_client(endpoint: &str) -> anyhow::Result<()> {
    let pki = temp_dir("interop_client")?;
    let client = build_client(&pki, true)?;
    let probe = ProbeClient::connect(
        client,
        endpoint,
        SecurityPolicy::None,
        MessageSecurityMode::None,
        IdentityToken::Anonymous,
    )
    .await
    .context("connect third-party server")?;
    let objects = NodeId::new(0, 85u32);
    let partner = find_child(&probe, &objects, "Partner").await?;
    let value = find_child(&probe, &partner, "Value").await?;
    let counter = find_child(&probe, &partner, "Counter").await?;
    let before = probe.read_value(&value).await?;
    let write_status = probe.write_double(&value, 33.25).await?;
    let after = probe.read_value(&value).await?;
    anyhow::ensure!(write_status == StatusCode::Good, "write failed: {write_status}");
    anyhow::ensure!(
        after.value == Some(Variant::Double(33.25)),
        "write/read mismatch: {:?}",
        after.value
    );
    let (sub_id, mut rx, statuses) = probe.subscribe(vec![value.clone(), counter.clone()]).await?;
    anyhow::ensure!(
        statuses.iter().all(|s| s.is_good()),
        "monitored item statuses: {statuses:?}"
    );
    let deadline = Instant::now() + Duration::from_secs(4);
    let mut counter_updates = Vec::new();
    while Instant::now() < deadline && counter_updates.len() < 2 {
        if let Ok(Some(event)) = tokio::time::timeout(Duration::from_millis(300), rx.recv()).await {
            if event.node_id == counter {
                counter_updates.push(event.value.value.clone());
            }
        }
    }
    anyhow::ensure!(
        counter_updates.len() >= 2,
        "expected counter notifications from asyncua server, got {counter_updates:?}"
    );
    println!(
        "INTEROP_CLIENT_OK value_before={:?} value_after={:?} counter_updates={:?} sub_id={sub_id}",
        before.value, after.value, counter_updates
    );
    probe.disconnect().await?;
    Ok(())
}

#[tokio::main(flavor = "multi_thread")]
async fn main() -> anyhow::Result<()> {
    let _ = tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::from_default_env())
        .try_init();
    let args: Vec<String> = std::env::args().collect();
    match args.get(1).map(String::as_str) {
        None => self_test().await,
        Some("serve") => serve().await,
        Some("interop-client") => {
            let endpoint = args.get(2).context("missing endpoint")?;
            interop_client(endpoint).await
        }
        Some(other) => anyhow::bail!("unknown mode: {other}"),
    }
}