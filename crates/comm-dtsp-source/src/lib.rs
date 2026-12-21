//! DTSP 数据源适配器。
//!
//! 适配器位于 DTSP 仿真核心与 `comm-core` 数据源接缝之间：
//! - 上行：DTSP 回调线程通过 [`DtspHandle::publish`] / [`DtspHandle::publish_with_time`]
//!   （或带质量码的入口）推送样本，适配器按 `points.toml` 的 `[points.dtsp] id`
//!   映射为 OPC UA 点位并通过 `CollectorSource` 合并转发到 `PointUpdateSink`；
//! - 下行：OPC UA 写入落到 `PointStore` 后进入 `WriteBackQueue`，适配器在独立写回
//!   线程中按当前 generation 映射调用 [`DtspWriteHandler::apply_write`]；
//! - 热重载：generation 变化时重建映射、丢弃旧代次待转发样本与旧待写回请求；
//!   删除的点位停止发布，类型变更的点位只接受新类型样本；
//! - 失败：DTSP 断线/无效样本通过 `Bad` 质量发布（保留最近有效值，不用旧值伪装新值）。
//!
//! 适配器不依赖 `comm-opcua`，也不直接操作 `UA_Server`；映射规则见
//! `docs/DTSP-点位映射契约.md`。

mod mapping;
mod source;

pub use source::{DtspHandle, DtspSource, DtspStatsSnapshot, DtspWriteError, DtspWriteHandler};
