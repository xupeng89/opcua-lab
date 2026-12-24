# DTSP 对接收敛目标

> 状态：**部分实施**（2026-12-24）：T10.1 已在 `crates/comm-points` 落地 DTSP 映射契约（`DtspMapping`），T10.2 已在 `crates/comm-simulation` 落地 DTSP 值源/写回/生命周期运行时；T10.3–T10.4 待实施。当前仓库中的 `crates/comm-dtsp-source` 是迁移前遗留的过渡实现，**尚未退役且未接入运行期**，待 T10.3 删除；DTSP 对接只保留 `crates/comm-points` 与 `crates/comm-simulation` 两个职责点。

## 1. 目标与职责划分

DTSP 对接只保留两处落点：

| 落点 | 单一职责 | 负责内容 | 不负责内容 |
| --- | --- | --- | --- |
| `crates/comm-points` | **获取配置 / 映射契约** | `[points.dtsp]` 配置模型（点位级与结构字段级）、展开复制、`dtsp.id` 唯一性与可写性校验、DTSP 映射规格（`dtsp_id ↔ point_id` 与类型/权限/限值描述）的构建与校验 | 不持有回调句柄、线程、队列、运行时状态，不依赖 `comm-core` 运行时或 `comm-opcua` |
| `crates/comm-simulation` | **获取值 / 写回 / 生命周期** | `DtspSource`（实现 `PointValueSource`）、`DtspHandle` 发布句柄、`DtspWriteHandler` 写回调、独立写回线程、generation 热重载、统计快照、按映射规格做样本校验与 `Bad` 降级 | 不解析 `points.toml` 细节、不重复实现映射校验规则、不依赖 `comm-opcua` 或 `comm-config` |

边界保持不变：`comm-core`、`comm-points`、`comm-simulation`、其他协议适配器均不依赖 async-opcua；`comm-opcua` 不感知 DTSP。运行时只通过 `PointValueSource` / `PointUpdateSink` 与 `WriteBackQueue` 衔接。

## 2. 当前现状（待收敛）

| 位置 | 当前内容 | 问题 |
| --- | --- | --- |
| `crates/comm-points` | `DtspPointConfig`、`PointConfig.dtsp`、`StructFieldConfig.dtsp`、`expand_structs()` 复制字段级映射、`validator.rs` 校验 `dtsp.id` 非空/NUL/唯一及 `telemetry`/`status` 只读；**T10.1 已新增 `src/dtsp.rs`**，提供 `DtspMapping` 只读规格与双向索引，并在 `expand_structs()` 显式拒绝结构语法糖的点位级 `dtsp` | 映射契约已完成；T10.2 的运行时直接消费 `DtspMapping` |
| `crates/comm-simulation` | `SimulationSource`、`StaticSource`；**T10.2 已新增 `src/dtsp.rs`**，导出 `DtspSource` / `DtspHandle` / `DtspWriteHandler` / `DtspWriteError` / `DtspStatsSnapshot`，含独立写回线程、generation 热重载与统计 | DTSP 运行时已完成，等待 T10.3 接入 `apps/opcua-server`；不依赖 `comm-opcua`/`comm-config` |
| `crates/comm-dtsp-source` | `DtspSource`、`DtspHandle`、`DtspWriteHandler`、`mapping.rs`（9 个自有单测） | 旧过渡 crate，待 T10.3 删除；`apps/opcua-server` 运行期 `SourceKind` 只有 `simulation` / `static` / `modbus`，`build_source` 不构造 `DtspSource`；仅在 `apps/opcua-server/Cargo.toml` 的 `dev-dependencies` 中残留引用，相关 fake producer 端到端测试已随旧 `apps/opcua-server/tests` 移除 |
| `crates/comm-dtsp-source/src/mapping.rs` | 支持标量、枚举、`DoubleArray` / `Int32Array` 及结构中 Boolean/Int32/Int64/Double/String/Enum 标量字段 | 旧过渡实现限制；不再作为契约来源，随旧 crate 在 T10.3 删除；新实现 `comm-simulation` 已按 `comm-points` 契约支持嵌套结构、结构数组与可选字段 |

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

已落地 `crates/comm-simulation/src/dtsp.rs`（T10.2，与 `SimulationSource` / `StaticSource` 并列由 crate 根导出）：

- `DtspSource`：实现 `PointValueSource`，构造时接收 `DtspWriteHandler`；运行时从 `SourceRuntimeContext::points()` 与 `comm-points` 的映射规格构建当前 generation 映射（不自行解析 `dtsp` 字段规则）；
- `DtspHandle`：DTSP 回调线程入口，保持 `publish` / `publish_with_time` / `publish_with_quality` / `publish_bad` / `stats` 语义；仅在完整样本缓存上短持锁，不做网络操作或长计算；
- `DtspWriteHandler` / `DtspWriteError`：对 `FnMut(&str, &PointValue) -> Result<(), DtspWriteError> + Send` 的 blanket impl 保留，供真实 DTSP SDK 与测试闭包接入；
- 独立写回线程：消费 `WriteBackQueue`，按当前 generation 映射校验点位存在、可写、类型一致、代次匹配后调用 `apply_write`；慢回调不阻塞上行转发；
- generation 热重载：`context.generation()` 变化时丢弃 `CollectorSource` 旧代次待转发样本与旧写回请求，重建映射并重置最近有效值缓存；行为与现有 `DTSP数据源适配器.md` 第 7 节一致；
- 统计快照：`DTSP数据源适配器.md` 第 5 节列出的计数项保留，供应用日志与验收使用；
- 样本校验：按 `DtspPointSpec` / `DtspValueSpec` / `DtspFieldValueSpec` 递归校验，支持顶层标量/枚举/固定长度非空数值数组/Structure，以及结构字段标量/枚举/一维数值数组/嵌套 Structure/一维 Structure 数组/optional 字段（缺省或 Null）；`Union` 不在范围；写回额外校验 `writable`、类型与 `write_limits`。

`comm-simulation` 仍只依赖 `comm-core`、`comm-points`，不依赖 `comm-opcua`、`comm-config`；不新增网络线程或异步运行时依赖。测试位于 `crates/comm-simulation/tests/dtsp.rs`（迁移旧过渡实现 9 个测试 + 新增 2 个测试）。

### 3.3 应用接线与过渡 crate 退役

- `apps/opcua-server` 恢复 DTSP 运行期入口（`--source dtsp` 与 TUI 透传），`build_source` 在启用 DTSP 时构造 `comm_simulation::DtspSource` / `DtspHandle` / `DtspWriteHandler`，并与 `SimulationSource`、`StaticSource`、`ModbusSource` 并列；
- 实际 DTSP SDK 适配层放在应用/外部集成边界：回调线程调用 `DtspHandle`，DTSP 写接口实现 `DtspWriteHandler`；
- 迁移完成后删除 `crates/comm-dtsp-source` 与 `apps/opcua-server` 中残留的 dev-dependency，并同步 `Cargo.toml`、`Cargo.lock` 与文档；
- `comm-dtsp-source` 在退役前不再增加新能力；上述迁移未完成前，不把它描述为已接入运行期能力。

## 4. 任务拆分

| 编号 | 任务 | 验收 |
| --- | --- | --- |
| T10.1 ✅ | `comm-points` 收口配置/映射契约与类型规格（含嵌套/结构数组/可选字段支持或显式拒绝的决策） | 已完成（2026-12-24）：`DtspMapping` + 12 个映射单测 + `check_points` 样例通过 |
| T10.2 ✅ | `comm-simulation` 收口 `DtspSource` / `DtspHandle` / `DtspWriteHandler` / 写回线程 / generation / 统计 | 已完成（2026-12-24）：迁移旧 `comm-dtsp-source` 9 个单测并保持通过，新增嵌套/可选/字段数组与映射失败恢复 2 个测试，共 11 个通过；`comm-simulation` 不新增 `comm-opcua` 依赖 |
| T10.3 | `apps/opcua-server` 恢复 `--source dtsp` 接线与 fake DTSP 端到端测试，移除 `comm-dtsp-source` | 新端到端测试覆盖 Read/Subscription 值质量与源时间戳、断开恢复、Client Write 触发写回调、generation 热重载旧映射不再写新点位；workspace 无残留引用 |
| T10.4 | 真实 DTSP 环境手工验收（外部阻塞） | 记录 DTSP 版本/配置、正常/断线/恢复、源时间戳精度、写回受理与拒绝、热重载结果 |

## 5. 非目标

- 不在 `comm-points` 或 `comm-simulation` 中引入 OPC UA 类型或 async-opcua 依赖；
- 不恢复同点位多源冗余仲裁/质量合成；
- 不把真实 DTSP SDK 依赖带进协议层或 `comm-simulation`；
- T10.1/T10.2 不包含应用运行期接线与旧 crate 退役；这两项由 T10.3 完成。