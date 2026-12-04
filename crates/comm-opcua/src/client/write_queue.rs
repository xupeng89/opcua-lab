//! 写入队列：只缓存可安全重放的写入，重连后按原顺序补发。
//!
//! 判断依据是 [`WriteFailureKind`]：客户端在发送前就拒绝（未连接、会话未激活）
//! 可以排队；连接中途关闭、超时或通信中断的结果未知，重放可能造成重复写，
//! 因此直接丢弃并报告。

use std::collections::VecDeque;
use std::time::Duration;

use open62541::AsyncClient;

use crate::client::write::{PreparedWrite, WriteFailureKind, classify_write_error, write_prepared};

/// 默认队列容量：足够覆盖一次短暂断线的操作，又不至于在服务端长期不可用时无限堆积。
pub const DEFAULT_WRITE_QUEUE_CAPACITY: usize = 256;

/// 一条等待补发的写入。`label` 只用于日志，不参与协议。
#[derive(Debug, Clone)]
pub struct QueuedWrite {
    pub label: String,
    pub write: PreparedWrite,
}

/// 有界 FIFO 写入队列。
#[derive(Debug, Clone)]
pub struct WriteQueue {
    items: VecDeque<QueuedWrite>,
    capacity: usize,
}

impl Default for WriteQueue {
    fn default() -> Self {
        Self::new(DEFAULT_WRITE_QUEUE_CAPACITY)
    }
}

impl WriteQueue {
    #[must_use]
    pub fn new(capacity: usize) -> Self {
        Self {
            items: VecDeque::new(),
            capacity: capacity.max(1),
        }
    }

    /// 入队；队列满时返回 `false` 并丢弃该条目，由调用方负责记日志。
    pub fn push(&mut self, item: QueuedWrite) -> bool {
        if self.items.len() >= self.capacity {
            return false;
        }
        self.items.push_back(item);
        true
    }

    #[must_use]
    pub fn len(&self) -> usize {
        self.items.len()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.items.is_empty()
    }

    #[must_use]
    pub fn capacity(&self) -> usize {
        self.capacity
    }

    /// 清空队列；切换到不同 Server 时必须调用，避免把旧目标的写入发给新目标。
    pub fn clear(&mut self) {
        self.items.clear();
    }

    fn push_front(&mut self, item: QueuedWrite) {
        self.items.push_front(item);
    }

    fn pop_front(&mut self) -> Option<QueuedWrite> {
        self.items.pop_front()
    }
}

/// 单次补发的结果。
#[derive(Debug, Clone)]
pub enum WriteQueueOutcome {
    /// 已成功写入。
    Wrote { label: String },
    /// 明确失败或结果未知，已从队列移除；`reason` 用于日志。
    Dropped { label: String, reason: String },
    /// 仍是连接类错误，条目保留在队首，等下一次重连或重试。
    Blocked { label: String, reason: String },
}

/// 尝试补发队首的一条写入。
///
/// - 成功：移除并返回 `Wrote`
/// - 可重放错误：保留在队首并返回 `Blocked`
/// - 拒绝/结果未知/超时：移除并返回 `Dropped`，绝不重放结果未知的写
pub async fn flush_one(
    client: &AsyncClient,
    queue: &mut WriteQueue,
    timeout: Duration,
) -> Option<WriteQueueOutcome> {
    let item = queue.pop_front()?;
    let label = item.label.clone();

    match tokio::time::timeout(timeout, write_prepared(client, &item.write)).await {
        Ok(Ok(())) => Some(WriteQueueOutcome::Wrote { label }),
        Ok(Err(error)) => {
            let reason = format!("{error:#}");
            match classify_write_error(&error) {
                WriteFailureKind::Retryable => {
                    queue.push_front(item);
                    Some(WriteQueueOutcome::Blocked { label, reason })
                }
                WriteFailureKind::Rejected => Some(WriteQueueOutcome::Dropped {
                    label,
                    reason: format!("服务端拒绝: {reason}"),
                }),
                WriteFailureKind::Unknown => Some(WriteQueueOutcome::Dropped {
                    label,
                    reason: format!("结果未知，未重放: {reason}"),
                }),
            }
        }
        Err(_) => Some(WriteQueueOutcome::Dropped {
            label,
            reason: "写入超时，结果未知，未重放".into(),
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use open62541::ua;

    fn item(label: &str) -> QueuedWrite {
        QueuedWrite {
            label: label.into(),
            write: PreparedWrite {
                node_id: ua::NodeId::numeric(0, 1),
                value: ua::DataValue::new(ua::Variant::scalar(ua::Double::new(1.0))),
            },
        }
    }

    #[test]
    fn queue_is_bounded_and_fifo() {
        let mut queue = WriteQueue::new(2);
        assert!(queue.is_empty());
        assert_eq!(queue.capacity(), 2);

        assert!(queue.push(item("first")));
        assert!(queue.push(item("second")));
        assert!(!queue.push(item("third")));
        assert_eq!(queue.len(), 2);

        assert_eq!(queue.pop_front().unwrap().label, "first");
        assert_eq!(queue.pop_front().unwrap().label, "second");
        assert!(queue.is_empty());
    }

    #[test]
    fn clear_removes_pending_writes() {
        let mut queue = WriteQueue::new(2);
        assert!(queue.push(item("first")));
        queue.clear();
        assert!(queue.is_empty());
    }

    #[test]
    fn zero_capacity_is_clamped_to_one() {
        let mut queue = WriteQueue::new(0);
        assert_eq!(queue.capacity(), 1);
        assert!(queue.push(item("only")));
        assert!(!queue.push(item("overflow")));
    }
}
