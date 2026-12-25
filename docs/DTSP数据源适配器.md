# DTSP 数据源适配器

> 状态（2026-12-24）：T10.1（`comm-points` 映射契约）、T10.2（`comm-simulation` 值源/写回/生命周期）与 T10.3（`apps/opcua-server` 接线、Server TUI 透传、fake 端到端测试与旧 crate 退役）均已完成。`apps/opcua-server` 已支持 `--source dtsp`；真实 DTSP SDK 尚未在仓库内提供，应用边界当前使用明确拒绝写入的占位写回调，真实 DTSP 环境手工验收（T10.4）尚未执行。
>
> 架构目标与任务拆分见 [`DTSP对接收敛目标.md`](./DTSP对接收敛目标.md)；映射契约与规则见 [`DTSP-点位映射契约.md`](./DTSP-点位映射契约.md)。

## 1. 边界与依赖

DTSP 适配器位于 `crates/comm-simulation/src/dtsp.rs`，由 `comm_simulation` 根导出 `DtspSource` / `DtspHandle` / `DtspWriteHandler` / `DtspWriteError` / `DtspStatsSnapshot`。它只依赖 `comm-core`、`comm-points`，不依赖 `comm-opcua` 或 `comm-config`：

- 适配器不直接操作 OPC UA Server，上行只通过 `CollectorHandle` → `PointUpdateSink` → 生命周期写入共享 `PointStore`；
- 下行只消费 `comm_core::WriteBackQueue`（OPC UA Server 在 `PointStore::write_external` 成功后将 `PointWriteRequest` 入队，见 `comm-opcua/src/server/node_manager.rs` 与 `lifecycle.rs`），通过 `DtspWriteHandler` 回调下发 DTSP；
- 真实 DTSP 业务模型与 SDK 不在本仓库，适配层通过发布句柄与写回调 Trait 隔离：真实 DTSP 回调线程调用 `DtspHandle`，DTSP 写入接口实现 `DtspWriteHandler`；`apps/opcua-server/src/dtsp.rs` 是应用接线边界，当前未接入真实 SDK 时使用明确拒绝写入的占位处理器；
- 旧 `crates/comm-dtsp-source` 已在 T10.3 删除，workspace、`Cargo.lock` 与 CI 不再引用它。

## 2. 代码结构

| 文件 | 职责 |
| --- | --- |
| `crates/comm-points/src/dtsp.rs` | DTSP 映射契约：`DtspMapping`、点位规格、递归结构/枚举规格、`dtsp_id ↔ point_id` 双向索引与构建错误 |
| `crates/comm-simulation/src/dtsp.rs` | `DtspSource`（实现 `PointValueSource`）、`DtspHandle`（回调线程发布句柄）、`DtspWriteHandler` / `DtspWriteError`、独立写回线程、generation 热重载、样本校验、诊断统计快照 |
| `crates/comm-simulation/tests/dtsp.rs` | 11 个 DTSP 集成测试：迁移旧过渡实现的 9 个测试 + 嵌套结构/可选字段/字段数组与映射重建失败恢复 2 个测试 |
| `apps/opcua-server/src/dtsp.rs` | 应用接线边界：校验 `DtspMapping` 非空、构造 `DtspSource`；未接入真实 SDK 时的占位 `DtspWriteHandler` 明确拒绝写入并说明日志 |
| `apps/opcua-server/tests/dtsp.rs` | 5 个端到端测试（另 1 个 `#[ignore]` helper）：fake DTSP 子进程验证 Read/Subscription/Bad 恢复/Client Write 写回/generation 热重载/时钟偏移与跨发布间隔陈旧，以及真实 `opcua-server --source dtsp` 启动冒烟 |
| `crates/comm-opcua/src/server/node_manager.rs` / `lifecycle.rs` | OPC UA Write 成功后入队 `WriteBackQueue`，并把队列注入 Server 供数据源写回线程消费；points 文件监听支持纯 DTSP 映射 generation 热更新，并可与 `[history]`、点位/数据源 `stale_after_ms` 阈值热更新组合应用 |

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
   - 生产触发路径：`run_server_with_source` 每秒检查 `points.toml`；当变化涉及新增/删除 `[points.dtsp]` 映射或修改 `dtsp.id` 时，更新共享 `points_config` 并递增 generation。该变更可与 `[history]`、点位级 `stale_after_ms`、数据源级 `simulation`/`modbus`/`dtsp.stale_after_ms` 组合一次应用（阈值变化原地刷新服务端逐点策略，不重建 Server/会话/订阅）；完整点位结构/类型/访问级别等修改仍需重启 Server（T12 已修正 TUI/文档提示，完整增量热更新仍未实现）。
4. 行为总结：
   - 新增点位：新映射生效后可发布；
   - 删除点位：旧 `dtsp_id` 样本计入 `dropped_unknown`，不再发布到旧点位；旧缓存清除；
   - 类型变更点位：旧类型样本校验失败并发布 `Bad`（值为新配置缓存值），新类型合法样本才恢复 `Good`；
   - 映射构建失败（如重复 `dtsp_id`）：记录错误并使用空映射，不向未知点位发布；后续 generation 构建成功可恢复。

## 8. 测试与验收状态

`crates/comm-simulation/tests/dtsp.rs` 的 11 个单元/集成测试：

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

`comm-core` 有 2 个单测覆盖完整样本合并与 `discard_pending`；`comm-points` 有 `dtsp_mapping.rs` 12 个契约测试；`comm-opcua` 的 `server::lifecycle` 有 `HotReloadPlan` 分类单测，覆盖纯 DTSP 映射、历史、陈旧阈值及组合热更新，以及解析/校验失败（含 `stale_after_ms = 0`）保留旧配置。

**端到端测试（T10.3 已恢复）**：`apps/opcua-server/tests/dtsp.rs` 使用子进程运行真实 `run_server_with_source` + `DtspSource` + fake DTSP producer/写回调（文件命令/状态/写日志/gate），父进程使用 async-opcua `ClientHandle` / `SubscriptionSession` 验证：

- 正常更新、Read/Subscription 的 Good/Bad 质量与精确源时间戳、断开时保留最近有效值且质量降 `Bad`、新合法样本恢复 `Good`；
- 真实 OPC UA Client 写入 `read_write` 设定值点位：`PointStore` 更新、写回队列触发写回调并收到正确 `dtsp_id` 与值、DTSP 再次发布权威值后 Read 值与源时间戳更新；
- generation 热重载：改写 `points.toml` 中同一点位的 `dtsp.id` 后，旧代次待写回请求被丢弃、旧 DTSP ID 样本不再更新点位、新 DTSP ID 样本与写入路由到新映射；
- 时间边界与陈旧降级（T19）：DTSP 源时间早于/超前本机 1 小时均按本地接收时刻判定新鲜度并保留原 SourceTimestamp；订阅发布间隔（900ms）大于点位/数据源阈值（600ms）时，初始 Good 仍送达，下一发布周期送达一次 Uncertain 且保留最后值与源时间，新 Good 样本恢复 Good；
- 启动冒烟：真实 `opcua-server --config ... --points ... --source dtsp` 进程可启动、初始点位可读且日志提示真实 SDK 尚未注入。

**服务端陈旧降级与时间边界（T19 已恢复）**：async-opcua 服务端已恢复逐点/数据源/全局阈值优先级的 Read 与 Subscription 陈旧降级（仅 `Good → Uncertain`，保留值与 SourceTimestamp，后台 `100ms` 清扫仅在质量转换时推送）；上述 `dtsp_time_boundaries_drive_stale_with_long_publish_interval` 与 `comm-opcua/tests/stale_threshold.rs` 覆盖时钟偏移、跨发布间隔与阈值热更新，详见 `docs/时间语义与陈旧判定.md`。

**已知类型边界**：`comm-simulation` 消费的 `comm-points::DtspMapping` 已支持嵌套结构、结构数组（`value_rank = 1`）、可选字段与字段数值数组，并明确 `Union` 不在当前配置类型模型与映射范围；服务端应用已接线（T10.3），真实 SDK 适配仍待 T10.4。

真实 DTSP 环境手工验收（未执行，T10.4）：

- 当前仓库/执行环境没有真实 DTSP 进程与 SDK，无法执行真实后端联调；未伪造验收通过记录。
- 接入真实 DTSP 时需替换契约占位 ID，在 `apps/opcua-server/src/dtsp.rs` 边界注入回调线程调用 `DtspHandle::publish_with_time` / `publish_bad`，用真实写入接口实现 `DtspWriteHandler`，并记录：DTSP 版本与配置、正常/断线/恢复、源时间戳精度、写回受理与拒绝、热重载行为及结果。
