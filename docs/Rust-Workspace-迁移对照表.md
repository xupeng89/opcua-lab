# opcua-lab Rust Workspace 迁移对照表

> 依据：`find` + `cargo tree` 实测（2026-11-05）+ 各 crate 源码接口提取。
> 原则：在现有代码上逐步演进，不推倒重写；先保持 API 不变地拆文件，再补能力。

---

## 一、现状快照

### 1.1 依赖树（实测）

| crate | 直接依赖 | 结论 |
| --- | --- | --- |
| comm-core | serde, thiserror, **tokio** | 无 open62541、无 toml ✅ |
| comm-config | anyhow, serde, toml | 无运行时依赖 ✅ |
| comm-opcua | anyhow, comm-config, comm-core, futures-util, open62541, open62541-sys, tokio | 单向依赖 ✅（但直接吃 `AppConfig`/`PointsConfig`） |

### 1.2 文件与体量

| crate | 文件 | 行数 | 现状特征 |
| --- | --- | --- | --- |
| comm-core | `point.rs` 47 / `store.rs` 195 / `error.rs` 25 | 267 | 平铺，5 类模型挤在一个文件 |
| comm-config | `validator.rs` 432 / `model.rs` 326 / `points.rs` 85 / `loader.rs` 26 | 869 | `model.rs` 混了 6 类配置 |
| comm-opcua | `server.rs` 1055 / `authorization.rs` 680 / `client_api.rs` 679 / `security.rs` 461 / `reliability.rs` 342 / `managed.rs` 280 / `data_source.rs` 240 / `client.rs` 211 | 3948 | 平铺；两个巨型文件承担多个职责 |
| comm-tui | `view.rs` 493 / `runtime.rs` 461 / `state.rs` 294 / `input.rs` 261 | 1581 | 编排层，不在三核心范围内 |
| apps | `opcua-server-tui` 254 / `opcua-client-tui` 73 | 327 | 组装 + 进程管理 ✅ |
| 旧 CLI | `opcua-server` 18 / `opcua-client` 53 | 71 | 薄入口 |
| comm-mqtt | `lib.rs` **0 行**，workspace member 被注释 | 0 | 预留占位 |

### 1.3 边界体检（对照关键约束）

| 约束 | 实测 | 判定 |
| --- | --- | --- |
| comm-core 不依赖 comm-opcua | 无 | ✅ 满足 |
| comm-core 不依赖配置格式 | 无 toml | ✅ 满足 |
| comm-core 不知道 open62541 | 无 | ✅ 满足 |
| comm-config 不依赖 Server/Client 运行实例 | 无 | ✅ 满足 |
| comm-opcua 依赖 core，不反向 | 单向 | ✅ 满足 |
| apps 负责组装 | 是 | ✅ 满足 |

**结论：依赖方向本身没有病，问题全部在"文件粒度 / 职责聚合度"，以及三块能力缺失。**

---

## 二、逐 crate 迁移对照表

### 2.1 comm-core

| 现状 | 目标模块 | 动作 | 风险 |
| --- | --- | --- | --- |
| `point.rs`：`PointValue` / `PointQuality` | `point/value.rs`, `point/quality.rs` | **拆**（纯移动） | 低 |
| `point.rs`：`PointState` / `PointMetadata` | `point/model.rs`, `point/metadata.rs` | **拆** | 低 |
| `point.rs`：`PointEvent` / `RuntimeEvent` | `event/point_changed.rs` | **拆** | 低 |
| `store.rs`：`PointStore`（register/get/update/write_external/snapshot/subscribe） | `store/memory.rs` | **保留 + 拆 revision 逻辑** | 中：`write_external` 的元数据校验位置需定 |
| `store.rs`：revision 递增 + 事件广播（内嵌） | `store/revision.rs` | **拆** | 中 |
| 无 | `identity/external.rs` | **新增** | 低（纯结构体） |
| `error.rs` | `error.rs` | 保留 | 低 |

**新增 `identity/external.rs` 的最小内容**

```rust
/// 远程点位身份：不把外部 NodeId 当内部 ID
pub struct ExternalPointIdentity {
    pub endpoint_url: String,
    pub namespace_uri: String,   // 用 URI，不存 ns 索引
    pub identifier: String,     // 如 "Temperature"
}
```

**三个判断**

1. `PointStore` **不改 Trait**。现状是具体结构体 + 内部 `RwLock` + `broadcast`，Server 侧 `PointDataSource` 直接持 `Arc<PointStore>`；硬抽 Trait 会为"还没出现的第二个实现"付代价。
2. `PointStore::subscribe() -> broadcast::Receiver<RuntimeEvent>` **暂时保留 tokio 类型**，但记一笔：这是 core 唯一泄漏运行时类型的地方，未来若要"core 无 tokio"，改成自定义 `EventStream` 包装即可，不必现在动。
3. `write_external` 的权限/范围/类型校验留在 core（现状如此，`register_metadata` + `PointMetadata` 已够），协议层只负责把 UA Variant 转成 `PointValue` 和把 `PointError` 转成 StatusCode —— 这条边界现状是对的，别打乱。

### 2.2 comm-config

| 现状 | 目标模块 | 动作 | 风险 |
| --- | --- | --- | --- |
| `model.rs`：`AppConfig` / `ApplicationConfig` | `app.rs` | **拆** | 低 |
| `model.rs`：`ConnectionConfig` / `OpcuaRole` / `MqttRole` / `ModbusRole` | `connection.rs` | **拆** | 低 |
| `model.rs`：`OpcuaConfig` + `SecurityConfig` + `UserConfig`（server 侧） | `server.rs` | **拆** | 低 |
| `model.rs`：client 目标地址/超时（当前混合在 `OpcuaConfig`） | `client.rs` | **拆**（需先核对字段归属） | 中 |
| `model.rs`：`ReliabilityConfig` / `SubscriptionConfig` | `connection.rs` 或独立 | 归并 | 低 |
| `model.rs`：`MqttConfig` / `ModbusConfig` | `connection.rs` | 归并（暂不启用） | 低 |
| `points.rs`：`PointsConfig` / `ObjectConfig` / `PointConfig` / 类型与权限 / 模拟配置 | `points.rs` | **保留** | 低 |
| `validator.rs` 432 行：`validate_config` + `validate_points` | `validation.rs` | **拆两函数到两个文件** | 低 |
| `loader.rs` 26 行 | `loader.rs`（或并入 `app.rs`） | 保留 | 低 |

**一个必须先确认的点**：`OpcuaConfig` 同时承载 server 监听与 client 目标，拆 `server.rs` / `client.rs` 前要逐字段核对归属，否则会拆出两个互相引用的半成品。建议先做一次字段清单（字段名 → 归属），再动手。

### 2.3 comm-opcua

| 现状 | 目标模块 | 动作 | 风险 |
| --- | --- | --- | --- |
| `server.rs` 1055 行：`run_server` 单函数内做 builder / 地址空间 / 点位注册 / Endpoint / 诊断 / 仿真线程 | `server/builder.rs`, `server/address_space.rs`, `server/node_registry.rs`, `server/lifecycle.rs` | **拆（最高风险）** | 高 |
| `data_source.rs` 240 行：`PointDataSource` + `DataSource` impl + `WriteStats` | `server/data_source.rs` | **移动 + 统计外移** | 中 |
| `authorization.rs` 680 行：`Authorization` / `NodePolicy` / `ServerAccessControl` | `server/authorization.rs`（或 `common/auth.rs`） | 移动 | 中 |
| `security.rs` 461 行：`SecurityPolicy` / `SecurityMode` / `UserAccount` / `SecuritySettings` / 证书与信任列表 | `common/security.rs` + `common/endpoint.rs` | **拆** | 中 |
| `client_api.rs` 679 行：连接 + namespace 解析 + browse + read/write + subscription + 类型转换 + 节点属性读取 | `client/{connection,discovery,browse,read,write,subscription}.rs` + `common/conversion.rs` | **拆（最大单体）** | 中 |
| `reliability.rs` 342 行：`RetryPolicy` / `ConnectionStateMachine` / `ReliabilitySettings` | `client/reconnect.rs` | 移动 | 低 |
| `managed.rs` 280 行：`ManagedConnection` / `run_managed_connection` | `client/lifecycle.rs`（编排） | 移动 | 中 |
| `client.rs` 211 行：`run_client(app, points)` | **上移 apps**（`apps/opcua-client/src/service.rs`） | 移动 | 中 |
| 无 | `client/node_mapping.rs`（`RemotePointMapping`） | **新增** | 低 |
| 无 | `client/discovery.rs`（FindServers/GetEndpoints 封装） | **新增** | 中 |
| `lib.rs` 常量：诊断节点 ID 6 个 | `server/diagnostics.rs` | 移动 + 收敛 | 低 |

#### `client_api.rs` 拆分对照（最值得先做）

| 现有函数 | 归入 |
| --- | --- |
| `connect_checked` / `resolve_namespace` | `client/connection.rs` |
| `browse_objects` / `browse_tree` / `BrowseNode` | `client/browse.rs` |
| `read_values` / `read_typed_value` / `BatchReadItem` | `client/read.rs` |
| `write_typed_value` / `write_values` / `BatchWriteItem` | `client/write.rs` |
| `SubscriptionOptions` / `SubscriptionSession` | `client/subscription.rs` |
| `status_to_quality` / `variant_to_string` / `parse_write_variant` / `data_type_name` | `common/conversion.rs` |
| `read_data_type` / `read_access_level` / `read_user_access_level` / `read_value_rank` | `client/attributes.rs`（或并入 `browse.rs`） |
| `PointUpdate` | `client/subscription.rs` 或 `common/model.rs` |

> 关键：`conversion.rs` 必须落在 `common`，因为 Server 侧（`data_source`）与 Client 侧都要用它。现状转换函数只服务 Client，是"数据方向不对称"的病根。

#### `server.rs` 拆分对照（风险最高，放后面）

`run_server` 内当前混在一起的四件事，按目标拆分：

| 内部职责 | 归入 |
| --- | --- |
| `ServerBuilder` 创建、端点/安全/认证配置 | `server/builder.rs` |
| `Baseline` + 遍历 `points` 建 Object/Variable/Reference | `server/address_space.rs` |
| 内部点位 ↔ NodeId 映射、`register_metadata` | `server/node_registry.rs` |
| 启动监听、仿真线程、诊断变量每秒刷新、停机 | `server/lifecycle.rs` |

**拆不动的风险点**：`Baseline`（`impl Baseline` 在 513 行）大概率用 `Arc`/闭包把状态搬进 open62541 回调，拆分时容易撞 `'static` + `Send` 约束与借用生命周期。建议拆之前先只做一件事：把 `Baseline` 从 `server.rs` 提到 `server/address_space.rs`，跑通再继续。

---

## 三、缺口清单（目标有、现状无）

| 缺口 | 现状 | 影响 | 优先级 |
| --- | --- | --- | --- |
| `comm-core::identity::external` | 完全缺 | Client 接入无法表达"远程点位身份" | P0 |
| `client::node_mapping`（RemotePointMapping） | 缺（只有 `BrowseNode`/`PointUpdate`） | 发现到的节点无法映射成本地点位 | P0 |
| `common::conversion` 统一 | 散在 `client_api` | Server 侧复用不了，两侧语义易漂移 | P1 |
| `client::discovery`（FindServers/GetEndpoints） | 缺 | 只能静态直连 | P1 |
| `server::node_registry` | 逻辑内嵌 `server.rs` + `authorization.rs` | 映射关系不可观测 | P1 |
| 订阅恢复（TransferSubscriptions / 重建） | 缺（`managed` 只重建连接） | 断线后订阅恢复不可靠 | P1 |
| Point Registry（跨协议统一映射） | 缺 | 多协议扩展受阻 | P2 |
| Communication Router | `comm-mqtt` 0 行、member 注释 | 多协议路由无从落地 | P2 |
| Diagnostics 聚合 | 有 6 个诊断节点常量 + `WriteStats`，未成模块 | 诊断口径分散 | P3 |

---

## 四、三处设计决策建议

### 4.1 comm-opcua 是否继续依赖 comm-config？

**建议：保留，但收紧到"只依赖子配置结构"。**

理由：`comm-config` 是纯 DTO（无 IO、无运行时），让协议层吃 `OpcuaConfig`/`PointsConfig` 不破坏"协议不侵入业务"。真正要改的是**不要吃 `AppConfig` 整体**：

- 现状：`run_server(app: &AppConfig, points: &PointsConfig)`、`run_client(app, points)` —— 把"应用级配置"塞进协议层，等于协议层知道"这个应用同时可能有 MQTT/Modbus 角色"。
- 目标：`run_server(opcua: &OpcuaConfig, points: &PointsConfig)`，角色选择留给 `apps`。

这是**改动最小、收益最大**的一处，且不涉及文件拆分。

### 4.2 `PointStore` 要不要改成 Trait？

**不要**（与你意见一致）。现状具体结构体已能满足 Server/Client 共享；抽象成 Trait 会引入 `dyn` 分发和 mock 维护成本，而收益（换实现）目前不存在。

### 4.3 comm-core 的 tokio 依赖要不要清掉？

**暂时不清。** 只有 `subscribe()` 暴露 `broadcast::Receiver` 一处。等真正需要"core 可独立被非 tokio 宿主使用"时再包一层 `EventStream`，现在清属于过度设计。

---

## 五、迁移顺序（对你 7 阶段顺序的一处修正）

你的阶段 2 是"整理 Server"，阶段 3 是"整理 Client"。**建议对调**：

| 序 | 动作 | 为什么这个顺序 | 验收 |
| --- | --- | --- | --- |
| 1 | comm-core 拆目录（`point/*`, `store/*`, `event/*`），`lib.rs` 保持原 re-export | 纯机械移动，API 不变，先把"拆分不破 API"的方法论跑通 | `cargo test -p comm-core` 全绿，外部无编译错误 |
| 2 | comm-config 拆 `model.rs`（先出字段归属清单再拆） | 依赖它的只有 comm-opcua/apps，改动面可控 | `cargo check --workspace` + 两个 example 能跑 |
| 3 | **comm-opcua 拆 `client_api.rs`**（6 个目标文件） | 纯 async 函数、无 `'static` 回调、无 open62541 生命周期问题，是"拆分方法论"的安全演练 | `cargo test -p comm-opcua`、client TUI 手测浏览/读写/订阅 |
| 4 | 新增 `common/conversion.rs`，Server 侧改用同一套转换 | 先把两侧语义统一，再拆 server 才不会二次返工 | Server 侧 `DataSource` 单测 + 读写一致 |
| 5 | **拆 `server.rs`**（先只提 `Baseline` → `address_space.rs`） | 1055 行单函数 + `'static` 闭包，风险最高；前面几步已建立信心 | `cargo test -p opcua-server`（fault/reconnect/interop 全套） |
| 6 | 新增 `client::node_mapping` + `comm-core::identity::external` | 有了 conversion 才能做映射的类型转换 | 用 UaExpert 对端手测映射表 |
| 7 | 补订阅恢复（TransferSubscriptions + 重建） | 依赖 node_mapping 稳定 | `tests/reconnect.rs` 扩展用例 |
| 8 | Point Registry / Router | 新能力，等上述稳定后再设计 | — |

**把你阶段 2/3 对调的唯一理由**：`server.rs` 有 open62541 的 `ServerBuilder` 移动语义与回调 `'static` 约束，一旦拆错，报错信息指向 open62541 内部，排查成本远高于拆 `client_api`。先用 Client 建立拆分节奏，再动 Server。

---

## 六、明确不做的事

1. 不为架构而新增 crate：`comm-mqtt` 保持 0 行占位，直到真接 MQTT。
2. 不把 `PointStore` 改 Trait。
3. 不把 `comm-tui::runtime`（461 行，含连接/订阅/重连/读写编排）下沉到 `comm-opcua`，它是 UI 编排，留在 `comm-tui`。
4. 不先删旧 CLI（`opcua-server`/`opcua-client`，71 行薄入口），它们是测试与回归的最小载体。
5. 每步只做"移动 + re-export"，不同时改语义；语义变更单独一步，便于回滚。

---

## 七、下一步可选动作

- A. 先做步骤 1（comm-core 拆目录 + 保持 re-export），我给具体 diff 与验证命令，不改语义。
- B. 先出步骤 2 的前置"`OpcuaConfig` 字段归属清单"，你看过再拆。
- C. 先做步骤 4.1（`run_server`/`run_client` 改为吃 `OpcuaConfig`），这是收益最大的一处小改。
