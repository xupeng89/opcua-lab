//! mDNS 发现自检：浏览 `_opcua-tcp._tcp.local.`，打印解析到的实例与端点清单。
//!
//! 用法：先起 Server（`cargo run -p opcua-server`，server.toml 里 discovery.mdns.enabled = true），
//! 再 `cargo run -p comm-opcua --example mdns_check`。

use anyhow::Result;
use comm_opcua::mdns::{MdnsConfig, browse_mdns};
use std::time::Duration;

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<()> {
    let config = MdnsConfig {
        enabled: true,
        timeout_ms: Some(5_000),
        ..MdnsConfig::default()
    };

    let report = browse_mdns(&config, Duration::from_secs(3)).await?;
    println!("{}", report.summary());
    for device in &report.devices {
        println!(
            "  {:<40} instance={} host={} policy={}",
            device.endpoint,
            device.instance,
            device.host,
            device.policy_label()
        );
        for endpoint in &device.endpoints {
            println!("    - {}", endpoint.summary());
        }
    }

    Ok(())
}
