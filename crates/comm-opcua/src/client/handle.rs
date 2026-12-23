//! 客户端会话句柄：对 `AsyncClient` 的最小封装。
//!
//! 上层（TUI / 后续前端）只持有 `ClientHandle`，心跳探测与断开会话由本类型
//! 提供；底层客户端函数当前仍接受 `&AsyncClient`，过渡期通过 `Deref` 兼容，
//! 集成测试也可以继续使用原始客户端。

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
