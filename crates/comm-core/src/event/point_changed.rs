//! 点位变化事件：写入侧产生，订阅侧消费。
//!
//! 事件只描述"哪个点位变成了什么样"，不含任何协议或传输语义。

use crate::point::PointState;

#[derive(Debug, Clone)]
pub struct PointEvent {
    pub id: String,
    pub state: PointState,
}

#[derive(Debug, Clone)]
pub enum RuntimeEvent {
    PointChanged(PointEvent),
    Shutdown,
}
