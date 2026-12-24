use anyhow::Result;
use comm_points::{DtspMapping, load_points, validate_points};

fn main() -> Result<()> {
    let path = std::env::args()
        .nth(1)
        .unwrap_or_else(|| "config/points.toml".into());

    let config = load_points(&path)?;
    validate_points(&config)?;
    let dtsp_mapping = DtspMapping::from_points(&config)?;

    println!("点位配置检查通过");
    println!("Object 数量: {}", config.objects.len());
    println!("Variable 数量: {}", config.points.len());
    println!("DTSP 映射数量: {}", dtsp_mapping.len());

    for point in &config.points {
        // 结构体已在加载阶段展开，这里只剩标量/数组点位，initial_value 恒为 Some。
        let initial = point
            .initial_value
            .as_ref()
            .map_or_else(|| "<无>".to_owned(), ToString::to_string);

        println!("{} / {} = {}", point.parent, point.id, initial);
    }

    Ok(())
}
