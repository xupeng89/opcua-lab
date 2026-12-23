//! 轻量性能冒烟：1000 点位启动、顺序读写与批量读写吞吐（debug 构建，用于迁移回归对比而非正式基准）。

use std::{collections::HashMap, time::Duration, time::Instant};

use comm_config::OpcuaConfig;
use comm_core::PointStore;
use comm_opcua::{
    client::{ClientHandle, NodeRef, read_values, resolve_namespace, write_values},
    security::SecuritySettings,
    server::{start_server_instance, sync_points_to_store},
};
use comm_points::PointsConfig;
use opcua::types::{DataValue, Variant};
use tokio_util::sync::CancellationToken;

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    const POINTS: usize = 1000;
    const SEQUENTIAL_OPS: usize = 200;
    const BATCH_ROUNDS: usize = 5;

    let port = std::net::TcpListener::bind("127.0.0.1:0")?
        .local_addr()?
        .port();
    let config = OpcuaConfig {
        endpoint: format!("opc.tcp://127.0.0.1:{port}/opcua-lab"),
        application_uri: "urn:opcua-lab:perf-smoke".to_owned(),
        namespace_uris: vec!["urn:opcua-lab:perf".to_owned()],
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
    };
    let mut toml_text = String::from(
        "[[objects]]\nid = \"fleet\"\nbrowse_name = \"Fleet\"\ndisplay_name = \"Fleet\"\n",
    );
    for index in 0..POINTS {
        toml_text.push_str(&format!(
            "\n[[points]]\nid = \"p{index}\"\nparent = \"fleet\"\nbrowse_name = \"P{index}\"\ndisplay_name = \"P{index}\"\ndata_type = \"int32\"\ninitial_value = {index}\naccess = \"read_write\"\n"
        ));
    }
    let points: PointsConfig = toml::from_str(&toml_text)?;
    let store = PointStore::new(2048);
    sync_points_to_store(&store, &points)?;

    let started = Instant::now();
    let cancel = CancellationToken::new();
    let server =
        start_server_instance(&config, &points, store.clone(), cancel.child_token()).await?;
    let setup_ms = started.elapsed().as_millis();
    tokio::time::sleep(Duration::from_millis(400)).await;

    let security = SecuritySettings::from_config(&config)?;
    let client = ClientHandle::connect(&config, &security).await?;
    let ns = resolve_namespace(&client, "urn:opcua-lab:perf").await?;
    let nodes: Vec<NodeRef> = (0..POINTS)
        .map(|index| NodeRef::string(ns, &format!("p{index}")))
        .collect();

    // 顺序写/读（单请求往返）。
    let started = Instant::now();
    for index in 0..SEQUENTIAL_OPS {
        client
            .write_value(&nodes[0], Variant::Int32(index as i32))
            .await?;
    }
    let sequential_write = started.elapsed();

    let started = Instant::now();
    for _ in 0..SEQUENTIAL_OPS {
        client.read_value(&nodes[0]).await?;
    }
    let sequential_read = started.elapsed();

    // 批量写/读（每批 1000 点位）。
    let started = Instant::now();
    for round in 0..BATCH_ROUNDS {
        let writes: Vec<(NodeRef, DataValue)> = nodes
            .iter()
            .enumerate()
            .map(|(index, node)| {
                (
                    node.clone(),
                    DataValue::new_now(Variant::Int32((round * POINTS + index) as i32)),
                )
            })
            .collect();
        let results = write_values(&client, &writes).await?;
        anyhow::ensure!(
            results.iter().all(|item| item.status.is_good()),
            "批量写入出现非 Good 状态"
        );
    }
    let batch_write = started.elapsed();

    let started = Instant::now();
    for _ in 0..BATCH_ROUNDS {
        let values = read_values(&client, &nodes).await?;
        anyhow::ensure!(
            values.iter().all(|item| item.status.is_good()),
            "批量读取出现非 Good 状态"
        );
    }
    let batch_read = started.elapsed();

    let seq_write_qps = SEQUENTIAL_OPS as f64 / sequential_write.as_secs_f64();
    let seq_read_qps = SEQUENTIAL_OPS as f64 / sequential_read.as_secs_f64();
    let batch_write_points = (BATCH_ROUNDS * POINTS) as f64 / batch_write.as_secs_f64();
    let batch_read_points = (BATCH_ROUNDS * POINTS) as f64 / batch_read.as_secs_f64();
    let build = if cfg!(debug_assertions) {
        "debug"
    } else {
        "release"
    };
    println!(
        "PERF_SMOKE points={POINTS} server_setup_ms={setup_ms} seq_write_qps={seq_write_qps:.1} seq_read_qps={seq_read_qps:.1} batch_write_points_per_s={batch_write_points:.1} batch_read_points_per_s={batch_read_points:.1} build={build}"
    );

    client.disconnect().await?;
    cancel.cancel();
    server.shutdown().await?;
    Ok(())
}
