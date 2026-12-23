//! 内置 LDS Server 的受限实现。
//!
//! async-opcua 0.20.1 服务端 controller 对 `RegisterServer` / `RegisterServer2` /
//! `FindServersOnNetwork` 直接返回 `BadServiceUnsupported`（仅 `FindServers` 返回自身），
//! 不提供内嵌 LDS。上游 async-opcua 未提供内嵌 LDS 服务；标准 LDS 改由独立进程
//! `opcua-lds`（`crate::discovery_server`）提供，这里保留旧入口并显式报错，避免静默假装启动成功。

use anyhow::{Result, bail};
pub use comm_config::LdsServerConfig;

#[derive(Clone, Debug)]
pub struct LdsServer {
    endpoint: String,
}

impl LdsServer {
    /// 启动内置 LDS（当前版本不支持，返回明确错误）。
    pub fn start(_config: &LdsServerConfig) -> Result<Self> {
        bail!(
            "async-opcua 0.20.1 服务端不提供内嵌 LDS Server（RegisterServer/FindServersOnNetwork \
             返回 BadServiceUnsupported）；请关闭 lds_server.enabled，改为单独启动标准 LDS：\
             cargo run -p opcua-lds -- --config config/lds.toml，并在 discovery.lds 配置中指向它"
        )
    }

    pub fn endpoint(&self) -> &str {
        &self.endpoint
    }
}
