# 热更新粒度：运行时在线增删点位（限定增量 + 回退整代重建）设计

日期：2026-12-15

## 意图与原因

`docs/成熟度与演进路线.md` P1-7 与 `docs/opcua_能力补全计划.md` P4 观察项指出：当前所有热重载都靠整代重建
`UA_Server`，改一次 `points.toml` 就会断开所有会话与订阅（客户端重连）。日常最频繁的变更是增删点位、
改描述/量程，这类变更不应让全部客户端断线。

本轮把 `points.toml` 热重载拆成两条路：能在运行中安全应用的变更走 **NodeManagement 增量**（会话与订阅保持），
其余变更仍回退现有整代重建（行为不变，只是会断线重连）。

## 目标

- 增量适用（不重建 `UA_Server`、不断会话与订阅）：
  - **新增点位**（当前所有数据类型，含数组/枚举/结构，只要父对象、命名空间与引用类型已存在）；
  - **删除点位**（连同其 `.__meta.*` 属性子节点一起删除，引用随 `delete_node` 清理）；
  - **点位元数据更新**：`display_name`（写节点属性）、`description`、`point_kind`、`engineering_unit` /
    `engineering_unit_id`、`limits` 数值（`Some → Some` 修改时更新 `EURange` 子节点）。
- 其余任何变化一律 `NotApplicable` → 回退整代重建（现有路径）：命名空间列表、对象树（`[[objects]]`）、
  `[[enums]]` / `[[struct_types]]` / `[[object_types]]` / `[[variable_types]]`、`[[methods]]`、`[[views]]`、
  `[[events]]`、`[history]` 全局段、已有点位的 `data_type` / `access` / `browse_name` / `parent` / `namespace` /
  `type_definition` / `history` / `sample_interval_ms` / `deadband`、`limits` 在 `Some ↔ None` 之间切换
  （会改变 type_definition 是 `AnalogItemType` 还是 `BaseDataVariableType`）、以及 `server.toml` 与证书变更。
- 日志区分两条路：增量成功打印 `[ConfigReload] 点位配置已增量应用（+A -R ~U），会话与订阅保持`；
  回退打印 `[ConfigReload] 增量不适用，回退整代重建: <原因>`，后续沿用现有重载日志。
- 增量应用完成后刷新文件指纹 baseline，避免同一处改动被反复触发。

## 非目标

- 不做对象/Methods/Views/枚举/结构类型/ObjectType/VariableType/Events 规则的在线增删改（全部回退整代重建）。
- 不改 `server.toml` 与安全文件的热重载路径（仍整代重建）。
- 不改变点位 `access`/`data_type` 的在线切换语义（`access` 变化回退；`data_type` 变化继续拒绝并保留旧配置）。
- 不做 `UA_Server_setVariableNode_dataSource` 替换数据源回调（访问级别变化不增量）。
- 不把历史数据迁移策略改复杂：沿用现有 `HistoryStore::merge_from`（只合并仍启用点位的内存窗口）。

## 约束

- 零新依赖：只用现有 `open62541-sys` 已有的 C API；确需新封装（如写 `DisplayName` 属性）时在 vendored
  `crates/open62541` 加薄封装，并在实现时验证该 API 的线程/锁定约定（`add_node`/`delete_node` 在绑定里已标注
  `UA_THREADSAFE`，`Server` 句柄本身是 `Clone` 的共享引用）。
- 不改现有整代重建路径的正确性与日志语义；增量不适用或失败时必须能回退且不产生半成品状态。
- `PointStore` 语义不变：已有点位保留当前值、只刷新 metadata；新点位按配置注册初始值；删除点位不清理
  `PointStore` 里的旧记录（与现状一致）。
- 多实例：同一份 `points.toml` 驱动的所有启用 Server 实例都要应用同一份增量。

## 曾考虑的方案

1. **限定增量 + 其余回退整代重建（选定）**：覆盖增删点位与元数据更新这类高频变更；类型/对象/方法等复杂
   变更仍走已验证的整代重建，回退即安全网。
2. **只做新增点位**：改动更小，但删点位、改描述/量程仍整代重建，日常价值打折。
3. **全量增量（对象、Methods、Views、枚举、结构类型都走节点管理）**：open62541 自定义 `UA_DataType` 注册
   难以撤销/替换，方法回调与事件监控线程也按代绑定，风险与改动面远大于收益。

## 实现取舍（我的决定，供检查）

- **历史存储共享槽**：`history::install`、`HistoryContext`（回调 9 处 `context.store`）与 `PointDataSource.history`
  改为持有 `Arc<RwLock<Arc<HistoryStore>>>`（`lifecycle` 已有 `history_slot`），回调入口取当前 store 的克隆。
  增量重载时照旧 `from_config + merge_from` 生成新 store 并换入槽位，新旧点位的数据源都立刻看到新 store。
- **授权运行时更新**：`Authorization` 增加已有点位 ACL 的注销/更新方法（`policies` 已是 `Arc<RwLock<HashMap>>`）；
  `ServerRuntime` 保存可共享的授权句柄与地址空间布局（命名空间列表、对象/类型节点映射），供增量更新使用。
- **拆分节点注册**：把 `configure_server` 里「对象/点位节点 + 元数据属性 + 授权注册 + Historizing + PointDataSource」
  拆成可复用函数（`register_point_node(server, layout, point, ...)` 等），初次构建与增量共用，确保两条路的
  节点形态与回调完全一致；`ServerRuntime` 保留 `NodeLayout`。
- **增量应用顺序**（在 `run_generation` 主循环检测到 `ReloadKind::Points` 时，不断代）：
  1. `load_points` + `validate_points` + `ensure_compatible_points`；
  2. `classify_points_delta(old, next)`：返回 `Delta { added, removed, updated }` 或 `NotApplicable(原因)`；
  3. 生成并换入新的 `HistoryStore`（`from_config` + `merge_from`）；
  4. `apply_points_store(&point_store, &next)`（新点位注册初始值、已有点位只刷新 metadata）；
  5. 对每个运行中的 Server 实例：先删（点位节点 + `.__meta.Description` / `PointKind` / `EngineeringUnits` /
     `EURange` + 授权注销）→ 再加（`add_data_source_variable_node` + 元数据属性 + `Historizing` + 授权注册）→
     再改元数据（`display_name` 写 `DisplayName` 属性；属性子节点删旧建新或更新值）；
  6. 更新共享 `points_config` / `history_slot` / `points_generation`，刷新 baseline，打印增量日志并继续本代。
- **失败与回滚**：第 5 步任一节点操作失败，记 `[ConfigReload] 增量应用失败，回退整代重建: {err:#}` 并返回
  `GenerationEnd::Reload`，由外层按新配置重建整代——已做的部分变更随旧 Server 丢弃，不留半成品；客户端经历
  一次短暂断线，最终状态正确。这是增量路径唯一的失败出口。
- **元数据更新方式**：文字属性（Description / PointKind）与 `EngineeringUnits` / `EURange` 子节点按固定 NodeId
  `<id>.__meta.<属性>` 删除后按新值重建（不影响点位节点本身的订阅）；`display_name` 用新增属性写绑定更新。
  若实现中发现某个属性无法安全在线写，则把该字段纳入回退条件并在文档中写明（不硬凑）。
- **测试**：
  - `classify_points_delta` 单测：增/删/元数据更新可增量；对象/枚举/结构类型/Methods/Views/Events/history 段/
    access/parent/browse_name/type_definition/history 开关/limits 有无切换均返回 `NotApplicable`；
  - 集成测试（真实 Server + 订阅）：改 `points.toml` 增加点位后，既有会话订阅不中断地继续收到原点位更新，
    新点位可浏览/读写/订阅、授权角色生效、`Historizing` 正确；删除点位后节点不可读（`BadNodeIdUnknown`）而
    其它点位订阅继续；元数据更新后 AddressSpace 反映新值且订阅不断；
  - 回退集成测试：把某点位 `access` 改为只读（`NotApplicable`）→ 走整代重建，日志出现回退标记，功能与旧路径一致；
  - 回归：`cargo fmt --all --check`、`cargo clippy --workspace --all-targets -- -D warnings`、`cargo test --workspace`。
- **文档**：更新 `docs/成熟度与演进路线.md` P1-7、`docs/安全配置与多实例.md` / `docs/服务端操作说明.md` 中
  「热重载会重建 UA_Server 断开会话」的描述（区分增量与回退两条路）、`docs/opcua_能力补全计划.md` P4 表格。
