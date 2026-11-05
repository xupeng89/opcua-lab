use anyhow::Result;
use comm_config::{
    OpcuaConnections, OpcuaRole, load_config, load_points, validate_config, validate_points,
};
use comm_opcua::run_server;
use std::path::Path;

fn main() -> Result<()> {
    let server_path = Path::new("config/server.toml");
    let app = load_config(server_path)?;
    let points_path = Path::new("config/points.toml");
    let points = load_points(points_path)?;

    validate_config(&app)?;
    validate_points(&points)?;

    // 应用层负责从整份配置里提取 OPC UA 角色配置，协议层只看到 UA 连接。
    let opcua = OpcuaConnections::from_config(&app, OpcuaRole::Server);
    run_server(&opcua, &points, Some(points_path), Some(server_path))?;

    Ok(())
}
