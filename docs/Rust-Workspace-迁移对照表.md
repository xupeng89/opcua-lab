# opcua-lab Workspace 迁移对照

本文记录 `opcua-lab` 从单体大文件到 crate / 模块结构的迁移过程、每步的验证方式，以及迁移后仍未补的缺口。内容按 **已完成** 与 **剩余** 两部分组织，已完成项只保留结论与验收方式，不再保留过程中的预判与临时方案。

## 一、总览

| 事项 | 状态 | 当前位置 |
| --- | --- | --- |
| `comm-core` 纯目录拆分 | ✅ 已完成 | `point/` `store/` `event/` `identity/` |
| 协议层入口脱离 `AppConfig` | ✅ 已完成 | `run_server(opcua, points)` / `run_client(connections, points)` |
| `comm-core::identity::external` | ✅ 已完成 | `identity/external.rs`（177 行） |
| `comm-opcua::node_mapping` | ✅ 已完成 | `node_mapping.rs`（`NodeMapper`）；映射表已下沉为 `comm_core::PointRegistry` |
| `client_api.rs` 拆分 | ✅ 已完成 | `client/` 7 个文件 |
| `PointRegistry` 接入订阅 | ✅ 已完成 | `client/subscription.rs::start_mapped` |
| `server.rs` 拆分收口 | ✅ 已完成 | `server/` 9 个模块文件 + `integration_test.rs`（原 1068 行） |
| 诊断节点模块化 | ✅ 已完成 | `server/diagnostics.rs` |
| `common::conversion` 统一 | ✅ 已完成 | `common/conversion.rs`（112 行） |
| `client::discovery`（GetEndpoints） | ✅ 已完成 | `crates/comm-opcua/src/client/discovery.rs` |
| LDS 发现（`FindServers` / `FindServersOnNetwork` / `RegisterServer`） | ✅ 已完成（async-opcua Client；`LdsRegistration` 周期注册/停服注销） | `crates/comm-opcua/src/lds.rs` |
| 独立标准 LDS 服务端 | ✅ 已完成（独立进程 `opcua-lds`，`config/lds.toml`，`DiscoveryServer`，None/匿名） | `crates/comm-opcua/src/discovery_server/`、`apps/opcua-lds/`（旧内置入口 `server/lds_server.rs` 仅返回 Unsupported） |
| 订阅恢复 | ✅ 已完成（会话重激活） | 心跳失败先进入 `session_recovery_ms` 恢复窗口，客户端对象不销毁，open62541 重连后 `ActivateSession` 复用原会话，订阅不重建；`TransferSubscriptions` 协议层保留但不需要用于本端恢复 |
| `comm-mqtt` 接入 workspace | ✅ 已完成 | `crates/comm-mqtt/`：topic/payload/config/bridge + 4 个端到端测试，见 `docs/MQTT-桥接.md` |
| 诊断指标读取聚合 | ✅ 已完成 | `comm-opcua/src/client/diagnostics.rs`：`ServerMetrics` + `read_server_metrics` |
| 客户端安全文件热重载 | ✅ 已完成 | `security::SecurityFileWatcher`；CLI/TUI 会话检出变化后重连并重新读盘 |
| 客户端写入队列 | ✅ 已完成 | `client/write_queue.rs` 有界 FIFO；仅重放未送达错误，TUI 跨会话补发 |
| SecureChannel 续期验证 | ✅ 已完成 | open62541 自动 OPN renew；2s 短寿命测试验证续期后会话/读值正常 |
| 跨协议 Point Registry | ⏳ 基座已完成 | `comm-core/src/identity/registry.rs`；元数据、当前值、持久化未纳入 |
| 跨协议 Communication Router | ❌ 未做 | — |
| 删除 `client_api` 兼容层 | ✅ 已完成 | 调用方统一走 `comm_opcua::client` |

## 二、已完成

### 1. `comm-core` 纯目录拆分

按 point / store / event / identity 拆目录，`lib.rs` 只做 re-export，外部调用路径不变。

- `point/model.rs`（39 行）：`PointId`、`PointValue`、质量与元数据
- `store/memory.rs`（201 行）：`PointStore` 内存实现
- `event/point_changed.rs`（17 行）：`RuntimeEvent::PointChanged`
- `identity/`：本地身份与外部身份

验证：`cargo test -p comm-core` 全绿，`cargo check --workspace` 无外部编译错误。

### 2. 协议层入口只吃本协议配置

`run_server` 原先接收 `&AppConfig`，会把“这个应用同时可能有 MQTT / Modbus 角色”的信息带进协议层。改为只接收 `&OpcuaConnections` 与 `&PointsConfig`，角色选择留在 `apps`。

验证：`cargo test --workspace`。

### 3. `comm-core::identity::external`

`ExternalIdentity`（`endpoint` + 可选 `namespace_uri` + 规范化 `identifier`）与 `RemotePointMapping`（`local_id` ↔ `ExternalIdentity`）。命名空间索引用 URI 表达，索引本身只是运行时下标。

验证：`identity` 模块单测 + `apps/opcua-server/tests/mapping.rs`。

### 4. `comm-opcua::node_mapping`

- `identifier_of`：把 `NodeId` 规范化为 `i=` / `s=` / `g=` / `b=` 形式，不含 `ns=N;` 前缀；
- `NodeMapper`：会话级转换器，绑定 endpoint + URI + 运行时索引，不跨会话复用；
- `PointRegistry`：双向索引（已下沉到 `comm-core`），插入时拒绝“外部节点映射到两个点位”与“点位映射到两个外部节点”。

验证：`mapping.rs` 中 `subscription_resolves_local_id_from_mapping`。

### 5. `client_api.rs` 拆分

原 679 行单文件按职责拆入：

| 文件 | 行数 | 职责 |
| --- | --- | --- |
| `client/connection.rs` | 66 | `connect_checked`、`resolve_namespace` |
| `client/read.rs` | 50 | `read_values`、`read_typed_value` |
| `client/write.rs` | 66 | `write_values`、`write_typed_value` |
| `client/browse.rs` | 190 | `browse_objects`、`browse_tree`、`BrowseNode` |
| `client/attributes.rs` | 60 | DataType / AccessLevel / UserAccessLevel / ValueRank 读取 |
| `client/subscription.rs` | 239 | `SubscriptionSession`、`start` / `start_mapped`、`PointUpdate` |
| `client/run.rs` | 257 | 多连接编排、状态机与重连 |

兼容层已删除：所有调用方统一从 `comm_opcua::client` 取类型/函数，转换函数也从 `client` 统一 re-export，不再保留第二套入口。

### 6. `PointRegistry` 接入订阅

`SubscriptionSession::start_mapped(client, node_ids, mapper, mapping, tx, options)`：只给 NodeId，`point_id` 由映射表反查；未映射或本地点位重复订阅直接报错，不静默退回 NodeId 字符串。

验证：`mapping.rs` 两个用例（映射反查成功、未映射节点拒绝）。

### 7. `server.rs` 拆分收口

原 1068 行单文件 → `server/` 9 个模块文件（另有 `integration_test.rs`）：

| 文件 | 行数 | 职责 |
| --- | --- | --- |
| `server/mod.rs` | 95 | 对外入口、模块编排 |
| `server/lifecycle.rs` | 432 | 启动、运行、停机、重载循环、数据源线程 |
| `server/address_space.rs` | 230 | 地址空间构建 |
| `server/builder.rs` | 93 | `ServerBuilder` 与回调装配 |
| `server/values.rs` | 77 | 值读写回调与 Variant 转换 |
| `server/node_registry.rs` | 48 | 节点注册与 NodeId 分配 |
| `server/diagnostics.rs` | 47 | `ServerDiagnostics` 节点与指标 |
| `server/reload.rs` | 133 | 200ms 文件监听与重建判定 |
| `server/simulation.rs` | 356 | 推送式数据源、模拟器与运行时上下文 |

依赖方向单向无环：`mod → lifecycle → {address_space, builder, values, node_registry, diagnostics, reload, simulation}`。`'static` 回调所需的共享状态集中在 `builder` / `lifecycle` 一处，其余模块只接收引用。

验证：`cargo test --workspace` 实测 441 passed / 0 failed / 7 ignored（30 个测试目标，2026-12-07 本机 debug 构建）；`cargo clippy --workspace --all-targets` 无告警；CI 同口径（`.github/workflows/ci.yml`），基准见 `docs/CI-与性能基准.md`。

### 8. `common::conversion` 统一

`variant_to_string`、`parse_write_variant`、`data_type_name`、`status_to_quality` 从原 `client_api` 与 server 侧的双份实现收敛到 `common::conversion`，两端语义不再漂移。

### 9. 诊断指标读取聚合

八项内部指标（uptime / 点位数量 / 仿真更新 / 外部写入 / 写入拒绝 / 方法调用 / 方法拒绝 / 事件触发）的 NodeId、批量读取与类型解析统一收口到 `client/diagnostics.rs`。TUI 不再维护第二套字段定义与解析逻辑；`metrics.rs` 端到端测试额外用 `read_server_metrics` 校验这些指标口径，方法与事件计数分别在 `methods.rs`、`events.rs` 集成测试中验证递增。审计日志仍是独立文本输出，未并入指标快照。

## 三、剩余缺口

迁移层面的已知缺口已清零。跨协议 `Communication Router` 与 Point Registry 的元数据/持久化属于后续架构演进，单独在总览中标记，不再计入迁移缺口。

## 四、保留的几处设计决策

1. **`comm-opcua` 继续依赖 `comm-config`**：`comm-config` 是纯 DTO（无 IO、无运行时），协议层吃子配置结构不破坏“协议不侵入业务”；不允许再吃 `AppConfig` 整体。
2. **`PointStore` 不改成 Trait**：具体结构体已满足 Server / Client 共享，抽象成 Trait 只引入 `dyn` 分发与 mock 维护成本。
3. **`comm-core` 保留 tokio 依赖**：目前只有 `subscribe()` 一处暴露 `broadcast::Receiver`；等真正需要“core 可被非 tokio 宿主使用”时再包 `EventStream`。
4. **`comm-tui::runtime`（461 行）不下沉到 `comm-opcua`**：它是 UI 编排（连接/订阅/重连/读写的界面状态），不属于协议层。
5. **内置 LDS 必须是独立 `UA_Server` 实例**：open62541 的 `RegisterServer` / `FindServersOnNetwork` 只对 `applicationType = DiscoveryServer` 生效，普通数据 Server 会回 `BadServiceUnsupported`；因此不能把 LDS 能力挂到主 Server 上，只能另起实例、另占端口。应用层启动 LDS 后，对未显式配置 `discovery.lds` 的 Server 连接注入自动注册，现场不配也能被发现。
6. **外部写入 → 设备回写走 `comm-core::WriteBackQueue`**：UA/MQTT 只负责把写入落到 `PointStore`，成功后再入队；由设备侧数据源（目前是 `ModbusSource`）自己 drain、编码、下发。这样协议层不反向依赖 `comm-modbus`，也避免「采集值与外部写入分不清、自己写自己」。队列有界（256，满丢最旧）且只在 `run_server_with_source` 创建一次，热重载不打断。

7. **订阅恢复走会话重激活，不依赖 `TransferSubscriptions` 本端挂载**：open62541 的 `UA_Client_Subscription` 只在 C 内部头文件，Rust 封装无法「按已有 id 挂载本地订阅」；但通道断开时 open62541 会把会话状态退回 `CREATED`，重连后发 `ActivateSession` 复用原会话，服务端订阅与本地监控项都保留。因此心跳失败只进入 `session_recovery_ms` 恢复窗口、不销毁客户端；窗口失败才重建。回归测试 `subscription_survives_transport_cut_without_resubscribe` 用 TCP 中继断链 1.5s 验证通知继续到达。`TransferSubscriptions` 保留为协议能力，不再作为恢复路径。

8. **`crates/open62541`（vendored fork）不作为 workspace 成员**：它只通过根 `Cargo.toml` 的 `[patch.crates-io]` 进入依赖图，用来修正 0.12.1 的事件回调签名（open62541 1.4 传 `UA_KeyValueMap`，旧版按 `UA_Variant` 数组解析会崩）。不纳入成员的原因是：它的 `Cargo.toml` 由上游发布流程生成（`autotests/autoexamples=false`），纳入后 `cargo fmt --all` 与 `clippy -D warnings` 会去检查上游代码，而它的测试也不属于本项目。根清单已用 `exclude = ["crates/open62541"]` 固化这一决定；它的编译仍被任何 workspace 构建覆盖，需要单独类型检查时用 `cargo check --manifest-path crates/open62541/Cargo.toml`（会生成自己的 `Cargo.lock`，不要提交）。

## 五、明确不做

1. 不为架构而新增 crate：`comm-mqtt` 是在真正实现 MQTT 双向桥接之后才纳入 workspace，不是空壳入列；
2. 不把 `PointStore` 改 Trait；
3. 不删旧 CLI（`opcua-server` / `opcua-client` 薄入口），它们是测试与回归的最小载体；
4. 每步只做“移动 + re-export”，不同时改语义，语义变更单独一步便于回滚；
5. 不为了协议覆盖率补 Methods / Events / Historical Access / PubSub。
