//! `opcua-lds`：独立的标准 OPC UA LDS（Local Discovery Server / DiscoveryServer）。
//!
//! 与业务 `opcua-server` 完全分离：独立进程、独立配置文件（默认 `config/lds.toml`）、
//! 独立端口（默认 4840）。业务 Server 通过 `discovery.lds.enabled = true` 向本服务
//! 周期注册，Client 通过 `FindServers` / `FindServersOnNetwork` 发现可连接的 Server。

use std::path::PathBuf;

use anyhow::{Context, Result, bail};
use comm_config::{LdsServiceConfig, load_lds_service_config};
use comm_opcua::DiscoveryServer;

mod tui;

const DEFAULT_CONFIG: &str = "config/lds.toml";

#[derive(Debug, Clone, PartialEq, Eq)]
struct Args {
    config: PathBuf,
    tui: bool,
    help: bool,
}

fn parse_args<I>(args: I) -> Result<Args>
where
    I: IntoIterator<Item = String>,
{
    let mut config = PathBuf::from(DEFAULT_CONFIG);
    let mut tui = false;
    let mut help = false;
    let mut iter = args.into_iter();
    while let Some(arg) = iter.next() {
        match arg.as_str() {
            "--tui" => tui = true,
            "-h" | "--help" => help = true,
            "-c" | "--config" => {
                let value = iter.next().context("--config 缺少配置文件路径")?;
                config = PathBuf::from(value);
            }
            other if other.starts_with("--config=") => {
                let value = &other["--config=".len()..];
                if value.is_empty() {
                    bail!("--config 缺少配置文件路径");
                }
                config = PathBuf::from(value);
            }
            other => bail!("未知参数: {other}（使用 --help 查看用法）"),
        }
    }
    Ok(Args { config, tui, help })
}

fn usage() -> String {
    format!(
        "opcua-lds {version} — 独立 OPC UA LDS（Local Discovery Server）\n\
         \n\
         用法:\n  \
           opcua-lds [--config <path>] [--tui]\n\
         \n\
         选项:\n  \
           -c, --config <path>   LDS 配置文件路径（默认 {DEFAULT_CONFIG}）\n  \
               --tui             启动服务并打开 TUI，实时列出当前已注册的服务\n  \
           -h, --help            显示本帮助\n\
         \n\
         说明:\n  \
           仅提供 SecurityPolicy None / 匿名通道的标准发现服务：RegisterServer /\n  \
           RegisterServer2 / FindServers / FindServersOnNetwork / GetEndpoints。\n  \
           业务 Server 通过 discovery.lds.enabled = true 与 discovery.lds.url 向本服务注册。",
        version = env!("CARGO_PKG_VERSION")
    )
}

fn main() -> Result<()> {
    let args = parse_args(std::env::args().skip(1))?;
    if args.help {
        println!("{}", usage());
        return Ok(());
    }
    let config = load_lds_service_config(&args.config)?;
    run(config, args.tui)
}

fn run(config: LdsServiceConfig, with_tui: bool) -> Result<()> {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .context("创建 LDS 运行时失败")?;
    runtime.block_on(async move {
        let server = DiscoveryServer::start(config.clone())
            .await
            .with_context(|| {
                format!(
                    "启动独立 LDS 失败（监听 {}:{}；若端口被占用先用 lsof -nP -iTCP:{} -sTCP:LISTEN 找到旧实例并停止）",
                    config.server.host, config.server.port, config.server.port
                )
            })?;
        comm_core::log_out!(
            "[LDS] 独立发现服务已启动: {}（SecurityPolicy=None / 匿名）",
            server.endpoint_url()
        );
        comm_core::log_out!(
            "[LDS] 注册表: TTL {}s，容量 {}，清理周期 {}s",
            config.registry.ttl_secs,
            config.registry.max_servers,
            config.registry.cleanup_interval_secs
        );
        if with_tui {
            let tui_result = tui::run(&server, &config).await;
            comm_core::log_out!("[LDS] TUI 已退出，正在关闭发现服务...");
            server.shutdown().await;
            comm_core::log_out!("[LDS] 已停止");
            return tui_result;
        }
        wait_for_shutdown_signal().await;
        comm_core::log_out!("[LDS] 收到停止信号，正在关闭发现服务...");
        server.shutdown().await;
        comm_core::log_out!("[LDS] 已停止");
        Ok::<(), anyhow::Error>(())
    })?;
    Ok(())
}

async fn wait_for_shutdown_signal() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        let mut term = signal(SignalKind::terminate()).ok();
        let mut hup = signal(SignalKind::hangup()).ok();
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {},
            _ = async {
                if let Some(stream) = term.as_mut() {
                    stream.recv().await;
                } else {
                    std::future::pending::<()>().await;
                }
            } => {},
            _ = async {
                if let Some(stream) = hup.as_mut() {
                    stream.recv().await;
                } else {
                    std::future::pending::<()>().await;
                }
            } => {},
        }
    }
    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_args_supports_default_and_explicit_config() {
        assert_eq!(
            parse_args(Vec::<String>::new()).unwrap(),
            Args {
                config: PathBuf::from(DEFAULT_CONFIG),
                tui: false,
                help: false,
            }
        );
        assert_eq!(
            parse_args(vec!["--config".to_owned(), "custom/lds.toml".to_owned()]).unwrap(),
            Args {
                config: PathBuf::from("custom/lds.toml"),
                tui: false,
                help: false,
            }
        );
        assert_eq!(
            parse_args(vec!["--config=custom/lds.toml".to_owned()]).unwrap(),
            Args {
                config: PathBuf::from("custom/lds.toml"),
                tui: false,
                help: false,
            }
        );
        assert!(parse_args(vec!["--help".to_owned()]).unwrap().help);
    }

    #[test]
    fn parse_args_supports_tui_flag() {
        let args = parse_args(vec!["--tui".to_owned()]).unwrap();
        assert!(args.tui);
        assert_eq!(args.config, PathBuf::from(DEFAULT_CONFIG));
        let args = parse_args(vec![
            "--tui".to_owned(),
            "--config=custom/lds.toml".to_owned(),
        ])
        .unwrap();
        assert!(args.tui);
        assert_eq!(args.config, PathBuf::from("custom/lds.toml"));
    }

    #[test]
    fn parse_args_rejects_unknown_and_missing_config() {
        assert!(parse_args(vec!["--unknown".to_owned()]).is_err());
        assert!(parse_args(vec!["--config".to_owned()]).is_err());
        assert!(parse_args(vec!["--config=".to_owned()]).is_err());
    }

    #[test]
    fn usage_mentions_default_config() {
        let text = usage();
        assert!(text.contains(DEFAULT_CONFIG));
        assert!(text.contains("RegisterServer"));
        assert!(text.contains("--tui"));
    }
}
