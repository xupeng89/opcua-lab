use anyhow::Result;
use comm_config::{load_points, validate_points};

fn main() -> Result<()> {
    let path = std::env::args()
        .nth(1)
        .unwrap_or_else(|| "config/points.toml".into());

    let config = load_points(&path)?;
    validate_points(&config)?;

    println!("点位配置检查通过");
    println!("Object 数量: {}", config.objects.len());
    println!("Variable 数量: {}", config.points.len());

    for point in &config.points {
        println!("{} / {} = {}", point.parent, point.id, point.initial_value);
    }

    Ok(())
}
