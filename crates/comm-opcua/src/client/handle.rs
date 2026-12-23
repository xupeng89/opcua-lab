//! 客户端会话句柄：对 `AsyncClient` 的最小封装。
//!
//! 上层（TUI / 后续前端）只持有 `ClientHandle`，所有 `comm-opcua::client`
//! 业务入口统一接受 `&ClientHandle`。`Deref` 仅保留给协议级集成测试与内部
//! 适配代码，不作为业务层调用入口。

use std::{fmt, ops::Deref};

use anyhow::Result;
use open62541::{AsyncClient, ua};

use crate::SERVER_STATUS_STATE_NODE_ID;

/// OPC UA 客户端会话句柄。
pub struct ClientHandle {
    client: AsyncClient,
}

impl ClientHandle {
    pub(crate) fn new(client: AsyncClient) -> Self {
        Self { client }
    }

    /// 为需要自定义 `ClientBuilder` 的高级调用方或协议级测试包装底层客户端。
    ///
    /// 常规连接优先使用 [`super::connect_checked`] / [`super::connect_with_discovery`]；
    /// 业务层函数仍通过 `&ClientHandle` 访问，不直接接触 `AsyncClient`。
    #[must_use]
    pub fn from_async(client: AsyncClient) -> Self {
        Self { client }
    }

    pub(crate) fn raw(&self) -> &AsyncClient {
        &self.client
    }

    /// 读取标准 `ServerStatus.State` 节点，确认会话仍可响应读请求。
    pub async fn probe_server_state(&self) -> Result<()> {
        let node = ua::NodeId::numeric(0, SERVER_STATUS_STATE_NODE_ID);
        self.client.read_value(&node).await?;
        Ok(())
    }

    /// 关闭会话与底层连接。
    pub async fn disconnect(self) {
        self.client.disconnect().await;
    }
}

impl Deref for ClientHandle {
    type Target = AsyncClient;

    fn deref(&self) -> &Self::Target {
        &self.client
    }
}

impl fmt::Debug for ClientHandle {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ClientHandle").finish_non_exhaustive()
    }
}
