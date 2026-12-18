use anyhow::Result;
use comm_config::{load_config, validate_config};
use std::env;

fn main() -> Result<()> {
    let path = env::args()
        .nth(1)
        .unwrap_or_else(|| "config/server_8840.toml".to_string());

    println!("检查配置: {path}");

    let config = load_config(&path)?;

    validate_config(&config)?;

    println!("配置检查通过");
    println!("应用: {}", config.application.name);
    println!("连接数量: {}", config.connections.len());

    for connection in &config.connections {
        println!("  {} - enabled={}", connection.id(), connection.enabled());
    }

    Ok(())
}
