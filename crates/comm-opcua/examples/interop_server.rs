//! 互操作验证服务端：供 `prototypes/async_opcua_probe/interop/asyncua_client.py` 等第三方客户端连接。

use std::{collections::HashMap, time::Duration};

use comm_config::OpcuaConfig;
use comm_core::{PointQuality, PointStore, PointValue};
use comm_opcua::server::{start_server_instance, sync_points_to_store};
use comm_points::PointsConfig;
use tokio_util::sync::CancellationToken;

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let port: u16 = std::env::args()
        .nth(1)
        .and_then(|value| value.parse().ok())
        .unwrap_or(48430);
    let config = OpcuaConfig {
        endpoint: format!("opc.tcp://127.0.0.1:{port}/opcua-lab"),
        application_uri: "urn:opcua-lab:interop-server".to_owned(),
        namespace_uris: vec!["urn:opcua-lab:interop".to_owned()],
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
    let points: PointsConfig = toml::from_str(
        r#"
[[objects]]
id = "probe"
browse_name = "Probe"
display_name = "Probe"

[[points]]
id = "value"
parent = "probe"
browse_name = "Value"
display_name = "Value"
data_type = "double"
initial_value = 25.0
access = "read_write"

[[points]]
id = "counter"
parent = "probe"
browse_name = "Counter"
display_name = "Counter"
data_type = "int32"
initial_value = 0
access = "read_only"

[[points]]
id = "readonly"
parent = "probe"
browse_name = "ReadOnly"
display_name = "ReadOnly"
data_type = "int32"
initial_value = 7
access = "read_only"
"#,
    )?;
    let store = PointStore::new(64);
    sync_points_to_store(&store, &points)?;
    let cancel = CancellationToken::new();
    let server =
        start_server_instance(&config, &points, store.clone(), cancel.child_token()).await?;
    println!("INTEROP_SERVER_READY {}", server.endpoint());

    let counter_store = store.clone();
    let counter_cancel = cancel.clone();
    let ticker = tokio::spawn(async move {
        let mut value = 0i32;
        loop {
            tokio::select! {
                _ = counter_cancel.cancelled() => break,
                _ = tokio::time::sleep(Duration::from_millis(100)) => {
                    value = value.wrapping_add(1);
                    let _ = counter_store.update_with_quality_at(
                        "counter",
                        PointValue::Int32(value),
                        PointQuality::Good,
                        Some(std::time::SystemTime::now()),
                    );
                }
            }
        }
    });

    let _ = tokio::signal::ctrl_c().await;
    cancel.cancel();
    let _ = ticker.await;
    server.shutdown().await?;
    Ok(())
}
