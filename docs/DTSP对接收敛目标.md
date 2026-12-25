# DTSP 对接收敛目标

> 状态：**已收敛（2026-12-24）**：T10.1（`comm-points` 映射契约）、T10.2（`comm-simulation` 值源/写回/生命周期）、T10.3（`apps/opcua-server` 接线、Server TUI 透传、fake DTSP 端到端测试与旧 crate 退役）均已完成；仅剩 T10.4 真实 DTSP 环境手工验收（外部阻塞）。旧 `crates/comm-dtsp-source` 已删除，DTSP 对接只保留 `crates/comm-points` 与 `crates/comm-simulation` 两个职责点。

## 1. 目标与职责划分

DTSP 对接只保留两处落点：

| 落点 | 单一职责 | 负责内容 | 不负责内容 |
| --- | --- | --- | --- |
| `crates/comm-points` | **获取配置 / 映射契约** | `[points.dtsp]` 配置模型（点位级与结构字段级）、展开复制、`dtsp.id` 唯一性与可写性校验、DTSP 映射规格（`dtsp_id ↔ point_id` 与类型/权限/限值描述）的构建与校验 | 不持有回调句柄、线程、队列、运行时状态，不依赖 `comm-core` 运行时或 `comm-opcua` |
| `crates/comm-simulation` | **获取值 / 写回 / 生命周期** | `DtspSource`（实现 `PointValueSource`）、`DtspHandle` 发布句柄、`DtspWriteHandler` 写回调、独立写回线程、generation 热重载、统计快照、按映射规格做样本校验与 `Bad` 降级 | 不解析 `points.toml` 细节、不重复实现映射校验规则、不依赖 `comm-opcua` 或 `comm-config` |

边界保持不变：`comm-core`、`comm-points`、`comm-simulation`、其他协议适配器均不依赖 async-opcua；`comm-opcua` 不感知 DTSP。运行时只通过 `PointValueSource` / `PointUpdateSink` / `WriteBackQueue` 衔接。

## 2. 当前现状（已收敛）

| 位置 | 当前内容 | 状态 |
| --- | --- | --- |
| `crates/comm-points` | `DtspPointConfig`、`PointConfig.dtsp`、`StructFieldConfig.dtsp`、`expand_structs()` 复制字段级映射、`validator.rs` 校验 `dtsp.id` 非空/NUL/唯一及 `telemetry`/`status` 只读；`src/dtsp.rs` 提供 `DtspMapping` 只读规格与双向索引，并在 `expand_structs()` 显式拒绝结构语法糖的点位级 `dtsp` | 已完成（T10.1） |
| `crates/comm-simulation` | `SimulationSource`、`StaticSource`；`src/dtsp.rs` 导出 `DtspSource` / `DtspHandle` / `DtspWriteHandler` / `DtspWriteError` / `DtspStatsSnapshot`，含独立写回线程、generation 热重载与统计 | 已完成（T10.2） |
| `apps/opcua-server` | `--source dtsp` 与 `SourceKind::Dtsp`、`src/dtsp.rs` 应用接线边界（构造 `DtspSource`；当前占位 `DtspWriteHandler` 明确拒绝写入并输出日志，真实 SDK 由外部集成边界注入）、`node_manager` 写入成功后将 `PointWriteRequest` 投递 `WriteBackQueue`、`run_server_with_source` 监听 `points.toml` 的纯 DTSP 映射变更并递增 generation | 已完成（T10.3） |
| `apps/opcua-server/tests/dtsp.rs` | fake DTSP 端到端测试：真实 `run_server_with_source` + `DtspSource` + fake producer/写回调子进程，由 async-opcua Client 验证 Read/Subscription、断开恢复、写回与 generation 热重载；另有真实 `opcua-server --source dtsp` 启动冒烟 | 已完成（T10.3） |
| `crates/comm-dtsp-source` | 迁移前过渡实现 | **已删除（T10.3）**；`Cargo.toml`/`Cargo.lock`/CI/活动文档引用已清理 |

## 3. 目标结构

### 3.1 `comm-points`：配置与映射契约

已落地 `crates/comm-points/src/dtsp.rs`（crate 根重导出），提供只读、可克隆/可跨线程传递的映射描述，避免运行时适配器自行解释配置结构：

- `DtspMapping::from_points(&PointsConfig)` 汇总所有带 `dtsp.id` 的点位（含已展开的点位），生成 `dtsp_id` 唯一索引与 `point_id → dtsp 规格` 索引；`iter()` 按配置顺序遍历，`get_by_dtsp_id` / `get_by_point_id` 返回 `Arc<DtspPointSpec>`；
- `DtspPointSpec` 包含 `dtsp_id`、`point_id`、`access`、`writable`、`write_limits: Option<WriteLimits>` 与 `DtspValueSpec`；`DtspValueSpec` 表达顶层标量/枚举/固定长度数组/`Structure`，`DtspStructureSpec` 递归描述字段（`DtspFieldSpec` 含 `name` / `optional` / `DtspFieldValueSpec`）；
- v1 边界已明确：顶层 `DoubleArray` / `Int32Array` 长度取 `initial_value` 且非空；Structure 字段支持标量、枚举、一维数值数组、嵌套结构、一维结构数组（`value_rank = 1`）与 `optional` 字段，字段数值数组与结构数组无类型级固定长度（运行期按一维、非空等规则校验）；`Union` 不在当前配置/协议类型能力内，不提供映射规格；
- `expand_structs()` 保持字段级 `dtsp` 复制语义，并显式拒绝 `data_type = "struct"` 的点位级 `dtsp`（避免展开后静默丢失）；`validator.rs` 保持现有 `dtsp.id` 与只读约束；
- 构建失败返回 `DtspMappingError { point_id, message }`（`Display` 带点位前缀），不在运行时 panic；`check_points` 示例会同时构建映射并报告映射数量。

`comm-points` 不启动线程、不持有 `DtspHandle`、不消费 `PointUpdateSink`，确保配置层可被 `opcua-server`、Server TUI 与未来工具复用。

### 3.2 `comm-simulation`：值获取、写回与生命周期

已落地 `crates/comm-simulation/src/dtsp.rs`（与 `SimulationSource` / `StaticSource` 并列由 crate 根导出）：

- `DtspSource`：实现 `PointValueSource`，构造时接收 `DtspWriteHandler`；运行时从 `SourceRuntimeContext::points()` 与 `comm-points` 的映射规格构建当前 generation 映射（不自行解析 `dtsp` 字段规则）；
- `DtspHandle`：DTSP 回调线程入口，保持 `publish` / `publish_with_time` / `publish_with_quality` / `publish_bad` / `stats` 语义；仅在完整样本缓存上短持锁，不做网络操作或长计算；
- `DtspWriteHandler` / `DtspWriteError`：对 `FnMut(&str, &PointValue) -> Result<(), DtspWriteError> + Send` 的 blanket impl 保留，供真实 DTSP SDK 与测试闭包接入；
- 独立写回线程：消费 `WriteBackQueue`，按当前 generation 映射校验点位存在、可写、类型一致、代次匹配后调用 `apply_write`；慢回调不阻塞上行转发；
- generation 热重载：`context.generation()` 变化时丢弃 `CollectorSource` 旧代次待转发样本与旧写回请求，重建映射并重置最近有效值缓存；行为与现有 `DTSP数据源适配器.md` 第 7 节一致；
- 统计快照：`DTSP数据源适配器.md` 第 5 节列出的计数项保留，供应用日志与验收使用；
- 样本校验：按 `DtspPointSpec` / `DtspValueSpec` / `DtspFieldValueSpec` 递归校验，支持顶层标量/枚举/固定长度非空数值数组/Structure，以及结构字段标量/枚举/一维数值数组/嵌套 Structure/一维 Structure 数组/optional 字段（缺省或 Null）；`Union` 不在范围；写回额外校验 `writable`、类型与 `write_limits`。

`comm-simulation` 仍只依赖 `comm-core`、`comm-points`，不依赖 `comm-opcua`、`comm-config`；不新增网络线程或异步运行时依赖。测试位于 `crates/comm-simulation/tests/dtsp.rs`（迁移旧过渡实现 9 个测试 + 新增 2 个测试）。

### 3.3 应用接线与旧 crate 退役（已完成）

- `apps/opcua-server` 已恢复 DTSP 运行期入口：`SourceKind::Dtsp`、`--source dtsp`、`build_source` 在启用 DTSP 时校验映射非空并构造 `comm_simulation::DtspSource`，与 `SimulationSource`、`StaticSource`、`ModbusSource` 并列；`apps/opcua-server-tui/src/main.rs` 帮助文案与参数提示已包含 `dtsp`，并将 `--source dtsp` 原样透传给子进程；
- 当前仓库未内置真实 DTSP SDK：`apps/opcua-server/src/dtsp.rs` 使用占位 `DtspWriteHandler`，启动日志明确说明需在应用集成边界注入 `DtspHandle` 与 `DtspWriteHandler`，未接入时写回会被拒绝；真实 SDK 适配层留在应用/外部集成边界（回调线程调用 `DtspHandle`，DTSP 写接口实现 `DtspWriteHandler`）；
- 服务端写回链路已恢复：`NodeManager` 在 `PointStore::write_external` 成功后将 `PointWriteRequest { point_id, value }` 投递到 `WriteBackQueue`，`run_server_with_source` 通过内部 `start_server_instance_impl` 将同一队列注入 Server，供 `DtspSource` 独立写回线程消费；
- `run_server_with_source` 的 points 文件监听新增“仅 DTSP 映射变更”分类：新增/删除 `dtsp` 映射或修改 `dtsp.id` 时把新配置写入共享 `points_config` 并递增 generation；T19 起该变更可与 `[history]`、点位/数据源陈旧阈值（`stale_after_ms`）组合一次热更新；完整点位结构/类型/访问级别等配置热重载仍属 T12；
- 已删除 `crates/comm-dtsp-source`，并清理 `Cargo.toml`、`Cargo.lock`、CI 与活动文档引用。

## 4. 任务拆分

| 编号 | 任务 | 验收 |
| --- | --- | --- |
| T10.1 ✅ | `comm-points` 收口配置/映射契约与类型规格（含嵌套/结构数组/可选字段支持或显式拒绝的决策） | 已完成（2026-12-24）：`DtspMapping` + 12 个映射单测 + `check_points` 样例通过 |
| T10.2 ✅ | `comm-simulation` 收口 `DtspSource` / `DtspHandle` / `DtspWriteHandler` / 写回线程 / generation / 统计 | 已完成（2026-12-24）：迁移旧 `comm-dtsp-source` 9 个单测并保持通过，新增嵌套/可选/字段数组与映射失败恢复 2 个测试，共 11 个通过；`comm-simulation` 不新增 `comm-opcua` 依赖 |
| T10.3 ✅ | `apps/opcua-server` 恢复 `--source dtsp` 接线与 fake DTSP 端到端测试，移除 `comm-dtsp-source` | 已完成（2026-12-24）：`--source dtsp`/TUI 透传、`build_source` 接线、`WriteBackQueue` 写回链路与仅 DTSP 映射 generation 热更新落地；`apps/opcua-server/tests/dtsp.rs` 覆盖 Read/Subscription 值质量与源时间戳、断开恢复、Client Write 写回、generation 热重载丢弃旧请求/旧映射失效，以及真实 `opcua-server --source dtsp` 启动冒烟；旧 crate 已删除，workspace 无残留引用 |
| T10.4 | 真实 DTSP 环境手工验收（外部阻塞） | 记录 DTSP 版本/配置、正常/断线/恢复、源时间戳精度、写回受理与拒绝、热重载结果 |

## 5. 非目标

- 不在 `comm-points` 或 `comm-simulation` 中引入 OPC UA 类型或 async-opcua 依赖；
- 不恢复同点位多源冗余仲裁/质量合成；
- 不把真实 DTSP SDK 依赖带进协议层或 `comm-simulation`；
- T10.3 仅支持纯 DTSP 映射变更自动热更新，不包含完整点位结构/类型/访问级别热重载，也不包含真实 DTSP SDK 联调（T10.4）。