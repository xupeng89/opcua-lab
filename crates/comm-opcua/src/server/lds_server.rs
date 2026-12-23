//! 内置 LDS Server 的受限实现。
//!
//! async-opcua 0.20.1 服务端 controller 对 `RegisterServer` / `RegisterServer2` /
//! `FindServersOnNetwork` 直接返回 `BadServiceUnsupported`（仅 `FindServers` 返回自身），
//! 不提供内嵌 LDS。上游 async-opcua 未提供内嵌 LDS 服务；迁移后无法等价提供，
//! 这里显式返回 `Unsupported`，避免静默假装启动成功。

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
             返回 BadServiceUnsupported）；请配置外部 LDS 或关闭 lds_server.enabled"
        )
    }

    pub fn endpoint(&self) -> &str {
        &self.endpoint
    }
}
