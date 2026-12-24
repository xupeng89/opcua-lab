# DTSP 数据源适配器

> 状态（2026-12-24）：T10.1（`comm-points` 映射契约）与 T10.2（`comm-simulation` 值源/写回/生命周期）已完成。运行期入口与 fake 端到端测试尚未接线（T10.3），当前 `apps/opcua-server` 的 `SourceKind` 仍只有 `simulation` / `static` / `modbus`；`crates/comm-dtsp-source` 是待 T10.3 退役的旧过渡 crate（9 个单测，不再扩展）。真实 DTSP 环境手工验收（T10.4）尚未执行。
>
> 架构目标与任务拆分见 [`DTSP对接收敛目标.md`](./DTSP对接收敛目标.md)；映射契约与规则见 [`DTSP-点位映射契约.md`](./DTSP-点位映射契约.md)。

## 1. 边界与依赖

DTSP 适配器位于 `crates/comm-simulation/src/dtsp.rs`，由 `comm_simulation` 根导出 `DtspSource` / `DtspHandle` / `DtspWriteHandler` / `DtspWriteError` / `DtspStatsSnapshot`。它只依赖 `comm-core`、`comm-points`，不依赖 `comm-opcua` 或 `comm-config`：

- 适配器不直接操作 `UA_Server`，上行只通过 `CollectorHandle` → `PointUpdateSink` → 生命周期写入共享 `PointStore`；
- 下行只消费 `comm_core::WriteBackQueue`（OPC UA Write / Methods 在 `PointStore::write_external` 成功后入队），通过 `DtspWriteHandler` 回调下发 DTSP；
- 真实 DTSP 业务模型与 SDK 不在本仓库，适配层通过发布句柄与写回调 Trait 隔离：真实 DTSP 回调线程调用 `DtspHandle`，DTSP 写入接口实现 `DtspWriteHandler`。应用接线见 T10.3；
- 旧 `crates/comm-dtsp-source` 保留在 workspace 直到 T10.3 删除；其旧 `mapping.rs` 不再作为契约来源，也不接入运行期。

## 2. 代码结构

| 文件 | 职责 |
| --- | --- |
| `crates/comm-points/src/dtsp.rs` | DTSP 映射契约：`DtspMapping`、点位规格、递归结构/枚举规格、`dtsp_id ↔ point_id` 双向索引与构建错误 |
| `crates/comm-simulation/src/dtsp.rs` | `DtspSource`（实现 `PointValueSource`）、`DtspHandle`（回调线程发布句柄）、`DtspWriteHandler` / `DtspWriteError`、独立写回线程、generation 热重载、样本校验、诊断统计快照 |
| `crates/comm-simulation/tests/dtsp.rs` | 11 个 DTSP 集成测试：迁移旧过渡实现的 9 个测试 + 嵌套结构/可选字段/字段数组与映射重建失败恢复 2 个测试 |
| `crates/comm-dtsp-source` | 迁移前遗留的过渡实现（9 个自有单测），T10.3 删除；不得再新增能力 |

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

## 3. 配置与映射契约

- `crates/comm-points/src/points.rs`：`PointConfig` 与 `StructFieldConfig` 提供可选 `dtsp = { id = "<DTSP 唯一 ID>" }`；`expand_structs()` 把字段级 `dtsp` 复制到展开后的子点位，并显式拒绝 `data_type = "struct"` 结构语法糖的点位级 `dtsp`。
- `crates/comm-points/src/validator.rs`：`dtsp.id` 拒绝 NUL、空白/首尾空白后为空；同一配置内 DTSP 点位 ID 必须唯一；`telemetry`/`status` 配置 `dtsp` 时禁止 `access = read_write`。
- `comm-simulation` 在首次启动及每次 generation 变化时直接调用 `DtspMapping::from_points(&PointsConfig)` 构建当前映射，不自行解释 `dtsp`、结构类型或枚举定义；构建失败记录错误并切换到空映射（该 generation 不向未知点位发布或写回）。
- 未配置 `dtsp` 的点位不参与 DTSP 映射。
- `docs/dtsp_points_sample.toml` 已补充 15 个点位的契约映射并通过 `cargo run -q -p comm-points --example check_points -- docs/dtsp_points_sample.toml`（Object 2 / Variable 15 / DTSP 映射 15）。

## 4. 上行与合并

- `DtspHandle::publish*` 是 DTSP 回调线程入口：只在 `CollectorHandle` 完整样本缓存上短暂持锁，不做网络操作、不等待写回或长计算。
- `comm-core` 的 `CollectorHandle::publish_sample` 把缓存改为 `HashMap<String, PointValueUpdate>`，同一点位只保留最新一份 `(value, quality, source_time)`；`publish` / `publish_with_time` 保持原签名作为 `Good` 包装。
- 适配器循环按转发节拍调用 `CollectorSource::drain_pending()` 并逐条 `sink.send`；`PointUpdateSink` 由生命周期写入共享 `PointStore` 与历史，订阅由服务端统一处理。内存上限与点位数成正比，不随生产速率增长。
- 值映射校验按 `comm_points::DtspMapping` 规格执行：
  - 顶层标量精确匹配；Double 必须有限；String 不允许 NUL；顶层 `DoubleArray` / `Int32Array` 必须非空且长度等于配置 `initial_value` 长度；枚举码必须在 `[[enums]]` 变体值中；
  - `Structure` 字段必须按 `[[struct_types]]` 顺序匹配，必填字段缺失/类型不符/多余字段/未知枚举码均失败；`optional` 字段可省略或显式 `StructureFieldValue::Null`；
  - 结构字段支持 Boolean / Int32 / Int64 / Double / String / Enum、一维 `DoubleArray` / `Int32Array`（非空；Double 元素有限；无类型级固定长度）、嵌套 Structure、一维 Structure 数组（`value_rank = 1`，非空且逐元素递归校验）；`Union` 不在当前配置类型模型与映射范围；
  - 任一字段校验失败则整条样本失败，不写入 `PointStore`。
- 校验失败或未知/已删除 `dtsp_id`：不向 `PointStore` 传非法值或错误类型；已映射点位改为发布 `Bad`（保留当前代次最近有效值/源时间，从未有效时用 `PointStore` 当前值 + 本地失败检测时间），并计入 `invalid_samples` / `dropped_unknown`。

## 5. 质量、失败与恢复

- `publish_bad(dtsp_id)`：保留最近有效值与其 `source_time` 发布 `Bad`；当前代次尚无有效样本时使用映射重建时从 `PointStore` 缓存的当前值，`source_time = None`（生命周期回退为失败检测本地时间）；恢复必须等新的合法样本发布，旧值不会直接翻回 `Good`。
- `publish_with_quality` 可显式传 `Uncertain` / `Bad` 与样本时间；`Bad` 不更新最近有效值缓存。
- 写回调拒绝/失败：对当前代次仍匹配的点位发布 `Bad`（保留缓存值/源时间）并计入 `write_rejected`；不无限重试。
- `DtspStatsSnapshot` 提供 `published / coalesced / invalid_samples / dropped_unknown / discarded_samples / mapped_points / mapping_generation / write_applied / write_rejected / write_dropped`，用于日志与测试。

## 6. 写回线程

- `DtspSource::run` 使用 `thread::scope` 启动独立写回线程：轮询 `WriteBackQueue::drain()`，按当前 generation 的 `DtspMapping` 校验点位存在、`writable` 为 true、值与类型/`write_limits` 匹配、代次仍有效后调用 `handler.apply_write(dtsp_id, &value)`。
- 慢写回调只阻塞写回线程，不阻塞上行样本转发；DTSP 回调线程本身也不等待写回。
- 只读点位、未映射/已删除点位、类型不匹配/越界写回、旧代次请求均丢弃并记录日志/计数；队列满丢最旧由 `comm-core::WriteBackQueue` 保证（容量 256），不持久化重放。

## 7. 热重载（generation）

1. 适配器循环检测 `context.generation()` 变化。
2. 在映射写锁内：丢弃 `CollectorSource` 中旧代次待转发样本（`discard_pending`），从新 `PointsConfig` 调用 `DtspMapping::from_points` 重建映射，清空并从 `PointStore` 当前值重置最近有效值缓存。回调线程在映射读锁上发布，因此不会出现旧样本在清空后混入新映射的窗口。
3. 写回线程发现 generation 变化后先 drain 并丢弃旧代次写回队列，等待新映射生效后再处理后续请求；`point_id` 相同但 `dtsp_id` 改变时，旧请求不会发往新映射。
4. 行为总结：
   - 新增点位：新映射生效后可发布；
   - 删除点位：旧 `dtsp_id` 样本计入 `dropped_unknown`，不再发布到旧点位；旧缓存清除；
   - 类型变更点位：旧类型样本校验失败并发布 `Bad`（值为新配置缓存值），新类型合法样本才恢复 `Good`；
   - 映射构建失败（如重复 `dtsp_id`）：记录错误并使用空映射，不向未知点位发布；后续 generation 构建成功可恢复。

## 8. 测试与验收状态

当前 `crates/comm-simulation/tests/dtsp.rs` 的 11 个测试：

1. 高频 200 次同点位发布合并为最新完整值/质量/源时间；
2. `publish_bad` 保留最近有效值与源时间、无有效样本用 `None` 时间、新样本恢复 `Good`；
3. 类型不匹配、未知枚举码、数组长度/NaN 校验失败发布 `Bad` 不覆盖上次有效值；
4. Structure 字段顺序与枚举码校验；
5. generation 变化丢弃旧样本，覆盖新增、删除、类型变更点位行为；
6. 写回只路由映射可写点位，丢弃只读/未知/类型错误请求，回调拒绝发布 `Bad`；
7. 写回遵循配置 `write_limits`（越界丢弃、边界允许）；
8. 慢写回调不阻塞样本转发；
9. generation 变化丢弃旧待写回请求，后续请求使用新映射 `dtsp_id`；
10. 嵌套 Structure / Structure 数组 / `optional` 字段缺省或 Null / 字段一维数值数组变长与非法值校验；
11. 映射构建失败切换空映射，并在下一 generation 构建成功后恢复。

旧 `crates/comm-dtsp-source` 仍保留自身 9 个单测直至 T10.3 删除；它们不代表最终运行期实现。`comm-core` 有 2 个单测覆盖完整样本合并与 `discard_pending`；`comm-points` 有 `dtsp_mapping.rs` 12 个契约测试。

**已移除的端到端测试（迁移前历史）**：原 `apps/opcua-server/tests/source.rs` 的 3 个 fake DTSP producer 端到端用例已随旧 `apps/opcua-server/tests` 目录整体移除，当前不再作为已验证证据。T10.3 在收敛完成后需以新路径恢复等价端到端测试，覆盖：

- 真实 OPC UA Server + `DtspSource` + fake DTSP producer：正常更新、Read/Subscription 的 Good/Bad 质量与精确源时间戳、断开时保留最近有效值且质量降 `Bad`、新合法样本恢复 `Good`；
- 真实 OPC UA Client 写入 `read_write` 设定值点位：`PointStore` 更新、独立写回线程触发写回调并收到正确 `dtsp_id` 与值、DTSP 再次发布权威值后 Read 值与源时间戳更新；
- generation 热重载：旧代次待写回请求被丢弃、旧 DTSP ID 样本不再更新点位、新 DTSP ID 样本与写入路由到新映射。

**已知类型边界**：`comm-simulation` 消费的 `comm-points::DtspMapping` 已支持嵌套结构、结构数组（`value_rank = 1`）、可选字段与字段数值数组，并明确 `Union` 不在当前配置类型模型与映射范围；服务端应用尚未接线（T10.3）。

真实 DTSP 环境手工验收（未执行，T10.4）：

- 当前仓库/执行环境没有真实 DTSP 进程与 SDK，无法执行真实后端联调；未伪造验收通过记录。
- 接入真实 DTSP 时需替换契约占位 ID，接入真实回调线程调用 `DtspHandle::publish_with_time` / `publish_bad`，实现 `DtspWriteHandler` 对接真实写入接口，并记录：DTSP 版本与配置、正常/断线/恢复、源时间戳精度、写回受理与拒绝、热重载行为及结果。