//! 外部写入 → 设备侧回写通道。
//!
//! 上层（OPC UA 服务端、MQTT 桥）把客户端写入落到 `PointStore` 之后，若该点位
//! 同时绑定了现场设备（Modbus 等），还需要把新值下发给设备。这条通道只搬运
//! 「哪个点位被写成了什么」，设备侧自己决定能不能写、怎么编码——协议细节
//! 不进入 `comm-core`。
//!
//! 队列有界：设备侧不在线时丢弃最旧请求，避免内存随写入无限增长。

use crate::PointValue;
use std::{
    collections::VecDeque,
    sync::{Arc, Mutex},
};

/// 尚未下发到设备的一次写入。
#[derive(Debug, Clone)]
pub struct PointWriteRequest {
    pub point_id: String,
    pub value: PointValue,
}

const MAX_PENDING: usize = 256;

/// 写入回写队列；克隆共享同一份缓冲。
#[derive(Clone, Debug, Default)]
pub struct WriteBackQueue {
    pending: Arc<Mutex<VecDeque<PointWriteRequest>>>,
}

impl WriteBackQueue {
    pub fn new() -> Self {
        Self::default()
    }

    /// 入队；队列满时丢弃最旧请求并返回丢弃数，便于调用方按需告警。
    pub fn push(&self, request: PointWriteRequest) -> usize {
        let mut pending = self.pending.lock().unwrap_or_else(|err| err.into_inner());
        let dropped = usize::from(pending.len() >= MAX_PENDING);
        if dropped == 1 {
            pending.pop_front();
        }
        pending.push_back(request);
        dropped
    }

    /// 取走当前全部请求；设备侧每轮采集后调用一次。
    pub fn drain(&self) -> Vec<PointWriteRequest> {
        let mut pending = self.pending.lock().unwrap_or_else(|err| err.into_inner());
        pending.drain(..).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::{PointWriteRequest, WriteBackQueue};
    use crate::PointValue;

    fn request(id: &str) -> PointWriteRequest {
        PointWriteRequest {
            point_id: id.into(),
            value: PointValue::Double(1.0),
        }
    }

    #[test]
    fn queue_drops_oldest_when_full() {
        let queue = WriteBackQueue::new();
        for index in 0..=super::MAX_PENDING {
            queue.push(request(&format!("P{index}")));
        }
        let drained = queue.drain();
        assert_eq!(drained.len(), super::MAX_PENDING);
        assert_eq!(drained[0].point_id, "P1", "最旧请求应被丢弃");
        assert!(queue.drain().is_empty());
    }
}
