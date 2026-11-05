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

---

## 八、已完成：步骤 C（协议层入口脱离 `AppConfig`）

**已执行（2026-11-05）**

| 文件 | 改动 |
| --- | --- |
| `crates/comm-config/src/opcua.rs`（新增） | `OpcuaConnection`（id + `OpcuaConfig`）、`OpcuaConnections`（角色视图：`from_config` / `load` / `iter` / `first` / `by_id` / `len` / `is_empty`），含 1 个单测 |
| `crates/comm-config/src/lib.rs` | 导出 `opcua` 模块与两个类型 |
| `crates/comm-opcua/src/server.rs` | `run_server(connections: &OpcuaConnections, ...)`；`security_stamp`/`build_runtimes`/`Baseline`/`ServerContext`/`wait_for_file_change_or_shutdown` 全部改吃 `&OpcuaConnections`；热重载改为 `OpcuaConnections::load(path, OpcuaRole::Server)?`；删除 `AppConfig`、`load_config`、`validate_config` 导入 |
| `crates/comm-opcua/src/client.rs` | `run_client(connections: &OpcuaConnections, ...)`，取 `first()` |
| `opcua-server/src/main.rs` | `OpcuaConnections::from_config(&app, OpcuaRole::Server)` 后传参 |

**为什么不是单个 `&OpcuaConfig`**：Server 是**多实例**（`build_runtimes` 为每个启用的 server 连接各建一个 `ServerRuntime`，共享同一 `PointStore`，`multiple_servers_share_point_store` 有用例守护）。压成单实例会丢功能。`OpcuaConnections` 保留"连接 ID + 配置"的列表形态，同时把 MQTT/Modbus 全部挡在协议层之外。

**仍存在的一处全局符号**：热重载需要读同一个 `server.toml`，因此 `comm-opcua` 仍间接经过 `comm_config::load_config`——但它已被封装进 `OpcuaConnections::load`，协议层拿到的是纯 OPC UA 视图，读不到 `application`/`connections` 其他分支。

**验证结果**

| 检查 | 结果 |
| --- | --- |
| `cargo check --workspace` | 通过（无 error/warning） |
| `cargo test -p comm-config -p comm-core -p comm-opcua` | 26 + 9 + comm-core 全通过 |
| `cargo test -p opcua-server` | `reconnect` 16 项全过（含 browse/read/write/subscription/多 Server 共享 store/配置热重载/证书变更重启/crl）、`metrics` 1、`stress_1000` 1 |
| `cargo fmt --all -- --check` / `clippy --all-targets` | 无差异、无警告 |
| `grep AppConfig crates/comm-opcua/src` | 无残留 |

**一处如实说明**：`run_client` 目前仍无调用点（`opcua-client` CLI 走 `ManagedConnection` + `run_managed_connection`），所以它的签名改动只有编译期覆盖，运行时路径由 `managed_connections_are_independent`、`server_restart_reconnects` 等用例间接保障。

**本次未做**：拆 `server.rs`、改 `PointStore` 为 Trait、拆 `client_api.rs`。

---

## 九、已完成：步骤 A（comm-core 纯目录拆分）

**目录（2026-11-05）**

```
crates/comm-core/src/
├── lib.rs                    # 顶层 re-export 不变
├── error.rs                  # 原样未动
├── point/
│   ├── mod.rs                # re-export；并 re-export event 以兼容旧路径
│   └── model.rs              # PointValue / PointQuality / PointState / PointMetadata
├── event/
│   ├── mod.rs
│   └── point_changed.rs      # PointEvent / RuntimeEvent
└── store/
    ├── mod.rs
    └── memory.rs             # 原 store.rs 全文（仅 use 路径调整）
```

**API 兼容性**

| 旧路径 | 现状 |
| --- | --- |
| `comm_core::{PointStore, PointState, PointValue, PointQuality, PointMetadata, PointError, PointEvent, RuntimeEvent}` | 全部保留（顶层 re-export） |
| `comm_core::point::{PointValue, PointQuality, PointState, PointMetadata}` | 保留 |
| `comm_core::point::{PointEvent, RuntimeEvent}` | 通过 `point/mod.rs` 的 re-export 保留 |
| `comm_core::store::PointStore` | 保留（`store/mod.rs` re-export） |
| `comm_core::error::PointError` | 不变 |

**命名调整（唯一与示意结构不同的地方）**：`point/point.rs` 改名为 `point/model.rs`。原因：clippy `module_inception` 在 `-D warnings` 下会直接失败（`point/mod.rs` 内 `mod point;`），而 `model` 也正是你目标结构里的模块名。

**验证结果**

| 命令 | 结果 |
| --- | --- |
| `cargo fmt --all -- --check` | 通过（顺带修正了 C 阶段遗留的三处格式差异） |
| `cargo check --workspace` | 通过 |
| `cargo test -p comm-core` | 4 passed（register/read、type mismatch、duplicate、event） |
| `cargo test --workspace` | **75 passed / 0 failed**（4 项 ignored 为需 asyncua 或手动压测） |
| `cargo clippy --workspace --all-targets -- -D warnings` | 通过 |
| `rg "comm_core::(Point|PointStore|PointState|PointValue)"` | 全部为顶层路径，无深度路径依赖 |

**未做**：`identity::external`（留到下一阶段）、`PointStore` 改 Trait、`store/revision.rs` 切分、改动 `comm-opcua`。

---

## 十、已完成：`comm-core::identity::external`

**新增两个类型（`crates/comm-core/src/identity/`）**

```rust
pub struct ExternalIdentity {          // 字段私有，只能经 new() 构造
    endpoint: String,                  // opc.tcp://192.168.1.10:4840
    namespace_uri: Option<String>,     // urn:example:plant；None = 不区分命名空间
    identifier: String,                // 协议层规范形式，如 i=1001 / s=Temperature
}

pub struct RemotePointMapping {         // 本地点位 ↔ 外部节点，一对一
    local_id: String,                  // DTSP 内部点位 ID
    external: ExternalIdentity,
}
```

**四条设计约定**

1. **存 URI，不存 ns 索引**：索引是运行时下标，远端重启/重建地址空间后会漂移，连接后需重读 NamespaceArray。
2. **`identifier` 的规范化交给协议层**：core 不知道 OPC UA 的 `i=/s=/g=/b=` 语义，只做 trim + 非空校验。这样 numeric 节点不会被 core 误解析。
3. **`namespace_uri` 可为 `None`**：MQTT 等无命名空间概念的协议可复用同一类型（`identifier` 存 topic）。
4. **`Eq + Hash`**：可直接作为 `HashMap<ExternalIdentity, String>` 键做"远端节点 → 本地点位"反查；`Display` 供日志输出（格式 `endpoint[uri]identifier`）。

**不变量**：三段（endpoint / identifier 必填，namespace 选填）均 trim 后非空，否则 `PointError::InvalidValue`。

**验证结果**

| 命令 | 结果 |
| --- | --- |
| `cargo fmt --all -- --check` | 通过 |
| `cargo check --workspace` | 通过 |
| `cargo test -p comm-core` | 9 passed（新增 5 项：空值拒绝、trim 与不存索引、namespace 可选、Hash 反查、映射两侧） |
| `cargo test --workspace` | **80 passed / 0 failed** |
| `cargo clippy --workspace --all-targets -- -D warnings` | 通过 |

**未做**：`comm-opcua` 侧的 `client::node_mapping`（把 `ua::NodeId` 转成 `ExternalIdentity.identifier`）、订阅回调接入、`PointStore` 集成。

---

## 十一、已完成：`comm-opcua::node_mapping`

**位置**：`crates/comm-opcua/src/node_mapping.rs`（平铺文件，待 `client_api.rs` 拆分时并入 `client/`）。

**三层职责**

```
ua::NodeId ──identifier_of()──▶ String("i=1001" / "s=Temperature" / "g=uuid" / "b=hex")
                             │
                    NodeMapper（绑定 endpoint + namespace_uri + 运行时 index）
                             ▼
                    ExternalIdentity（comm-core）
                             │
                    NodeMapping（双向索引）
                             ▼
              local_for(external) → 本地点位 ID（订阅回调用）
```

**identifier 规范形式**（与 UA 文本格式一致，bytes 改 hex 便于排障）

| NodeId 类型 | identifier | 取法 |
| --- | --- | --- |
| Numeric | `i=1001` | `as_numeric()` |
| String | `s=Temperature` | `as_string()` → `ua::String::as_str()` |
| Guid | `g=12345678-9abc-def0-0102-030405060708` | `as_guid()` → `data1..data4()` 手动拼 UUID 文本（不依赖 `uuid` feature） |
| ByteString | `b=0aff` | `as_byte_string()` → `as_bytes()` 逐字节 hex |

**为什么不用 `NodeId::to_string()`**：它走 `UA_NodeId_print`，ns≠0 时会带 `ns=N;` 前缀，且字符串标识符内含 `;` 时无法可靠切分。按类型分支取原始值再拼，格式可控、无歧义。

**`NodeMapper`**：绑定会话级 `namespace_index`，`identity()` 先校验 `node_id.namespace_index() == self.namespace_index`，防止把 ns=0 的标准节点误映射成业务点位；索引来自连接后 NamespaceArray 解析，**不应跨会话复用**。

**`NodeMapping`**：双向 HashMap，`insert()` 拒绝两类冲突——同一本地点位映射到两个远端节点、同一远端节点映射到两个本地点位（否则订阅回调不知该写哪个点位）；冲突被拒时不改动已有内容。

**边界**：本模块不发起网络请求、不写 `PointStore`，只做换算与查表。

**验证结果**

| 命令 | 结果 |
| --- | --- |
| `cargo test -p comm-opcua` | 32 passed（新增 6 项） |
| `cargo test --workspace` | **86 passed / 0 failed** |
| `cargo check --workspace` / `cargo clippy -D warnings` / `cargo fmt --check` | 全部通过 |

**未做**：把 `NodeMapping` 接入 `client_api` 的订阅回调、browse 结果自动建表、连接后读 NamespaceArray 拿 index。

---

## 十二、已完成：`client_api.rs` 拆分（679 → 7 个文件）

**目录（2026-11-05）**

```
crates/comm-opcua/src/
├── client/
│   ├── mod.rs          # 26 行  模块声明 + re-export
│   ├── connection.rs   #  66 行  connect_checked / build_secure_client / resolve_namespace
│   ├── attributes.rs   #  60 行  read_data_type / access_level / user_access_level / value_rank
│   ├── browse.rs       # 190 行  BrowseNode / browse_objects / browse_tree / browse_all / collect_variables
│   ├── read.rs         #  50 行  BatchReadItem / read_values / read_typed_value
│   ├── write.rs        #  66 行  BatchWriteItem / write_values / write_typed_value
│   ├── subscription.rs # 194 行  PointUpdate / SubscriptionOptions / SubscriptionSession
│   └── run.rs          # 213 行  原 client.rs 全文（run_client + 会话与心跳）
├── common/
│   ├── mod.rs          #   3 行
│   └── conversion.rs   # 112 行  status_to_quality / variant_to_string / parse_write_variant / data_type_name / ua_datetime_to_systemtime
└── client_api.rs       #  14 行  兼容薄壳，仅 re-export
```

**零破坏做法**：`client_api.rs` 保留成薄壳 `pub use crate::client::{...}` + `pub use crate::common::conversion::{...}`。
它被 8 处外部调用（`managed.rs`、`comm-tui/runtime.rs`、`comm-tui/tree.rs`、`opcua-client`、两个 TUI、`opcua-server/tests/{reconnect,metrics,fault,interop,stress,common}`）引用，薄壳让这些路径全部照旧，未改任何外部文件。

**`conversion` 为什么落 `common`**：它原本只服务 Client，Server 侧（`data_source`）复用不了。现在放到两侧共用的位置，后续 Server 侧可直接换用同一套转换，避免"数据方向不对称"和语义漂移造成的两套实现。

**两处 import 细节（编译期才发现）**：`ua::WriteValue::init()` / `ua::WriteRequest::init()` 由 `open62541::DataType` trait 提供，因此 `write.rs` 需要 `use open62541::DataType as _;`；而 `attributes.rs` 与 `conversion.rs` 反而不需要该 trait 导入，多写会触发 unused import。

**行数变化**

| 文件 | 拆分前 | 拆分后 |
| --- | --- | --- |
| `client_api.rs` | 679 | 14（薄壳） |
| `client.rs` | 211 | 0（→ `client/run.rs` 213） |
| 最大单文件 | 679 | `server.rs` 1068（**本次未动**） |

**验证结果**

| 命令 | 结果 |
| --- | --- |
| `cargo check --workspace` | 通过 |
| `cargo test -p comm-opcua` | 32 passed（两项原 client_api 单测随代码迁入 `subscription.rs` / `conversion.rs`） |
| `cargo test --workspace` | **86 passed / 0 failed**，18 个 test target 全 ok（含 reconnect / metrics / fault / stress / interop 集成测试真正起 Server 走 `client_api::*`） |
| `cargo clippy --workspace --all-targets -- -D warnings` | 通过 |
| `cargo fmt --all -- --check` | 通过 |

**未做**：`server.rs`（1068 行）拆分、`NodeMapping` 接线、`common::model` 抽 `BrowseNode`/`PointUpdate`。

---

## 十三、已完成：`NodeMapping` 接入订阅（`client/subscription.rs`）

**新增入口**

```rust
SubscriptionSession::start(client, &[(local_id, NodeId)], tx, options)          // 原路径，行为不变
SubscriptionSession::start_mapped(client, &[NodeId], &NodeMapper, &NodeMapping, tx, options)  // 新主路径
```

`start_mapped` 在**建立监控项之前**把每个 NodeId 走一次 `NodeId → ExternalIdentity → local_id`，解析出的 `point_id` 直接移入调用任务。因此：

- 回调闭包不需要 `Arc<NodeMapping>`，也没有任何跨任务借用，`'static` 约束自然满足；
- 未映射、映射重复、节点不属于目标命名空间，全部在建订阅前报错，不会静默退回 NodeId 字符串（否则远端改号会变成"值写到错误点位"）；
- 每个事件不再查表，只有订阅建立时查一次，事件路径零额外开销。

**`client/run.rs` 随之切换**

`initialize_session` 现在返回 `SessionInit { mapper, mapping, node_ids }`：解析命名空间 → 发现节点 → 按配置 `point.id` 建映射；订阅改走 `start_mapped`。

- 命名空间 URI 改为读配置 `opcua.namespace_uri`，原先硬编码的 `TARGET_NAMESPACE_URI` 常量删除（避免"解析用常量、映射用配置"两处不一致）。
- 保留原有语义：配置点位在服务端找不到时仍走 `SessionOutcome::Fatal`（不重连），用 `InitOutcome::MissingPoint` 显式区分。

**新增集成测试** `opcua-server/tests/mapping.rs`（真起 Server）

| 用例 | 断言 |
| --- | --- |
| `subscription_resolves_local_id_from_mapping` | 订阅只给 NodeId，`PointUpdate.point_id == "temperature_alias"`（别名与浏览路径 `Process.Temperature` 不同，只可能来自映射表） |
| `unmapped_node_is_rejected_before_subscribing` | 未映射的诊断对象 NodeId 建立订阅即返回 Err |

**验证结果**

| 命令 | 结果 |
| --- | --- |
| `cargo test -p comm-opcua` | 32 passed |
| `cargo test --workspace` | **88 passed / 0 failed**，19 个 test target 全 ok |
| `cargo clippy -D warnings` / `cargo fmt --check` | 通过 |

**未做**：`server.rs` 拆分、browse 结果自动灌映射（当前仍按配置点位匹配）、远端改号后的映射漂移检测。

---

## 十四、已完成（第一刀）：`server.rs` → `server/` 目录

### 勘察结论（修正文档 §2.3 的预判）

`Baseline` **不是** `Arc` 持有型状态，而是纯值类型：

```rust
struct Baseline {                 // Clone + PartialEq + Eq，无 Arc、无闭包
    security: Vec<(PathBuf, Option<(u128, u64)>)>,
    points: Option<(u128, u64)>,
    server: Option<(u128, u64)>,
}
```

它只保存文件指纹（mtime 纳秒 + 文件大小），`current()` / `changed()` 都是纯读文件系统。
因此原文档里"`Baseline` 大概率撞 `'static` 约束"的判断不成立——真正把 `Arc` 搬进 open62541 回调的是 `configure_server` 里的 `PointDataSource` / `Authorization`。第一刀据此调整为先切「零 `'static` 依赖」的三块。

### 拆分结果

```
crates/comm-opcua/src/server/
├── mod.rs          850  地址空间注册（含回调）、多实例运行与重建循环、run_server、tests
├── values.rs        77  write_limits / point_initial_value / point_ua_data_type
├── diagnostics.rs   47  DiagnosticsNodes / write_u64 / add_diagnostic_node
└── reload.rs       133  file_stamp / security_stamp / ReloadKind / Baseline / wait_for_file_change_or_shutdown
```

`server.rs`（1068 行）删除，`git` 识别为 `server.rs → server/mod.rs` 重命名。移出 264 行，全是无 Server 实例依赖的部分：

| 模块 | 依赖 | 性质 |
| --- | --- | --- |
| `values` | `comm_config`、`open62541_sys` 常量 | 纯转换，可独立单测 |
| `diagnostics` | `Server` 句柄（创建节点即可） | 无回调、无 `'static` |
| `reload` | `security::SecuritySettings` + 文件系统 | 只读指纹，不参与重建 |

可见性统一用 `pub(crate)`，`mod.rs` 用 `use` 拉回；`tests` 里的 `write_limits` 路径改为 `super::values::write_limits`。**零逻辑改动**：所有函数体逐行原样搬运，只加了模块文档注释与 `pub(crate)`。

### 验证

| 命令 | 结果 |
| --- | --- |
| `cargo check --workspace --all-targets` | 通过 |
| `cargo test --workspace` | **88 passed / 0 failed**，19 target（与拆分前完全一致） |
| `cargo clippy --workspace --all-targets -- -D warnings` | 通过 |
| `cargo fmt --all -- --check` | 通过 |

### 剩余拆分（第二刀已完成，见下节）

| 目标文件 | 状态 | 说明 |
| --- | --- | --- |
| `values` / `diagnostics` / `reload` | 已完成（第一刀） | 零 `'static` 依赖 |
| `builder.rs` | 已完成（第二刀） | `build_server`、`build_runtimes` |
| `node_registry.rs` | 已完成（第二刀） | `ensure_compatible_points`、`apply_points_store` |
| `address_space.rs` | 待做 | `configure_server`（199 行，唯一 `'static` 区） |
| `mod.rs`（lifecycle） | 待做 | `ServerRuntime`、`ServerContext`、`run_generation`、`run_server` |

---

## 十五、已完成（第二刀）：`builder` 与 `node_registry`

```
crates/comm-opcua/src/server/
├── mod.rs            734  生命周期：ServerRuntime / configure_server / run_generation / run_server / tests
├── builder.rs         93  build_server（安全策略、证书、访问控制）、build_runtimes（多实例装配）
├── node_registry.rs   48  ensure_compatible_points、apply_points_store
├── values.rs          77
├── diagnostics.rs     47
└── reload.rs         133
```

拆分要点：`builder` 只组装 `ServerBuilder`，不注册地址空间；`configure_server` 留在 `mod.rs`（下刀整体迁到 `address_space.rs`），因此 `builder.rs` 反向引用 `super::{ServerRuntime, configure_server}`，`node_registry.rs` 引用 `super::values::{point_initial_value, write_limits}`。仍然**只搬函数体、不改逻辑**。

`mod.rs` 从 850 → 734 行；累计从 1068 行降到 734 行（-31%），且拆出的 5 个模块都有独立职责声明。

### 验证

| 命令 | 结果 |
| --- | --- |
| `cargo check --workspace --all-targets` | 通过 |
| `cargo test --workspace` | **88 passed / 0 failed**，19 target |
| `cargo clippy --workspace --all-targets -- -D warnings` | 通过 |
| `cargo fmt --all -- --check` | 通过 |

### 最后一刀（已完成，见下节）

`address_space.rs` ← `configure_server`（连同 `PointDataSource` / `Authorization` 回调创建，整函数搬运即可，回调的 `'static` 约束不变）；`lifecycle.rs` ← `ServerRuntime`、`ServerContext`、`GenerationEnd`、`run_generation`、`run_server`，`mod.rs` 退化为 `pub use` 薄壳 + `tests`。

---

## 十六、已完成（第三刀）：`server.rs` 拆分收口

### 最终结构

```
crates/comm-opcua/src/server/
├── mod.rs            88  薄壳：mod 声明 + pub use lifecycle::run_server + tests
├── lifecycle.rs     441  ServerRuntime 使用方：GenerationEnd / ServerContext / run_generation / run_server
├── address_space.rs 230  ServerRuntime + configure_server（唯一 'static 回调区）
├── reload.rs        133  file_stamp / security_stamp / Baseline / wait_for_file_change_or_shutdown
├── builder.rs        93  build_server / build_runtimes
├── values.rs         77  write_limits / point_initial_value / point_ua_data_type
├── node_registry.rs  48  ensure_compatible_points / apply_points_store
└── diagnostics.rs    47  DiagnosticsNodes / write_u64 / add_diagnostic_node
```

原 `server.rs`（1068 行）已删除；`lib.rs` 的 `pub use server::run_server` 路径不变，因为 `server/mod.rs` 里 `pub use lifecycle::run_server`。

### 依赖方向（单向，无环）

```
mod ──► lifecycle ──► address_space ──► builder ──► (无 server 内部依赖)
              │              │
              ├──► node_registry ──► values
              ├──► reload
              └──► diagnostics
```

### 唯一 `'static` 区的处理

`configure_server` 连同 `ServerRuntime` 整体搬到 `address_space.rs`，**回调结构一字未改**：`PointDataSource` 仍以 `Arc<WriteStats>` + `Arc<RwLock<PointsConfig>>` 构造，`Authorization` 仍随 `ServerRuntime` 存活（`_authorization` 字段语义不变）。搬迁后 `'static` 约束由编译器原样保留，没有引入新的生命周期参数。

字段可见性只放开到 `pub(crate)`（`run_generation` 要 destructure `runner` / `server` / `diagnostics` / `_authorization`），对外仍是私有。

### 验证

| 命令 | 结果 |
| --- | --- |
| `cargo check --workspace --all-targets` | 通过 |
| `cargo test --workspace` | **88 passed / 0 failed**，19 target |
| `cargo clippy --workspace --all-targets -- -D warnings` | 通过（含 `private_interfaces` 检查） |
| `cargo fmt --all -- --check` | 通过 |

### 收口结论

`server.rs` 从 1068 行单体拆为 8 个文件，最大文件 441 行（`lifecycle.rs`，含 280 行 `run_server`）。
三步顺序的价值：前两刀先把无回调依赖的转换/诊断/指纹/构建/注册逻辑搬走，把 `mod.rs` 压到只剩 `configure_server` + lifecycle；最后一刀才动 `'static` 区，因此唯二的编译问题是 `private_interfaces`（`run_generation` 不该 `pub(crate)`），没有出现指向 open62541 内部的错误。

**整个 7 步推进序列到此全部完成**：C → A → `identity::external` → `node_mapping` → `client_api.rs` 拆分 → NodeMapping 入订阅 → `server.rs` 拆分。


`server.rs` 拆分的顺序结论：先切无回调依赖的部分（已完成两刀），再切 `address_space`（唯一 `'static` 区，整函数搬运即可），最后 lifecycle 收口；不要一次性动四块，否则编译错误会大量指向 open62541 内部而非本次改动。







