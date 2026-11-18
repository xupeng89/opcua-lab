//! LDS 发现自检：向 LDS 发 FindServers，打印登记的服务器与端点清单。
//!
//! 用法：先有一台 LDS（applicationType = DiscoveryServer 的 OPC UA Server，
//! 标准端口 4840；本工程端到端测试里的 MiniLds 就是一台），再
//! `cargo run -p comm-opcua --example lds_check -- opc.tcp://127.0.0.1:4840`。
//! 不带参数时查默认 `opc.tcp://127.0.0.1:4840`。

use anyhow::Result;
use comm_opcua::lds::{LdsConfig, find_servers_on_network, query_lds};
use std::time::Duration;

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<()> {
    let url = std::env::args()
        .nth(1)
        .unwrap_or_else(|| LdsConfig::DEFAULT_URL.to_owned());
    let config = LdsConfig {
        enabled: true,
        url: Some(url.clone()),
        timeout_ms: Some(5_000),
        ..LdsConfig::default()
    };

    let report = query_lds(&config, Duration::from_secs(3)).await?;
    println!("{}", report.summary());
    for device in &report.devices {
        println!(
            "  {:<40} name={} uri={} policy={}",
            device.endpoint,
            device.name,
            device.server_uri,
            device.policy_label()
        );
        for endpoint in &device.endpoints {
            println!("    - {}", endpoint.summary());
        }
    }

    // FindServersOnNetwork 只有 LDS-ME（开多播）才支持；普通 LDS 按不支持降级。
    let network_url = url.clone();
    let network = tokio::task::spawn_blocking(move || {
        find_servers_on_network(&network_url, 100, Duration::from_secs(5))
    })
    .await?;
    match network {
        Ok(records) if records.is_empty() => {
            println!("FindServersOnNetwork: 0 record(s)");
        }
        Ok(records) => {
            println!("FindServersOnNetwork: {} record(s)", records.len());
            for record in records {
                println!(
                    "  #{} {} → {} [{}]",
                    record.record_id,
                    record.server_name,
                    record.discovery_url,
                    record.capabilities.join(", ")
                );
            }
        }
        Err(error) => println!("FindServersOnNetwork: 不支持或失败（{error:#}）"),
    }

    Ok(())
}
