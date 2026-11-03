use anyhow::Result;
use comm_config::{load_config, load_points, validate_config, validate_points};
use comm_opcua::run_server;

fn main() -> Result<()> {
    let app = load_config("config/server.toml")?;
    let points = load_points("config/points.toml")?;

    validate_config(&app)?;
    validate_points(&points)?;

    println!("应用: {}", app.application.name);
    println!("Object 数量: {}", points.objects.len());
    println!("Variable 数量: {}", points.points.len());

    run_server(&app, &points)?;

    Ok(())
}
