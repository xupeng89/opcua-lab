# DTSP 数据源适配器（过渡实现）

> 状态（2026-12-24）：`crates/comm-dtsp-source` 是迁移前遗留的**过渡实现**，当前未接入 `apps/opcua-server` 运行期（`SourceKind` 只有 `simulation` / `static` / `modbus`），仅保留 crate 自身 8 个单测；原 `apps/opcua-server/tests/source.rs` 的 fake DTSP producer 端到端用例已随旧集成测试目录移除。
>
> **目标架构**：后续 DTSP 对接收敛到 `crates/comm-points`（配置/映射契约）与 `crates/comm-simulation`（值获取/写回/生命周期），并退役 `comm-dtsp-source`，详见 [`DTSP对接收敛目标.md`](./DTSP对接收敛目标.md)。**T10.1 已在 `comm-points` 落地 `DtspMapping` 契约**（支持嵌套结构/结构数组/可选字段，`Union` 明确不在范围）；本文记录尚未迁移的过渡实现行为，供 T10.2 对照；退役前不再扩展新能力。映射契约与规则见 `docs/DTSP-点位映射契约.md`；真实 DTSP 环境手工验收尚未执行。

## 1. 边界与依赖

过渡 Crate `crates/comm-dtsp-source` 只依赖 `comm-core`、`comm-points`，不依赖 `comm-opcua`：

- 适配器不直接操作 `UA_Server`，上行只通过 `CollectorHandle` → `PointUpdateSink` → 生命周期写入共享 `PointStore`；
- 下行只消费 `comm_core::WriteBackQueue`（OPC UA Write / Methods 在 `PointStore::write_external` 成功后入队），通过 `DtspWriteHandler` 回调下发 DTSP；
- 真实 DTSP 业务模型与 SDK 不在本仓库，适配层通过发布句柄与写回调 Trait 隔离：真实 DTSP 回调线程调用 `DtspHandle`，DTSP 写入接口实现 `DtspWriteHandler`。收敛后这组接口迁入 `comm-simulation`，应用接线见 T10.3。

## 2. 代码结构

| 文件 | 职责 |
| --- | --- |
| `crates/comm-dtsp-source/src/lib.rs` | Crate 说明与公开类型导出 |
| `crates/comm-dtsp-source/src/mapping.rs` | 从 `PointsConfig` 构建 `dtsp_id ↔ point_id` 映射；校验标量/枚举/数组/Structure 字段类型、长度、枚举码与结构字段顺序 |
| `crates/comm-dtsp-source/src/source.rs` | `DtspSource`（实现 `PointValueSource`）、`DtspHandle`（回调线程发布句柄）、`DtspWriteHandler` / `DtspWriteError`、独立写回线程、诊断统计快照与单测 |

公共 API：

```rust
pub trait DtspWriteHandler: Send {
    fn apply_write(&mut self, dtsp_id: &str, value: &PointValue) -> Result<(), DtspWriteError>;
}

impl DtspSource {
    pub fn new<H>(name: impl Into<String>, handler: H) -> (Self, DtspHandle)
    where H: DtspWriteHandler + 'static;
    pub fn with_forward_interval(self, interval: Duration) -> Self;
}

impl DtspHandle {
    pub fn publish(&self, dtsp_id: impl AsRef<str>, value: PointValue); // Good, 无样本时间
    pub fn publish_with_time(&self, dtsp_id: impl AsRef<str>, value: PointValue, source_time: SystemTime);
    pub fn publish_with_quality(&self, dtsp_id: impl AsRef<str>, value: PointValue, quality: PointQuality, source_time: Option<SystemTime>);
    pub fn publish_bad(&self, dtsp_id: impl AsRef<str>); // 断线/失败降级
    pub fn stats(&self) -> DtspStatsSnapshot;
}
```

`DtspWriteHandler` 对 `FnMut(&str, &PointValue) -> Result<(), DtspWriteError> + Send` 有 blanket impl，测试与轻量集成可直接用闭包。

## 3. 配置与校验

- `crates/comm-points/src/points.rs`：`PointConfig` 与 `StructFieldConfig` 新增可选 `dtsp = { id = "<DTSP 唯一 ID>" }`；`expand_structs()` 把字段级 `dtsp` 复制到展开后的子点位。
- `crates/comm-points/src/validator.rs`：`dtsp.id` 拒绝 NUL、空白/首尾空白后为空；同一配置内 DTSP 点位 ID 必须唯一；`telemetry`/`status` 配置 `dtsp` 时禁止 `access = read_write`。
- 未配置 `dtsp` 的点位不参与 DTSP 映射。
- `docs/dtsp_points_sample.toml` 已补充 15 个点位的契约映射并通过 `cargo run -q -p comm-points --example check_points -- docs/dtsp_points_sample.toml`（Object 2 / Variable 15）。

## 4. 上行与合并

- `DtspHandle::publish*` 是 DTSP 回调线程入口：只在 `CollectorHandle` 完整样本缓存上短暂持锁，不做网络操作、不等待写回或长计算。
- `comm-core` 的 `CollectorHandle::publish_sample` 把缓存改为 `HashMap<String, PointValueUpdate>`，同一点位只保留最新一份 `(value, quality, source_time)`；`publish` / `publish_with_time` 保持原签名作为 `Good` 包装。
- 适配器循环按转发节拍调用 `CollectorSource::drain_pending()` 并逐条 `sink.send`；`PointUpdateSink` 由生命周期写入共享 `PointStore` 与历史，订阅由服务端统一处理。内存上限与点位数成正比，不随生产速率增长。
- 值映射校验：标量类型精确匹配；Double / DoubleArray / Structure 内 Double 必须有限；String / Structure 内 String 不允许 NUL；DoubleArray / Int32Array 必须非空且长度等于配置 `initial_value` 长度；枚举码必须在 `[[enums]]` 变体值中；Structure 字段数量、顺序/名称、类型与枚举码必须与 `[[struct_types]]` 一致。
- 校验失败或未知/已删除 `dtsp_id`：不向 `PointStore` 传非法值或错误类型；已映射点位改为发布 `Bad`（保留当前代次最近有效值/源时间，从未有效时用 `PointStore` 当前值 + 本地失败检测时间），并计入 `invalid_samples` / `dropped_unknown`。

## 5. 质量、失败与恢复

- `publish_bad(dtsp_id)`：保留最近有效值与其 `source_time` 发布 `Bad`；当前代次尚无有效样本时使用映射重建时从 `PointStore` 缓存的当前值，`source_time = None`（生命周期回退为失败检测本地时间）；恢复必须等新的合法样本发布，旧值不会直接翻回 `Good`。
- `publish_with_quality` 可显式传 `Uncertain` / `Bad` 与样本时间；`Bad` 不更新最近有效值缓存。
- 写回调拒绝/失败：对当前代次仍匹配的点位发布 `Bad`（保留缓存值/源时间）并计入 `write_rejected`；不无限重试。
- `DtspStatsSnapshot` 提供 `published / coalesced / invalid_samples / dropped_unknown / discarded_samples / mapped_points / mapping_generation / write_applied / write_rejected / write_dropped`，用于日志与测试。

## 6. 写回线程

- `DtspSource::run` 使用 `thread::scope` 启动独立写回线程：轮询 `WriteBackQueue::drain()`，按当前 generation 映射校验点位存在、`access = read_write`、值类型匹配、代次仍有效后调用 `handler.apply_write(dtsp_id, &value)`。
- 慢写回调只阻塞写回线程，不阻塞上行样本转发；DTSP 回调线程本身也不等待写回。
- 只读点位、未映射/已删除点位、类型不匹配写回、旧代次请求均丢弃并记录日志/计数；队列满丢最旧由 `comm-core::WriteBackQueue` 保证（容量 256），不持久化重放。

## 7. 热重载（generation）

1. 适配器循环检测 `context.generation()` 变化。
2. 在映射写锁内：丢弃 `CollectorSource` 中旧代次待转发样本（`discard_pending`），按新 `points.toml` 重建映射，清空并从 `PointStore` 当前值重置最近有效值缓存。回调线程在映射读锁上发布，因此不会出现旧样本在清空后混入新映射的窗口。
3. 写回线程发现 generation 变化后先 drain 并丢弃旧代次写回队列，等待新映射生效后再处理后续请求；`point_id` 相同但 `dtsp_id` 改变时，旧请求不会发往新映射。
4. 行为总结：
   - 新增点位：新映射生效后可发布；
   - 删除点位：旧 `dtsp_id` 样本计入 `dropped_unknown`，不再发布到旧点位；旧缓存清除；
   - 类型变更点位：旧类型样本校验失败并发布 `Bad`（值为新配置缓存值），新类型合法样本才恢复 `Good`；
   - 映射构建失败（如重复 `dtsp_id`）：记录错误并使用空映射，不向未知点位发布。

## 8. 测试与验收状态

当前保留的 `crates/comm-dtsp-source/src/source.rs` 单测（8 个）：

1. 高频 200 次同点位发布合并为最新完整值/质量/源时间；
2. `publish_bad` 保留最近有效值与源时间、无有效样本用 `None` 时间、新样本恢复 `Good`；
3. 类型不匹配、未知枚举码、数组长度/NaN 校验失败发布 `Bad` 不覆盖上次有效值；
4. Structure 字段顺序与枚举码校验；
5. generation 变化丢弃旧样本，覆盖新增、删除、类型变更点位行为；
6. 写回只路由映射可写点位，丢弃只读/未知/类型错误请求，回调拒绝发布 `Bad`；
7. 慢写回调不阻塞样本转发；
8. generation 变化丢弃旧待写回请求，后续请求使用新映射 `dtsp_id`。

`comm-core` 有 2 个单测覆盖完整样本合并与 `discard_pending`；`comm-points` 有 2 个单测覆盖 `dtsp` 配置校验与结构体字段展开。

**已移除的端到端测试（迁移前历史）**：原 `apps/opcua-server/tests/source.rs` 的 3 个 fake DTSP producer 端到端用例已随旧 `apps/opcua-server/tests` 目录整体移除，当前不再作为已验证证据。T10.3 在收敛完成后需以新路径恢复等价端到端测试，覆盖：

- 真实 OPC UA Server + `DtspSource` + fake DTSP producer：正常更新、Read/Subscription 的 Good/Bad 质量与精确源时间戳、断开时保留最近有效值且质量降 `Bad`、新合法样本恢复 `Good`；
- 真实 OPC UA Client 写入 `read_write` 设定值点位：`PointStore` 更新、独立写回线程触发写回调并收到正确 `dtsp_id` 与值、DTSP 再次发布权威值后 Read 值与源时间戳更新；
- generation 热重载：旧代次待写回请求被丢弃、旧 DTSP ID 样本不再更新点位、新 DTSP ID 样本与写入路由到新映射。

**已知类型边界**：T10.1 的 `comm-points::DtspMapping` 已支持嵌套结构、结构数组（`value_rank = 1`）、可选字段、字段数值数组，并明确 `Union` 不在范围；但**过渡实现 `comm-dtsp-source/src/mapping.rs` 仍只支持标量、枚举、`DoubleArray` / `Int32Array` 及结构中的标量字段**，嵌套结构/结构数组/`optional` 字段仍会被拒绝。T10.2 迁入 `comm-simulation` 时改为消费 `comm-points::DtspMapping`，以新契约为准。

真实 DTSP 环境手工验收（未执行，T10.4）：

- 当前仓库/执行环境没有真实 DTSP 进程与 SDK，无法执行真实后端联调；未伪造验收通过记录。
- 接入真实 DTSP 时需替换契约占位 ID，接入真实回调线程调用 `DtspHandle::publish_with_time` / `publish_bad`，实现 `DtspWriteHandler` 对接真实写入接口，并记录：DTSP 版本与配置、正常/断线/恢复、源时间戳精度、写回受理与拒绝、热重载行为及结果。
