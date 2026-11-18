use anyhow::{Result, bail};
use comm_config::{
    OpcuaConnections, OpcuaRole, load_config, load_points, validate_config, validate_points,
};
use comm_opcua::{PointValueSource, SimulationSource, StaticSource, run_server_with_source};
use std::path::Path;

/// 解析 `--source <simulation|static>`；缺省 simulation，保持既有启动行为。
fn parse_source(args: impl Iterator<Item = String>) -> Result<Box<dyn PointValueSource + Send>> {
    let mut kind = "simulation".to_owned();
    let mut args = args.peekable();
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--source" => {
                let Some(value) = args.next() else {
                    bail!("--source 需要一个取值：simulation 或 static");
                };
                kind = value;
            }
            other => bail!("未知参数 {other}；用法：opcua-server [--source simulation|static]"),
        }
    }
    match kind.as_str() {
        "simulation" => Ok(Box::new(SimulationSource::default())),
        "static" => Ok(Box::new(StaticSource)),
        other => bail!("未知数据源 {other}；可选 simulation 或 static"),
    }
}

fn main() -> Result<()> {
    let source = parse_source(std::env::args().skip(1))?;

    let server_path = Path::new("config/server.toml");
    let app = load_config(server_path)?;
    let points_path = Path::new("config/points.toml");
    let points = load_points(points_path)?;

    validate_config(&app)?;
    validate_points(&points)?;

    println!("[Source] 数据源: {}", source.name());

    // 应用层负责从整份配置里提取 OPC UA 角色配置，协议层只看到 UA 连接。
    let opcua = OpcuaConnections::from_config(&app, OpcuaRole::Server);
    run_server_with_source(
        &opcua,
        &points,
        Some(points_path),
        Some(server_path),
        source,
    )?;

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::parse_source;

    #[test]
    fn default_source_is_simulation() {
        let source = parse_source(std::iter::empty()).unwrap();
        assert_eq!(source.name(), "Simulation");
    }

    #[test]
    fn static_source_is_selectable() {
        let source = parse_source(["--source", "static"].into_iter().map(String::from)).unwrap();
        assert_eq!(source.name(), "Static");
    }

    #[test]
    fn unknown_source_and_args_are_rejected() {
        assert!(parse_source(["--source", "plc"].into_iter().map(String::from)).is_err());
        assert!(parse_source(["--source"].into_iter().map(String::from)).is_err());
        assert!(parse_source(["--foo"].into_iter().map(String::from)).is_err());
    }
}
