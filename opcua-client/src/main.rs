use anyhow::Result;
use comm_config::{load_config, load_points, validate_config, validate_points};
use comm_opcua::run_client;

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<()> {
    let app = load_config("config/client.toml")?;
    let points = load_points("config/points.toml")?;

    validate_config(&app)?;
    validate_points(&points)?;

    println!("应用: {}", app.application.name);
    println!("订阅点位数量: {}", points.points.len());

    run_client(&app, &points).await?;

    Ok(())
}
