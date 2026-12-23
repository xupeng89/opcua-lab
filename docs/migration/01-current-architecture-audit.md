# 01 · 当前 Workspace 架构审计

- 审计日期：2026-12-23
- 分支：`feat/reliability-hardening`
- 基线提交：`bed907728a6e5f00aa6248cb6e1916572805229e`（工作区干净，无未提交修改）
- 工具链：`rustc 1.100.1` / `cargo 1.100.1`，edition 2024
- 基线构建：`cargo check --workspace --all-targets` 通过（缓存命中，0.24s）
- 结论先行：**当前 OPC UA 协议实现完全建立在 open62541 0.12.1（vendored fork）+ open62541-sys 0.6.5 之上；`comm-core`、`comm-points`、`comm-config`、`comm-mqtt`、`comm-modbus` 没有 open62541 依赖（仅注释提及）**。迁移的主战场是 `comm-opcua`（42,373 行 Rust）及其测试（26 个集成测试二进制）。

---

## 1. Workspace 成员与代码规模

| 成员 | Rust 行数（含测试） | 职责 | 协议库依赖 |
| --- | ---: | --- | --- |
| `crates/comm-config` | 3,747 | 应用配置 DTO、TOML 解析与跨字段校验（连接、点位、安全、发现、订阅、可靠性） | 无 |
| `crates/comm-core` | 2,502 | 协议无关通信模型：`PointStore`、`PointValue`、`PointQuality`、`PointState`、`PointMetadata`、`PointValueSource`/`PointUpdateSink`、`WriteBackQueue`、`PointRegistry` | 无 |
| `crates/comm-points` | 9,553 | 点位配置领域模型与校验：`PointConfig`、`PointDataType`、`PointIoType`、`AccessLevel`、`UserAccessLevel`、`EngineeringUnit`、`EngineeringRange`、`WriteLimits`、Methods/Events/Views/Struct/Enum 配置 | 无 |
| `crates/comm-simulation` | 312 | `SimulationSource` / `StaticSource`，实现 `PointValueSource` | 无 |
| `crates/comm-dtsp-source` | 1,924 | DTSP 外部数据源适配与点位映射契约 | 无 |
| `crates/comm-mqtt` | 2,353 | MQTT 桥接：PointStore ↔ MQTT topic，独立于 OPC UA | `rumqttc` |
| `crates/comm-modbus` | 2,767 | Modbus TCP 采集器，实现 `PointValueSource`（寄存器合并读） | 自研 codec |
| `crates/comm-opcua` | 42,373 | **OPC UA 协议适配层**：Client、Server、安全、发现、映射、诊断、历史、事件、方法 | `open62541` + `open62541-sys` |
| `crates/comm-tui` | 12,590 | 通用 TUI 运行时、状态机与视图，直接 import `comm_opcua::client::*` 具体 API | 传递依赖 `comm-opcua` |
| `crates/open62541`（vendored，exclude） | 不计入 | 上游 open62541 Rust 绑定 fork（修正事件回调签名），经 `[patch.crates-io]` 参与构建 | FFI |
| `apps/opcua-server` | 27,875（其中测试 ~24k） | Server 主程序、CLI 证书/CA/审批工具链、26 个集成/故障/性能/互操作测试 | 通过 `comm-opcua` |
| `apps/opcua-client` | 55 | CLI 薄入口：加载配置、启动 `ManagedConnection` | 通过 `comm-opcua` |
| `apps/opcua-server-tui` | 2,262 | Server 管理 TUI：spawn server 子进程、日志、安全面板 | 通过 `comm-opcua` / `comm-tui` |
| `apps/opcua-client-tui` | 2,515 | Client TUI：多 Server Workspace、浏览/读写/订阅/安全面板 | 通过 `comm-opcua` / `comm-tui` |

辅助资产：

- `config/`：`active.toml`、`server_8840.toml`、`server_8841.toml`、`server_common.toml`、`server-no-security.toml`、`client.toml`、`client_project.toml`、`points.toml`、`points-no-security.toml`、`points-modbus-demo.toml`、`pki/`。
- `scripts/`：证书生成/轮换（`gen-dev-certs.sh`、`rotate-server-cert.sh`）、互操作（`interop_asyncua.py`）、性能对比（`compare_perf.py`）、soak/发布冒烟脚本。
- `docs/`：33 篇既有设计/说明文档（架构、安全、类型矩阵、时间语义、各功能域文档与 T6.x 基线）。
- `.github/workflows/`：`ci.yml`（fmt、clippy `-D warnings`、Linux/macOS 全量测试、Windows 构建 + 核心 crate 单测、release smoke）、`bench.yml`。
- 无根 `tests/` 目录；集成测试位于 `apps/opcua-server/tests/`（26 个二进制）与各 crate 内 `#[cfg(test)]`。

## 2. 模块依赖关系

```text
comm-points ──► comm-core ──► comm-simulation / comm-dtsp-source
                    ▲
comm-config ────────┼──► comm-mqtt
     │              ├──► comm-modbus
     │              └──► comm-opcua ──► comm-tui ──► opcua-client-tui / opcua-server-tui
     └──────────────────► comm-opcua ──► opcua-server / opcua-client
```

由各 `Cargo.toml` 核对得到的内部依赖边：

| Crate | 依赖的内部 crate |
| --- | --- |
| `comm-config` | 无 |
| `comm-points` | 无 |
| `comm-core` | `comm-points` |
| `comm-simulation` | `comm-core`、`comm-points` |
| `comm-dtsp-source` | `comm-core`、`comm-points` |
| `comm-modbus` | `comm-config`、`comm-core`、`comm-points` |
| `comm-mqtt` | `comm-config`、`comm-core` |
| `comm-opcua` | `comm-config`、`comm-core`、`comm-points` |
| `comm-tui` | `comm-core`、`comm-opcua`、`comm-points` |
| `apps/opcua-server` | `comm-config`、`comm-core`、`comm-modbus`、`comm-opcua`、`comm-points`、`comm-simulation`（dev: `comm-dtsp-source`、`comm-tui`、`open62541`、`open62541-sys`） |
| `apps/opcua-client` | `comm-config`、`comm-opcua` |
| `apps/opcua-client-tui` | `comm-config`、`comm-opcua`、`comm-tui` |
| `apps/opcua-server-tui` | `comm-config`、`comm-opcua`、`comm-tui` |

结论：

1. **依赖方向整体正确**：`comm-core` / `comm-points` / `comm-mqtt` / `comm-modbus` 已被隔离，不依赖 `comm-opcua` 或 open62541。
2. **`comm-tui` 反向依赖 `comm-opcua` 的具体 client 类型**（82 处引用），且直接 import 子模块函数/类型（`ClientHandle`、`NodeRef`、`SubscriptionSession`、`browse_tree_scoped` 等）。这是 TUI 迁移的主要耦合点。
3. **`apps/opcua-server` 的 dev-dependencies 直接依赖 `open62541` / `open62541-sys`**，测试夹具 `tests/common/mod.rs` 使用 `open62541::ua` 类型构造客户端/直接调用底层 API；清理 open62541 时测试代码也必须一并迁移。
4. `Cargo.toml` 使用 `[patch.crates-io] open62541 = { path = "crates/open62541" }`；`crates/open62541` 被 workspace `exclude`，不参与 fmt/clippy。

## 3. open62541 使用位置

全仓库（排除 `crates/open62541` 与 `target`）含 `open62541` 引用的文件 65 个；其中显式 `use open62541::...` 的文件 57 个；`open62541-sys` 直接引用 27 个文件。按职责分类：

### 3.1 `comm-opcua` Client 侧（9,112 行）

| 文件 | open62541 用途 |
| --- | --- |
| `client/connection.rs` | `AsyncClient::new`、`ClientBuilder`（加密/证书/用户令牌）、`connect`、读取 NamespaceArray |
| `client/handle.rs` | 包装 `AsyncClient`，`Deref` 暴露给协议级测试 |
| `client/discovery.rs` | `ClientBuilder` GetEndpoints、解析 `ua::EndpointDescription` |
| `client/browse.rs` | Browse / BrowseNext / 节点属性 |
| `client/read.rs` / `write.rs` | 单点/批量 Read、Write、类型转换 |
| `client/subscription.rs` | `SubscriptionBuilder`、`AsyncSubscription`、`AsyncMonitoredItem`、`DataChangeFilter`（unsafe 写 POD 字段）、`ua::DataChangeTrigger` |
| `client/events.rs` | 事件订阅（EventFilter/字段选择、`create_event` 客户端侧解析） |
| `client/history.rs` | 原始/处理后/事件历史读、历史更新（大量 `open62541_sys` 原始结构） |
| `client/write_queue.rs` | 基于 `ua::NodeId` 的节点标识与重放目标解析 |
| `client/call.rs` / `attributes.rs` / `diagnostics.rs` / `scan.rs` / `namespace.rs` / `structure.rs` | 方法调用、属性/结构 schema 读取、服务端诊断节点、网段探测、Namespace 解析、结构体字段编解码 |
| `client/run.rs`、`managed.rs`、`reliability.rs` | 客户端生命周期：重连、心跳、退避、会话恢复；`managed.rs` 使用 `LocalSet` + `spawn_local` + **无界 `mpsc::unbounded_channel`** |

### 3.2 `comm-opcua` Server 侧（22,845 行）

| 文件 | open62541 用途 |
| --- | --- |
| `server/builder.rs` | `ServerBuilder`（安全策略、证书、私钥、trust list、`ServerAccessControl`、SO_REUSEPORT 语义） |
| `server/address_space.rs`（5,839 行） | 唯一 `'static` 回调装配区：Namespace、Object/Variable/View/Method/DataType 节点创建、`PointDataSource`、属性（Description/EURange/EngineeringUnits 等）、EventNotifier、自定义枚举/结构 `CustomDataType` |
| `server/lifecycle.rs` | 按配置代次运行、`thread::scope` + 诊断线程 + 事件监控线程 + 重启/热重载编排 |
| `server/node_registry.rs` / `hot_update.rs`（2,457 行） | 热重载兼容性校验、在线节点增删改、PointStore 同步 |
| `server/events.rs` | 事件订阅服务端：EventNotifier 位（unsafe 写 POD）、阈值监控线程、`create_event` |
| `server/methods.rs` | Method 节点与回调、参数校验、写 PointStore/WriteBackQueue |
| `server/history.rs`（6,267 行） | 服务端历史数据库：`UA_HistoryDatabase` 原生回调、内存环形缓冲 + SQLite 持久化、聚合、事件历史、历史更新（**`unsafe` 119 处，全仓库最高**） |
| `server/values.rs` / `diagnostics.rs` / `reload.rs` / `service_hook.rs` | 类型/默认值转换、诊断节点、文件指纹、服务钩子 |
| `server/browse_acl.rs` / `authorization.rs`（1,136 行） | `UA_AccessControl` 回调：证书信任、None 通道仅发现、节点级读写/方法权限、角色裁剪 `UserAccessLevel` |
| `server/lds_server.rs` + `lds.rs`（705 行） | LDS 服务端注册/发现（直调 `open62541-sys`） |
| `server/integration_test.rs`（3,381 行） | 进程内 Server 集成测试（29 个测试） |

### 3.3 安全与发现

| 文件 | open62541 用途 |
| --- | --- |
| `security.rs`（832 行） | `Certificate` / `PrivateKey` 加载、`ua::MessageSecurityMode`、SecurityPolicy URI、多证书组、`SecurityFileWatcher` |
| `security/certificate.rs` / `trust.rs` / `ca.rs` / `approval.rs` / `precheck.rs` / `initialize.rs` / `import.rs` / `rotate.rs` | 证书生成/校验/CSR/CA/信任列表/拒绝目录/轮换/启动预检；主要使用 Rust 侧工具，但证书/私钥类型与 open62541 对接 |
| `rejected.rs`（`unsafe` 41 处） | 不受信证书落盘（`UA_AccessControl` 拒绝回调） |
| `mdns.rs` / `client/scan.rs` / `lds.rs` | mDNS 注册/浏览、网段探测、LDS FindServers/RegisterServer（部分直调 `-sys` 补齐高层未导出的服务） |
| `data_source.rs`（769 行） | `PointDataSource` 实现 open62541 `DataSource` trait：Read/Write 回调、类型/范围/权限校验、结构体解码、陈旧判定 |

### 3.4 测试与脚本

- `apps/opcua-server/tests/common/mod.rs` 及 `events.rs`、`history.rs`、`hot_reload.rs`、`lds.rs`、`multi_client.rs` 等直接 `use open62541::ua` / `open62541_sys` 构造协议级断言/客户端。
- `scripts/interop_asyncua.py`：第三方 Python `asyncua` 互操作验证（当前用于测试 open62541 Server/Client 的互操作性）。
- `scripts/gen-dev-certs.sh` / `rotate-server-cert.sh`：证书生成与轮换脚本（与 open62541 无代码耦合，但证书格式/扩展需与 async-opcua 验证器兼容）。
- `.github/workflows/ci.yml` 注释与构建依赖：`cmake`、`libclang-dev`、`clang`（open62541-sys 构建 C 代码与 bindgen 需要）；`LIBCLANG_PATH`（Windows）。

## 4. C FFI 与 unsafe 使用位置

- 排除 vendored `crates/open62541` 后，`unsafe` 关键字出现 **386 次**（含注释/文档中的字样；实际 unsafe 块集中在下列文件）。
- 按文件 Top：

| 文件 | unsafe 次数 | 用途 |
| --- | ---: | --- |
| `comm-opcua/src/server/history.rs` | 119 | `UA_HistoryDatabase` / `UA_HistoryReadResponse` / `UA_Array_*` / `UA_DataValue` / filter operand 等 C 结构体与回调 |
| `comm-opcua/src/client/history.rs` | 62 | HistoryRead/Update 请求结构体与 `ua::ExtensionObject` 编解码 |
| `comm-opcua/src/authorization.rs` | 45 | `UA_AccessControl` 虚拟表回调（`get_user_access_level`、`get_user_executable`、`get_user_access_level_on_object`） |
| `comm-opcua/src/rejected.rs` | 41 | 拒绝证书回调中写入 rejected 目录、读取用户名上下文 |
| `comm-opcua/src/lds.rs` | 28 | 直调 `UA_Server_register_discovery` / `UA_Client_findServers` 等未封装 FFI |
| `comm-opcua/src/server/browse_acl.rs` | 19 | Browse 权限过滤（`UA_BrowseResult`、`UA_ReferenceDescription`） |
| `comm-opcua/src/server/lds_server.rs` | 16 | LDS 服务端配置与网络服务注册 |
| `comm-opcua/src/client/subscription.rs` | 15 | `DataChangeFilter` POD 字段写入、监控项参数构建 |
| `apps/opcua-server/tests/common/mod.rs` 等 | 6+ | 测试辅助 |
| `comm-tui/src/process.rs` | 5 | Unix `libc::kill` 子进程信号（与 OPC UA 无关，可保留） |
| `comm-opcua/src/server/service_hook.rs` | 5 | `UA_Server_addServiceHook`（LDS/诊断统计钩子） |
| `comm-opcua/src/data_source.rs` | 3 | `UA_DataSource` 回调上下文、结构体 ExtensionObject 编码 |
| `comm-opcua/src/server/methods.rs` | 3 | `UA_MethodCallback` 回调上下文 |
| `comm-opcua/src/client/events.rs` | 2 | 事件字段/过滤器原始结构 |
| `comm-opcua/src/server/lifecycle.rs` | 2 | 服务端统计读取/服务钩子 |
| `comm-opcua/src/server/events.rs` | 1 | ObjectAttributes EventNotifier 位（`init()` 后写 POD） |
| `comm-opcua/src/security.rs` / `security/certificate.rs` | 各 1 | `open62541` 证书类型转换/FFI 小段 |
| `apps/opcua-server-tui/src/main.rs` | 1 | Unix 子进程信号（与 OPC UA 无关） |

**不可直接替换的 FFI 能力**（需在 async-opcua 侧找对应或应用层自实现）：

1. `UA_AccessControl` 细粒度节点级读写/方法权限与 None 通道仅发现限制；
2. `UA_HistoryDatabase` 原生历史读写/更新回调（含聚合、事件历史、修改历史）；
3. LDS 服务端注册与 `FindServersOnNetwork` 补充调用；
4. open62541 `ServerAccessControl` 的 rejected 证书落盘钩子；
5. 服务端统计 `UA_Server_getStatistics`（当前会话数等诊断节点）；
6. `UA_Server_addServiceHook`；
7. 自定义枚举/结构 `CustomDataType` 注册与结构体二进制编解码。

## 5. 当前 Client 实现

```text
apps/opcua-client / comm-tui
  └─ managed::run_managed_connection  （每连接一个 tokio LocalSet 内任务）
       ├─ retry/backoff: reliability::ConnectionStateMachine + RetryPolicy
       ├─ connect_with_discovery(endpoint, probe_timeout, security, discovery)
       │    ├─ resolve_endpoint → GetEndpoints → 按安全策略/模式选择
       │    └─ connect_checked → ClientHandle(AsyncClient) → 读取 ServerStatus.State 探活
       ├─ initialize_session: resolve_namespaces → NodeMapper + browse 点位发现 → 映射校验
       ├─ SubscriptionSession（open62541 AsyncSubscription / AsyncMonitoredItem）
       │    ├─ 监控项 → mpsc::unbounded_channel<PointUpdate>（无界）
       │    ├─ 死区 DataChangeFilter、队列大小、丢弃最旧、诊断快照
       │    └─ 订阅恢复依赖 open62541 重连 + ActivateSession 复用会话
       ├─ 心跳/探活、SecurityFileWatcher（证书变更触发重连）
       └─ 断线：退避重连；unavailable_updates 补发 Bad；process-local 状态机
```

要点：

- **连接对象**：`ClientHandle` 仅包装 `AsyncClient` 并 `Deref`（文档声明仅协议级测试使用，但 `comm-tui` 大量直接使用 client 函数）；Session 与 EventLoop 概念被 open62541 封装在 `AsyncClient` 内部，调用方不管理 EventLoop 任务。
- **要求 `LocalSet` + `spawn_local`**：open62541 `AsyncClient` 非 `Send`，`managed.rs`/`client/run.rs` 必须在 `LocalSet` 中运行。这是迁往 Tokio 原生（`Arc<Session>` + `SessionEventLoop` 可 `spawn` 到多线程 runtime）时的直接收益点。
- **订阅**：`SubscriptionSession` 负责创建/删除订阅、增删改监控项、修改采样/发布间隔、事件通道、诊断快照；`Client TUI` 通过 `SubscriptionCommand` 驱动。ID 体系：`SubscriptionId`/`MonitoredItemId` 为 open62541 的 `u32`，业务 `PointId` 由 `NodeMapper`/`PointRegistry` 维护，三者未统一在一个管理器中。
- **重连**：`ConnectionStateMachine` 是纯状态模型（Stopped/Disconnected/Connecting/Connected/Degraded/Reconnecting），实际连接由 `run_managed_connection` 外层循环重建 `ClientHandle`；不存在独立 `ConnectionManager`。`reliability.rs` 只建模状态，不持有连接。
- **写入验证**：服务端 `data_source.rs` 在 `PointDataSource::write` 中做 AccessLevel/write_limits/DataType/结构校验；客户端 `client/write.rs` 做写入前类型准备与错误分类，`write_queue.rs` 有界可重放队列。
- **安全**：`SecuritySettings::from_config` → `ClientBuilder::default_encryption(cert, key)` + policy URI + mode + certificate verification/accept_all + username/password；不支持证书认证用户令牌（仅用户名/密码/匿名）；`SecurityFileWatcher` 监控证书/私钥文件变更。
- **发现**：`client/discovery.rs`（GetEndpoints + 选择）、`client/scan.rs`（网段端口探测）、`mdns.rs`、`lds.rs`（FindServers/OnNetwork）。
- **历史/事件/方法**：`client/history.rs`、`client/events.rs`、`client/call.rs` 提供完整能力，但大量依赖 open62541 原始 FFI 结构。

## 6. 当前 Server 实现

```text
run_server_with_source(connections, points, point_store, source, ...)
  └─ lifecycle: 按配置“代”循环
       ├─ build_runtimes：每个 connection 一个 ServerRuntime
       │    ├─ builder::build_server：ServerBuilder（endpoint、证书/私钥、trust_list、ServerAccessControl、queue size）
       │    ├─ address_space::configure_server：
       │    │    ├─ NamespaceArray 注册与解析
       │    │    ├─ 诊断节点（session_count/uptime/point_count/updates/writes/rejects/methods/events）
       │    │    ├─ Objects/Variables/Views/Methods/Enums/Structs/VariableTypes
       │    │    ├─ PointDataSource 绑定（PointStore + FreshnessTableSlot + WriteStats + WriteBackQueue）
       │    │    ├─ Authorization → ServerAccessControl（节点级读写/方法权限）
       │    │    └─ HistorySlot → UA_HistoryDatabase、EventNotifier
       │    └─ 每实例独立 Runner + 诊断线程（thread::sleep 1s）
       ├─ 16 个 event monitor 线程：阈值上升沿触发 create_event
       ├─ 主线程 thread::scope 等待 runner/配置重载/停止信号
       └─ reload：配置文件指纹变化 → 校验兼容性 → 增量热更新或整代重建
```

- **多实例**：`OpcuaConnections` 中每个 enabled server 连接独立 `Server`、独立 endpoint、独立证书/安全配置、独立命名空间索引；但全部共享同一个 `PointStore`、`WriteStats`、`HistorySlot`、`WriteBackQueue`。`multiple_servers_share_point_store` 场景在 `apps/opcua-server/tests/multi_client.rs` / `source.rs` 等测试中覆盖。
- **数据流**：
  - 外部 → 业务：`PointValueSource::run(context, sink)` → `PointUpdateSink::send(PointValueUpdate)` → 生命周期写入 `PointStore`（`register/update`）→ server 侧 `PointDataSource` 读回调或 `write_external`/方法回调读取；断线/采集失败以 `PointQuality::Bad` 写入。
  - 业务 → 外部：`PointDataSource` 读 `PointStore::get` + 新鲜度判定（Uncertain/Good）→ DataValue（Value/SourceTimestamp/ServerTimestamp/StatusCode）；写入走 `PointDataSource::write` → 权限/类型/界限校验 → `PointStore::write_external` → 成功后 `WriteBackQueue` 入队给 Modbus/PLC。
- **权限**：`authorization.rs` 基于配置 `users` + 点位 `read_roles`/`write_roles` 生成 `UA_AccessControl`；`admin` 角色不受限；None 通道只允许发现服务（除非 `allow_none_sessions = true`）。
- **安全**：Basic256Sha256 / Aes128Sha256RsaOaep / Aes256Sha256RsaPss（拒绝已废弃的 Basic128Rsa15/Basic256），Sign/SignAndEncrypt；证书/私钥/trust_list/crl_list/rejected_dir/多证书组；无证书自动续期（`rotate.rs` 需手动/脚本轮换，文件 watcher 触发重载）。
- **高级功能**：Methods、Events（阈值规则 + 历史事件）、History（内存 + SQLite + 聚合 + 修改历史）、Views、自定义 Enum/Struct DataType、VariableType、Browse ACL、LDS Server、mDNS 注册、热重载（点位/方法/视图增量更新）、多命名空间。
- **线程模型**：服务端是 open62541 内部线程 + `std::thread::scope` 诊断线程 + 事件监控线程；多处 `thread::sleep`；与“Tokio 原生异步、不得在 Tokio 链路里同步阻塞”的目标架构存在结构性差距，需整体改为 Tokio 任务 + `CancellationToken`。

## 7. 订阅、重连与安全实现要点

| 主题 | 现状 | 迁移关注 |
| --- | --- | --- |
| 订阅 | 客户端 `SubscriptionSession`（open62541 `AsyncSubscription`）；服务端由 open62541 内置订阅管理，`SimpleNodeManager` 式采样需由 `PointDataSource`/monitored item 对接 | async-opcua 服务端需通过 `NodeManager::create_monitored_items` + `SubscriptionCache::data_notifier`（推送）或 `SyncSampler`（拉取）实现；注意采样队列上限（async-opcua 默认 `MAX_DATA_CHANGE_QUEUE_SIZE = 10`） |
| 重连 | 外层循环重新建 `ClientHandle` + 退避 1s→30s；心跳基于 `ServerStatus.State` 读；会话恢复依赖 open62541 自动重连 + ActivateSession | async-opcua 的 `SessionEventLoop` + `SessionRetryPolicy` 已内置重连、保留/重建会话、`recreate_subscriptions`（先 TransferSubscriptions 后重建）；需测试订阅恢复语义并通过 `SessionPollResult` 映射连接状态 |
| 事件循环 | 无显式 EventLoop 管理（open62541 内部驱动） | **async-opcua 必须主动 poll/run `SessionEventLoop`**；若 EventLoop 任务停止，Session 不可再被业务使用，必须纳入 TaskManager |
| 安全 | 用户名/密码 + 匿名；证书校验/信任目录/CRL/rejected；无证书认证用户令牌 | async-opcua 支持 SecurityPolicy None/Basic256Sha256/Aes128/Aes256、MessageSecurityMode、X509 应用实例证书、`CertificateStore`（trusted/rejected/check_time/reload）、可插拔 `CertificateValidator`、`AuthManager`（匿名/用户名密码/X509/Issued）、`effective_user_access_level`、`is_user_executable`；需验证 CRL 与“None 通道仅发现”的应用层实现方式 |
| 发现 | GetEndpoints、FindServers/OnNetwork、mDNS、网段扫描、内置 LDS | async-opcua `Client::get_endpoints`/`find_servers`/`find_servers_on_network` 已支持；LDS Server 本体与 mDNS 在 async-opcua 中未提供（见 02 审计），需保留应用层实现（`mdns-sd`）或直写协议 |
| 写队列 | `client/write_queue.rs` 有界 FIFO（容量/最大年龄可配） | 可保留业务模型，脱离 `ua::NodeId` 改用 `NodeRef`/业务节点标识 |

## 8. PointStore 与 DataSource 调用关系

```text
             ┌───────────────────────────── PointStore (comm-core, Arc<RwLock<HashMap>> + broadcast) ──────────────────────────┐
             │                                                                                                               │
 数据源        │   PointValueSource::run(ctx, sink) ──sink.send(PointValueUpdate)──► 生命周期消费循环 ──register/update──►   │
 (simulation/ │                                                                                                               │
  modbus/dtsp)│   ◄── ctx.store() / ctx.write_back()                                                                       │
             │                                                                                                               │
 OPC UA 服务端│   PointDataSource::read: store.get + FreshnessPolicy + WriteLimits/AccessLevel 校验 → DataValue             │
 (open62541) │   PointDataSource::write: 校验 → store.write_external → (可选) WriteBackQueue.push                            │
             │   server/node_registry + hot_update: 注册/迁移/注销 PointStore 值 + 元数据                                     │
             │                                                                                                               │
 订阅/客户端 │   client/subscription.rs 收到 DataChange → PointUpdate → 上层（TUI）/ PointRegistry                         │
             └───────────────────────────────────────────────────────────────────────────────────────────────────────────────┘
```

- `PointStore` 提供 `register`、`register_metadata`、`update`、`write_external`、`unregister`、`subscribe`（broadcast `RuntimeEvent`）等；`PointMetadata` 保存 `access`、`engineering_unit`、`engineering_range`、`write_limits`。
- 无界问题：`managed.rs` 的事件通道是 `mpsc::unbounded_channel`，违反“不允许无界 Channel”的新规则；`PointStore` 的 broadcast 容量可配（`event_capacity`，有界但落后会 `Lagged`）。
- DataSource 的 `SourceRuntimeContext` 持有 `Arc<RwLock<PointsConfig>>`、`PointStore`、`WriteBackQueue`、停止标志与代次；迁移后应继续保留该抽象，不向 MQTT/Modbus 暴露 async-opcua 类型。
- 当前数据源 `run` 为同步阻塞签名（`fn run(&mut self, context, sink)`），由 `apps/opcua-server` 在独立线程中运行；新运行时需决定保留同步采集线程并通过有界 channel 接入 Tokio（避免阻塞 Tokio worker）。

## 9. 测试覆盖情况

- 全仓库 `#[test]` / `#[tokio::test]` 共 **866** 处（排除 vendored open62541）。
- `apps/opcua-server/tests/`：**26 个集成测试二进制** + `common/mod.rs`（751 行测试夹具：临时端口分配、真实 server 子进程启停、证书/配置生成、连接重试）。覆盖主题：
  - 基础通信 `communication.rs`、`mapping.rs`、`source.rs`、`views.rs`、`grouping.rs`
  - 订阅 `subscription.rs`、`write_queue.rs`
  - 重连/故障 `reconnect.rs`（2,104 行，22 测试）、`fault.rs`、`stress.rs`、`multi_client.rs`（2,312 行）、`channel_renewal.rs`
  - 安全 `auth.rs`、`security_check.rs`、`secure_cli.rs`、`csr_approval.rs`
  - 功能域 `events.rs`（1,683 行）、`methods.rs`（1,024 行）、`history.rs`（1,304 行）、`lds.rs`、`hot_reload.rs`（7,937 行，40 测试）、`metrics.rs`
  - 性能/Soak `performance.rs`（1,154 行）、`stale_threshold.rs`、`soak_24h.rs`（989 行）
  - 互操作 `interop.rs`（2 个 `#[ignore]`，需 Python asyncua）
- `comm-opcua` 单测：`server/integration_test.rs`（29）、`server/history.rs`（45）、`client/write_queue.rs`（12）、`client/*` 各模块 4~6 个、`server/node_registry.rs`（13）、`server/hot_update.rs`（12）、`server/values.rs`（6）。
- 其他：`comm-points`（54+15+14+...）、`comm-tui`（view 33/input 24/state 23 等）、`comm-core`/`comm-config`/`comm-mqtt`/`comm-modbus`/`comm-simulation`/`comm-dtsp-source` 均有单测。
- `#[ignore]` 手动用例：24h soak、10k 点压力、长时间稳定性、多客户端故障组合（5/20 客户端）、性能基线采集、Python asyncua 互操作、mDNS 多播、FakeDtsp 子进程。
- 当前测试强依赖 open62541 类型（`open62541::ua`）与行为（如 SO_REUSEPORT、open62541 事件回调、open62541 错误码映射），**迁移到 async-opcua 后不能原样复用**，必须改写协议级断言并保留业务断言。

## 10. 保留 / 重构 / 删除清单

### 保留（业务价值，不随协议迁移改变）

| 代码/资产 | 理由 |
| --- | --- |
| `comm-core`（PointStore、PointValue/Quality/Metadata/Freshness、PointRegistry、PointValueSource/PointUpdateSink、WriteBackQueue） | 已验证的业务模型；已零协议依赖；仅做少量增量（如 `ConnectionState`/`ConnectionStatus`/`CommunicationEvent`/`HealthStatus` 与错误分类） |
| `comm-points`（PointConfig、IoType/DataType/AccessLevel/UserAccessLevel、EngineeringUnit/Range、WriteLimits、Methods/Events/Views/Struct/Enum 配置校验） | 配置领域模型与校验规则完整；保持零协议依赖 |
| `comm-config`（TOML 模型、继承/合并/校验、安全/发现/订阅/可靠性配置） | 使用场景稳定；只需新增迁移相关配置（如连接管理、退避、最大重试、证书管理） |
| `comm-mqtt`、`comm-modbus`、`comm-simulation`、`comm-dtsp-source` | 与 OPC UA 解耦，必须保持不受影响 |
| `apps/opcua-server` 的 CLI 证书/CA/审批/预检工具链、配置加载与源选择逻辑 | 运维场景价值高；底层证书工具部分需适配 async-opcua 的 DER/PEM 读取与验证器 |
| `scripts/gen-dev-certs.sh`、`rotate-server-cert.sh`、`interop_asyncua.py`、`compare_perf.py` | 性能/互操作/证书运维资产，可继续复用（证书需验证与 async-opcua 兼容） |
| 集成测试场景清单与配置夹具设计（真实子进程、真实 endpoint、临时端口、证书矩阵） | 测试“场景”保留；协议层调用与类型断言改写为 async-opcua |
| `comm-tui` 的视图/状态/输入层（除 OPC UA 调用适配外） | 交互与展示业务，不应重写；通过适配层切到新业务 API |

### 重构（协议相关，按新架构重写）

| 代码 | 目标 |
| --- | --- |
| `comm-opcua/src/client/*` | 迁到 async-opcua：`Client`/`ClientBuilder`/`SessionBuilder`/`SessionEventLoop`、`Browser`、Read/Write/Call、Subscription/MonitoredItem、History/Events；新增 `ConnectionManager`、`Session` 生命周期、`SubscriptionManager`、`TaskManager` |
| `comm-opcua/src/server/*` | 迁到 async-opcua `ServerBuilder` + 自定义 `NodeManager`（`InMemoryNodeManager`/`SimpleNodeManager` 或直接实现 `NodeManager`）；`PointDataSource` → `NodeManager` 读/写/监控项/方法回调；移除线程/`thread::scope` 模型，改 Tokio 任务 |
| `comm-opcua/src/security.rs` / `security/*` | 证书生成/校验/CSR/CA/审批工具保留；连接与信任校验改 async-opcua `CertificateStore`/`CertificateValidator`；`SecuritySettings` 保持配置边界 |
| `comm-opcua/src/authorization.rs` | `ServerAccessControl` → async-opcua `AuthManager`（`effective_user_access_level`、`is_user_executable`）+ NodeManager 内节点级检查；None 通道仅发现改为应用层/端点配置策略 |
| `comm-opcua/src/lds.rs`、`mdns.rs`、`server/lds_server.rs` | 发现客户端用 async-opcua `find_servers`/`find_servers_on_network`；mDNS 保留 `mdns-sd` 应用层实现；LDS Server 评估是否按 async-opcua server 实现或降级/保留独立协议实现（需在 02/04 结论） |
| `comm-opcua/src/server/history.rs` | async-opcua `NodeManager::history_read_*`/`history_update` + 自有历史存储（内存/SQLite/聚合）；去除 `UA_HistoryDatabase` FFI |
| `comm-opcua/src/server/events.rs`、`methods.rs`、`browse_acl.rs` | 事件 → async-opcua `Event`/事件通知器；方法 → `NodeManager::call`；Browse ACL → NodeManager `browse` 过滤或 `AuthManager` 结合应用层过滤 |
| `comm-opcua/src/common/conversion.rs`、`node_mapping.rs`、`data_source.rs` | 重写为 async-opcua `Variant`/`DataValue`/`NodeId`/`ExpandedNodeId`/`QualifiedName` 映射层；显式区分 Value/SourceTimestamp/ServerTimestamp/StatusCode/DataType/空值 |
| `comm-tui` 与两个 TUI app | 业务层接口切换：禁止 TUI 直接持有 `Session`；由 `comm-opcua` 业务 facade 暴露连接状态/订阅/浏览/读写/诊断；清理 `comm-tui` 对 `comm-opcua::client` 具体底层类型的直接依赖 |

### 删除（迁移完成后）

| 对象 | 说明 |
| --- | --- |
| `Cargo.toml` 中 `open62541`、`open62541-sys`、`[patch.crates-io]`、`exclude = ["crates/open62541"]` | 彻底移除 |
| `crates/open62541/` vendored fork | 删除 |
| `comm-opcua` 内所有 `open62541` / `open62541_sys` imports 与 unsafe FFI 封装（`authorization.rs`、`rejected.rs`、`client/history.rs`、`server/history.rs`、`lds.rs`、`server/lds_server.rs`、`server/browse_acl.rs`、`server/service_hook.rs` 等） | 用 async-opcua 等价能力或应用层实现替换 |
| `client/handle.rs` 的 `Deref<Target=AsyncClient>` 协议泄漏 | 只保留业务方法，不暴露底层 `Session` |
| `managed.rs` 的 `LocalSet`/`spawn_local`/无界通道；`server/lifecycle.rs` 的 `thread::scope`/`thread::sleep` 模型 | 改 Tokio 任务 + `CancellationToken` + 有界 channel |
| 依赖 open62541 的测试辅助与断言（`apps/opcua-server/tests/common/mod.rs`、`events.rs`、`history.rs`、`hot_reload.rs`、`lds.rs`、`multi_client.rs` 中的 `use open62541::ua` / `open62541_sys`） | 改 async-opcua 客户端 + 业务断言 |
| CI 中 open62541-sys 专用构建依赖（`cmake`、`libclang-dev`、`clang`、`LIBCLANG_PATH`） | 视 async-opcua 构建期是否仍需 C 工具链（默认纯 Rust）而删除 |
| 过时文档/配置项/环境变量（`docs/open62541-type-api-boundary-audit.md` 等） | 归档或改写为迁移文档 |

## 11. 迁移风险与审计结论

1. **工作量集中在 Server 高级能力**：`server/` 22,845 行中 address_space(5,839)、history(6,267)、hot_update(2,457)、integration_test(3,381) 占大头；async-opcua 的 NodeManager 接口与 open62541 的 `UA_Server` 回调模型差异大，需要重新设计装配层，不能机械翻译。
2. **必须先验证的 async-opcua 关键点**（进入 02 审计与 03 原型）：
   - `SessionEventLoop` 必须被 poll；重连/订阅恢复（`recreate_subscriptions`、`TransferSubscriptions`）在 0.20.1 的实际行为；
   - 自定义 NodeManager 的动态点位读写（`SimpleNodeManager` 的 read/write 回调 vs 直接实现 `NodeManager`）与高频订阅推送（`SubscriptionCache::data_notifier`）的正确用法；
   - 证书校验细节：信任目录格式（DER/PEM）、CRL 支持、None 通道限制、证书时间校验、证书重载/续期；
   - `AuthManager` 的用户/角色权限与节点级 `UserAccessLevel` 裁剪；
   - 多实例共享 PointStore 时服务端节点值同步与实例隔离；
   - LDS Server / mDNS / 服务端统计等 open62541 独占能力的真实限制。
3. **测试迁移规模**：866 个测试，其中大量协议级断言依赖 open62541；必须保留业务语义断言，改写协议调用，不可通过删测试降断言过关。
4. **当前仓库基线干净且编译通过**，可以在独立原型验证后再逐步切换，避免一次性破坏现有可运行实现。