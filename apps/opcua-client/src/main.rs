use anyhow::Result;
use comm_config::{OpcuaRole, load_config, validate_config};
use comm_opcua::{
    client::SubscriptionOptions,
    managed::{ManagedConnection, run_managed_connection},
    reliability::ReliabilitySettings,
    security::SecuritySettings,
};
use tokio::{sync::mpsc, task::LocalSet};

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<()> {
    let app = load_config("config/client.toml")?;
    validate_config(&app)?;

    let connections = app
        .enabled_opcua_connections(OpcuaRole::Client)
        .map(|(id, opcua)| {
            Ok(ManagedConnection {
                id: id.to_owned(),
                endpoint: opcua.endpoint.clone(),
                namespace_uris: opcua.namespace_uris.clone(),
                namespace_aliases: opcua.namespace_aliases.clone(),
                subscription: SubscriptionOptions::from_config(opcua.subscription.as_ref())?,
                reliability: ReliabilitySettings::from_config(opcua.reliability.as_ref())?,
                security: SecuritySettings::from_config(opcua)?,
                discovery: opcua.discovery.clone(),
            })
        })
        .collect::<Result<Vec<_>>>()?;
    anyhow::ensure!(!connections.is_empty(), "未找到启用的 OPC UA Client 配置");

    let (tx, mut rx) = mpsc::unbounded_channel();
    // 每个连接各跑一个独立的重连/订阅循环；CLI 静默消费事件。
    let local = LocalSet::new();
    local
        .run_until(async move {
            for connection in connections {
                tokio::task::spawn_local(run_managed_connection(connection, tx.clone()));
            }
            drop(tx);

            loop {
                tokio::select! {
                    Some(_) = rx.recv() => {}
                    result = tokio::signal::ctrl_c() => {
                        result?;
                        break;
                    }
                }
            }
            Ok::<(), anyhow::Error>(())
        })
        .await
}
