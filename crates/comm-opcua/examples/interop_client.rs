//! 互操作验证客户端：连接 `prototypes/async_opcua_probe/interop/asyncua_server.py` 等第三方服务端。

use std::{collections::HashMap, time::Duration};

use comm_config::OpcuaConfig;
use comm_opcua::client::{
    ClientHandle, SubscriptionOptions, SubscriptionSession, browse_objects, resolve_namespace,
};
use opcua::types::{StatusCode, Variant};
use tokio::sync::mpsc;

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let endpoint = std::env::args()
        .nth(1)
        .unwrap_or_else(|| "opc.tcp://127.0.0.1:48420/".to_owned());
    let config = OpcuaConfig {
        endpoint,
        application_uri: "urn:opcua-lab:interop-client".to_owned(),
        namespace_uris: vec!["urn:asyncua:interop".to_owned()],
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
    let security = comm_opcua::security::SecuritySettings::from_config(&config)?;
    let client = ClientHandle::connect(&config, &security).await?;
    let ns = resolve_namespace(&client, "urn:asyncua:interop").await?;
    let nodes = browse_objects(&client, ns).await?;
    let value_node = nodes
        .get("Partner.Value")
        .ok_or_else(|| anyhow::anyhow!("未找到 Partner.Value，发现: {:?}", nodes.keys()))?
        .clone();
    let counter_node = nodes
        .get("Partner.Counter")
        .ok_or_else(|| anyhow::anyhow!("未找到 Partner.Counter"))?
        .clone();

    let before = client.read_value(&value_node).await?;
    let status = client
        .write_value(&value_node, Variant::Double(34.5))
        .await?;
    anyhow::ensure!(status == StatusCode::Good, "写入被拒绝: {status}");
    let after = client.read_value(&value_node).await?;
    anyhow::ensure!(
        after.value == Some(Variant::Double(34.5)),
        "写入后读回不一致: {:?}",
        after.value
    );

    let (tx, mut rx) = mpsc::channel(16);
    let subscription = SubscriptionSession::start(
        &client,
        &[("Partner.Counter".to_owned(), counter_node)],
        tx,
        SubscriptionOptions::default(),
    )
    .await?;
    let update = tokio::time::timeout(Duration::from_secs(5), rx.recv())
        .await
        .map_err(|_| anyhow::anyhow!("等待订阅更新超时"))?
        .ok_or_else(|| anyhow::anyhow!("订阅通道已关闭"))?;
    println!(
        "RUST_CLIENT_OK value_before={:?} value_after={:?} counter_update={:?}",
        before.value, after.value, update.value
    );
    subscription.shutdown().await;
    client.disconnect().await?;
    Ok(())
}
