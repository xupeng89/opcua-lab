//! 启动前置检查：Server 子进程要绑的端口是否已经被占用。
//!
//! TUI 自己 spawn `opcua-server`，所以端口冲突的表现是「子进程起来就退出」——
//! 用户看到只是 `Server process exited`，得自己去 `lsof`。这里提前探一次，
//! 把「哪个端口、被哪个 PID 占着、用什么命令清掉」直接打出来。
//!
//! 只认 `enabled = true` 的 Server 角色连接：它们正是子进程要绑的全部端口。

use anyhow::{Result, bail};
use comm_config::{AppConfig, OpcuaRole};
use std::{io::ErrorKind, net::TcpListener, process::Command};

/// 从 `opc.tcp://host:port` 解析出 `(host, port)`；IPv6 支持 `[::1]:4840` 形式。
pub fn parse_endpoint_port(endpoint: &str) -> Option<(String, u16)> {
    let rest = endpoint
        .strip_prefix("opc.tcp://")
        .or_else(|| endpoint.strip_prefix("opc.tcp:"))
        .unwrap_or(endpoint);
    // 去掉路径部分（UA 端点一般不带，但配置里可能写了）。
    let authority = rest.split('/').next()?;

    if let Some(stripped) = authority.strip_prefix('[') {
        // [v6]:port
        let (host, tail) = stripped.split_once(']')?;
        let port = tail.strip_prefix(':')?.parse().ok()?;
        return Some((host.to_owned(), port));
    }

    let (host, port) = authority.rsplit_once(':')?;
    if host.is_empty() {
        return None;
    }
    Some((host.to_owned(), port.parse().ok()?))
}

/// 该连接是否已经被别的进程监听。
fn is_port_in_use(host: &str, port: u16) -> Result<Option<Vec<String>>> {
    match TcpListener::bind((host, port)) {
        // 能绑上说明空闲；立刻释放，不留任何状态。
        Ok(listener) => {
            drop(listener);
            Ok(None)
        }
        Err(error) if error.kind() == ErrorKind::AddrInUse => Ok(Some(listening_pids(port))),
        Err(error) => bail!("无法检查端口 {host}:{port}（{error}）"),
    }
}

/// 用 lsof 找占用者 PID；拿不到就返回空列表（不影响主流程）。
fn listening_pids(port: u16) -> Vec<String> {
    let Ok(output) = Command::new("lsof")
        .args(["-nP", "-t", &format!("-iTCP:{port}"), "-sTCP:LISTEN"])
        .output()
    else {
        return Vec::new();
    };
    String::from_utf8_lossy(&output.stdout)
        .split_whitespace()
        .map(|pid| pid.to_owned())
        .collect()
}

/// 启动前置检查：async-opcua 0.20.1 不提供内嵌 LDS Server，配置里开启会导致子进程一启动就退出。
/// 在拉起子进程前给出明确原因，而不是让用户只看到 `Server process exited`。
pub fn ensure_supported_lds(config: &AppConfig) -> Result<()> {
    let enabled: Vec<(&str, u16)> = config
        .enabled_opcua_connections(OpcuaRole::Server)
        .filter_map(|(id, opcua)| {
            opcua
                .lds_server
                .as_ref()
                .filter(|lds| lds.enabled)
                .map(|lds| (id, lds.port()))
        })
        .collect();
    if enabled.is_empty() {
        return Ok(());
    }
    let list = enabled
        .iter()
        .map(|(id, port)| format!("连接 {id}（端口 {port}）"))
        .collect::<Vec<_>>()
        .join("、");
    bail!(
        "配置启用了内置 LDS（{list}），但 async-opcua 0.20.1 服务端不提供内嵌 LDS Server，opcua-server 会启动失败。请把 lds_server.enabled 改为 false；如需标准 LDS，请另开终端启动独立进程 `cargo run -p opcua-lds -- --config config/lds.toml`，并保持 discovery.lds.enabled = true、url = \"opc.tcp://127.0.0.1:4840\" 向它注册。"
    );
}

/// 检查所有启用的 Server 连接端口（含内置 LDS 端口）；被占用时直接返回可执行的错误说明。
pub fn ensure_ports_free(config: &AppConfig) -> Result<()> {
    let mut conflicts: Vec<(String, u16, Vec<String>, &'static str)> = Vec::new();

    for (id, opcua) in config.enabled_opcua_connections(OpcuaRole::Server) {
        let Some((host, port)) = parse_endpoint_port(&opcua.endpoint) else {
            bail!("{id}: endpoint 里没有可解析的端口（{}）", opcua.endpoint);
        };
        if let Some(pids) = is_port_in_use(&host, port)? {
            conflicts.push((format!("连接 {id}"), port, pids, ""));
        }
        // 内置 LDS 监听所有网卡且带 SO_REUSEPORT：不提前拦，第二个实例会静默抢连接。
        if let Some(lds) = &opcua.lds_server
            && lds.enabled
        {
            let lds_port = lds.port();
            if let Some(pids) = is_port_in_use("0.0.0.0", lds_port)? {
                conflicts.push((
                    format!("内置 LDS · 连接 {id}"),
                    lds_port,
                    pids,
                    "\n    同一主机只允许开启一个内置 LDS，请先停掉占用该端口的进程",
                ));
            }
        }
    }

    if conflicts.is_empty() {
        return Ok(());
    }

    let mut message = String::from("OPC UA Server 端口已被占用，子进程无法启动：\n");
    for (label, port, pids, hint) in conflicts {
        if pids.is_empty() {
            message.push_str(&format!("  端口 {port}（{label}）被其他进程占用\n"));
            message.push_str(&format!("    查占用: lsof -nP -iTCP:{port} -sTCP:LISTEN\n"));
            message.push_str("    清旧实例: pkill -f target/debug/opcua-server\n");
        } else {
            message.push_str(&format!(
                "  端口 {port}（{label}）被 PID {} 占用\n",
                pids.join("、")
            ));
            message.push_str(&format!(
                "    清理: kill {}   或   pkill -f target/debug/opcua-server\n",
                pids.join(" ")
            ));
        }
        message.push_str(hint);
    }
    bail!("{message}");
}

#[cfg(test)]
mod tests {
    use super::{ensure_ports_free, ensure_supported_lds, parse_endpoint_port};
    use comm_config::{AppConfig, ApplicationConfig, ConnectionConfig, OpcuaConfig, OpcuaRole};
    use std::net::TcpListener;

    fn app(endpoint: &str, enabled: bool) -> AppConfig {
        AppConfig {
            application: ApplicationConfig {
                name: "test".into(),
                config_version: 1,
            },
            connections: vec![ConnectionConfig::Opcua {
                id: "main".into(),
                role: OpcuaRole::Server,
                enabled,
                group: None,
                opcua: OpcuaConfig {
                    endpoint: endpoint.into(),
                    application_uri: "urn:test".into(),
                    namespace_uris: vec!["urn:test:ns".into()],
                    namespace_aliases: Default::default(),
                    security_policy: "None".into(),
                    security_mode: "None".into(),
                    subscription: None,
                    reliability: None,
                    security: None,
                    discovery: None,
                    events: None,
                    lds_server: None,
                    mapping_cache_path: None,
                },
            }],
        }
    }

    #[test]
    fn endpoint_port_is_parsed() {
        assert_eq!(
            parse_endpoint_port("opc.tcp://127.0.0.1:8840"),
            Some(("127.0.0.1".into(), 8840))
        );
        assert_eq!(
            parse_endpoint_port("opc.tcp://0.0.0.0:4840/"),
            Some(("0.0.0.0".into(), 4840))
        );
        assert_eq!(
            parse_endpoint_port("opc.tcp://[::1]:4840"),
            Some(("::1".into(), 4840))
        );
        assert_eq!(parse_endpoint_port("opc.tcp://127.0.0.1"), None);
        assert_eq!(parse_endpoint_port(""), None);
    }

    #[test]
    fn occupied_port_is_reported_with_actionable_hint() {
        // 自己占一个端口模拟「旧实例还在」。
        let listener = TcpListener::bind("127.0.0.1:0").expect("占位监听");
        let port = listener.local_addr().unwrap().port();
        let config = app(&format!("opc.tcp://127.0.0.1:{port}"), true);

        let result = ensure_ports_free(&config);
        let Err(error) = result else {
            panic!("端口被占用时应报错");
        };
        let message = format!("{error:#}");
        assert!(message.contains(&port.to_string()), "{message}");
        assert!(message.contains("占用"), "{message}");
        // 拿到占用者 PID 时给的是 kill 命令；拿不到才退回 lsof 自查。
        assert!(
            message.contains("kill ") || message.contains("lsof"),
            "{message}"
        );
        drop(listener);
    }

    #[test]
    fn enabled_builtin_lds_is_rejected_before_spawning_server() {
        let mut config = app("opc.tcp://127.0.0.1:8850", true);
        let Some(ConnectionConfig::Opcua { opcua, .. }) = config.connections.first_mut() else {
            panic!("测试配置应为 OPC UA 连接");
        };
        opcua.lds_server = Some(comm_config::LdsServerConfig {
            enabled: true,
            port: Some(4840),
            cleanup_timeout_secs: Some(60),
            ..Default::default()
        });
        let error = ensure_supported_lds(&config).expect_err("启用内置 LDS 应被提前拒绝");
        let message = format!("{error:#}");
        assert!(message.contains("async-opcua 0.20.1"), "{message}");
        assert!(message.contains("lds_server.enabled"), "{message}");
        assert!(message.contains("4840"), "{message}");

        if let Some(ConnectionConfig::Opcua { opcua, .. }) = config.connections.first_mut()
            && let Some(lds) = opcua.lds_server.as_mut()
        {
            lds.enabled = false;
        }
        assert!(ensure_supported_lds(&config).is_ok());
    }

    #[test]
    fn disabled_connection_is_not_checked() {
        let listener = TcpListener::bind("127.0.0.1:0").expect("占位监听");
        let port = listener.local_addr().unwrap().port();
        let config = app(&format!("opc.tcp://127.0.0.1:{port}"), false);
        // 连接未启用：子进程不会绑这个端口，检查应通过。
        assert!(ensure_ports_free(&config).is_ok());
        drop(listener);
    }

    #[test]
    fn occupied_builtin_lds_port_is_reported() {
        let endpoint_listener = TcpListener::bind("127.0.0.1:0").expect("占位 endpoint");
        let endpoint_port = endpoint_listener.local_addr().unwrap().port();
        drop(endpoint_listener);

        let lds_listener = TcpListener::bind("0.0.0.0:0").expect("占位 LDS");
        let lds_port = lds_listener.local_addr().unwrap().port();

        let mut config = app(&format!("opc.tcp://127.0.0.1:{endpoint_port}"), true);
        if let ConnectionConfig::Opcua { opcua, .. } = &mut config.connections[0] {
            opcua.lds_server = Some(comm_config::LdsServerConfig {
                enabled: true,
                port: Some(lds_port),
                application_uri: None,
                cleanup_timeout_secs: None,
            });
        }

        let error = ensure_ports_free(&config).expect_err("内置 LDS 端口被占用应报错");
        let message = format!("{error:#}");
        assert!(message.contains("内置 LDS"), "{message}");
        assert!(message.contains(&lds_port.to_string()), "{message}");
        assert!(
            message.contains("只允许开启一个内置 LDS"),
            "应提示 LDS 不能重复开启: {message}"
        );
        drop(lds_listener);
    }
}
