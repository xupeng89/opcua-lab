# 05 · 迁移后新架构

- 日期：2026-12-23
- 状态：主架构完成并通过 `cargo check --workspace --offline` 与 `cargo test --workspace --offline`

## 1. 分层与依赖边界

```text
apps/opcua-server / opcua-client / opcua-client-tui / opcua-server-tui
        │  只使用 comm-opcua / comm-tui 的业务 facade（不直接操作 async-opcua Session）
        ▼
crates/comm-opcua
  ├── client/{handle,connection,discovery,browse,read,write,attributes,subscription,
  │           diagnostics,call,events,structure,scan,write_queue,namespace,node_ref}
  ├── server/{lifecycle,node_manager,auth,values,lds_server}
  ├── runtime/{task_manager,connection_manager,subscription_manager}
  ├── security/{certificate,ca,approve,rotate,trust,precheck,initialize,import}
  ├── mapping / node_mapping / error / reliability
  ├── lds / mdns / managed
  └── 依赖 async-opcua 0.20.1（仅此一个协议库入口）+ Tokio
        ▼
crates/comm-core   ← 协议无关模型（PointStore、PointValue、DataSource 等）
crates/comm-points ← 统一工业点位模型（PointConfig、AccessLevel、DataType、IoType 等）
```

- `comm-core`、`comm-points`、`comm-mqtt`、`comm-modbus` **不依赖 async-opcua**（`cargo tree`/`grep` 确认源码仅使用协议无关抽象；`comm-mqtt`、`comm-modbus` 仅依赖 comm-core/comm-points/各自协议库）。
- `comm-tui` 及 apps 不出现 `opcua::session` 等上游会话对象的持有；它们通过 `ClientHandle`、`NodeRef`、`SubscriptionSession`、`EventSession`、`WriteQueue` 等业务类型交互。
- `comm-opcua` 内部对 async-opcua 的依赖集中在 `client/`、`server/`、`security.rs`、`lds.rs`、`mapping.rs`、`managed.rs`。

## 2. 异步运行时与生命周期

### 2.1 `runtime/task_manager.rs`

- `TaskManager`：按名字登记 Tokio 任务（`JoinHandle` + 取消令牌/状态），提供 `shutdown_all(timeout)` 统一等待，收集 `TaskOutcome` / `TaskShutdownReport { completed, cancelled, failed, timed_out }`。
- 所有长期任务（Client EventLoop、Server `run_with`、PointStore watcher、ManagedConnection 等）都有明确取消/join 路径，避免 detached task。

### 2.2 `runtime/connection_manager.rs`

- `ConnectionManager`：连接状态机（Disconnected/Connecting/Connected/Reconnecting/Closing/Failed 等状态转换由 `is_allowed_transition` 约束），记录最近错误与重连守卫 `ReconnectGuard`。
- `BackoffPolicy`：指数退避，初始/上限可配（默认 1s → 30s）。
- `ClientHandle` 持有 `ConnectionManager`，通过 `subscribe_events()` 广播 `CommunicationEvent`；`probe_server_state()` 读取 `ns=0;i=2259`（ServerStatus/State）做心跳探测。

### 2.3 `runtime/subscription_manager.rs`

- `SubscriptionManager` 维护 `SubscriptionId ↔ MonitoredItemKey ↔ PointId` 注册与事件队列；供客户端订阅/诊断和测试使用。
- 实际客户端订阅由 `client/subscription.rs::SubscriptionSession` 管理：创建 async-opcua `Subscription` + `MonitoredItem`，回调 `OnSubscriptionNotification` 将 `DataValue` 映射为 `PointUpdate`，经 **有界 `mpsc::Sender<PointUpdate>`（推荐容量 4096，`POINT_UPDATE_CHANNEL_CAPACITY`）** `try_send` 投递；满时累计 `dropped_notifications`（可通过诊断快照观察），关闭时忽略。不再使用无界高频队列。
- `managed.rs` 的连接事件通道也改为有界 `mpsc::Sender<ConnectionEvent>`（容量 1024），满时丢弃并记录 warn；内部 PointUpdate 聚集通道容量 1024。

### 2.4 Client 循环（`managed.rs`）

- 每个 `ManagedConnection` 一个 Tokio 任务，不再依赖 `LocalSet`/`spawn_local`。
- 循环：`connect_with_discovery` → 解析 NamespaceArray（按 URI 动态解析索引，不硬编码 ns）→ Browse 根对象 → `SubscriptionSession::start` 订阅点位 → 心跳 `probe_server_state` → 失败按 `ReliabilitySettings` 退避重连 → `wait_for_reconnection` 等待 session 恢复/重建 → 订阅与点位重新同步；断线时对已订阅点位补发 `Bad` 质量。
- 输出 `ConnectionEvent::{Connected, Disconnected, Recovering, PointUpdate, Sessions}`，上层 TUI/CLI 消费。
- CLI `apps/opcua-client` 与 TUI 仍可用 `LocalSet` 包装入口，但核心连接逻辑全部是 Send 的 Tokio 任务。

## 3. Server 架构

- `server/lifecycle.rs`
  - `start_server_instance(opcua, points, point_store, cancel) -> RunningServer`：构建 `ServerShared` + `LabNodeManagerBuilder` + `ServerBuilder`（应用名/URI、证书/PKI、认证器、discovery_urls、token、NodeManager），创建安全/非安全 Endpoint，`build()` 后在 `run_with(listener)` 前装配地址空间，绑定 `TcpListener`，`TaskManager` 启动 `server_run` 与 `point_store_watcher`。
  - `RunningServer`：持有 endpoint、`ServerHandle`、取消令牌、`TaskManager`、`ServerShared`；`shutdown()` 取消并等待任务退出；`Drop` 兜底取消。
  - `run_server_with_source`：同步入口，保留配置加载/数据源运行方式；创建共享 `PointStore`，同步点位，启动全部 Server 实例与数据源，监听信号触发优雅关闭。
- `server/node_manager.rs`
  - `LabNodeManagerImpl` 基于 async-opcua `InMemoryNodeManagerImplBuilder`，实现 `read_values`、`create_value_monitored_items`、`write`。
  - `ServerShared`：实例级 `PointStore`、`bindings: NodeId → PointBinding`、`node_by_point`、`namespaces: URI → index`、`diagnostics: NodeId → DiagnosticKind`、`counters`、`started_at`。
  - 读：优先查 PointStore（`mapping::point_data_value`，保留质量/时间戳），其次诊断节点（Int64），否则走地址空间默认 read。
  - 写：`AddressSpace::validate_node_write` → AttributeId::Value 绑定检查 → 类型校验 → `PointStore::write_external` → 成功时 `context.subscriptions.notify_data_change` 并向所有监控项推送；只读/类型不符/角色权限不足返回 Bad 并计数。
- `server/auth.rs`：`LabAuthManager` 实现 `AuthManager`，按用户/角色/点位 `read_roles`/`write_roles` 计算有效访问级别。
- `server/values.rs`：点位初始值解析、数组维度、结构值迁移辅助、DataType 节点映射；`mapping.rs` 负责 Variant/DataValue/NodeId（Numeric/String/Guid/ByteString）转换。
- `populate_address_space`：
  - Objects 下创建对象层级（Organizes 引用）；
  - 每个点位创建 Variable 节点（`VariableBuilder`，初始值、DataType、ValueRank、AccessLevel、ComponentOf），绑定到 PointStore；
  - 元数据属性节点 `<id>.__meta.Description/EngineeringUnits/PointKind/IoType/StaleAfterMs`（HasProperty/PropertyType）；
  - 诊断对象 `server_diagnostics` 与固定 Int64 诊断节点（session_count、uptime_seconds、point_count、simulation_updates、external_writes、write_rejects、method_calls、method_rejects、event_triggers）。
- 多实例：多个 `start_server_instance` 可共享同一个 `PointStore`（测试 `multi_instance_shared_store.rs` 验证：A 写入 → store 更新 → B 读新值且 B 订阅收到推送；外部 store 更新也会通过各自 watcher 推送）。

## 4. 发现、LDS、mDNS

- `client/discovery.rs`：基于 async-opcua `Client` 做 `GetEndpoints`，按策略/模式/证书选择端点。
- `lds.rs`：`find_servers_async`/同步 `find_servers`、`find_servers_on_network`、`query_lds`（FindServers + 逐台 GetEndpoints）；`register_server` 构造完整 `RegisteredServer`（含 discoveryUrls / is_online / serverType），`LdsRegistration::start` 立即注册并按 `register_interval_secs` 周期刷新，`RunningServer::shutdown` 取消任务后发送 `is_online=false` 注销；`register_servers` 按 `discovery.lds.enabled` 生成注册任务并自动把通配 endpoint 换成本机地址。
- `discovery_server/` + `apps/opcua-lds`：独立标准 DiscoveryServer 进程（配置 `config/lds.toml`）：手工封装 OPC UA TCP HEL/ACK/OPN/CLO/MSG，复用 `opcua::core`/`opcua::types` 公开消息类型；支持 `GetEndpoints`、`FindServers`、`FindServersOnNetwork`、`RegisterServer`、`RegisterServer2`、`CreateSession`/`ActivateSession`/`CloseSession` 与基础 `Read`；注册表带 TTL 清理与容量淘汰；仅 None/匿名通道。
- `server/lds_server.rs`：仍明确返回 Unsupported 错误（async-opcua 0.20.1 无内嵌 LDS）；旧 `lds_server.enabled=true` 会被启动预检拒绝，标准 LDS 使用独立进程 `opcua-lds`。
- `mdns.rs`：async-opcua 0.20.1 无 mDNS，基于 `mdns-sd` 恢复完整实现（Server `MdnsRegistration` 在 `start_server_instance` 成功后注册、句柄挂 `RunningServer` 并在停服/Drop 注销；Client `browse_mdns` 浏览并逐台 `GetEndpoints`）；注册失败只打日志不影响启动。
- `client/scan.rs`：保留局域网 CIDR 扫描 + GetEndpoints（纯业务逻辑，不依赖协议 FFI）。

## 5. 未实现能力与边界（如实记录）

- 事件：`client/events.rs` 已基于 async-opcua 通用订阅 API 实现 `discover_event_sources`、`EventSession::start/shutdown`（`EventFilter` + `EventCallback`、自定义字段、`min_severity` 服务端 WhereClause，拒绝时回退客户端过滤）；`server/events.rs` 用 `SubscriptionCache::notify_events` 恢复 `[[events]]` 阈值上升沿触发、事件源 `EventNotifier` 与自定义 `[[event_types]]` 节点/字段。事件历史已恢复（含 `OfType` 与 SQLite 持久化）；历史配置热更新通过 `RunningServer::reload_history` 提供，完整 `points.toml` 节点结构热重载尚未迁移。
- 结构体字段写入：`client/structure.rs::prepare_struct_field_write` 明确返回 Unsupported（结构 schema 编解码未迁移）。
- 方法调用：客户端 `client/call.rs` 已迁移（读 InputArguments、解析文本参数、`Session::call_one` 超时/错误分类，补充 `UInt32` 文本参数解析）；服务端 `server/methods.rs` 已用 `MethodBuilder` 注册 Method 节点与 `InputArguments`/`OutputArguments` 属性节点，`LabNodeManagerImpl::call` 执行固定值/输入参数写 `PointStore` 并通知订阅，`LabAuthManager::is_user_executable` 做角色校验，`MethodCalls`/`MethodRejects` 诊断计数已生效；端到端测试 `crates/comm-opcua/tests/methods.rs`。
- 历史访问（Raw 读写）：`server/history.rs` 已恢复内存历史记录（容量/保留期/采样间隔/死区）、`history_read_raw_modified` 读取（时间范围、`returnBounds`、continuation point、时间戳模式、DataValue Raw 历史信息位）、`history_read_at_time`（保持值/线性插值/`BadNoData`/分页、Raw/Interpolated 信息位）、`readModified`（`HistoryModifiedData` + 修改元信息，`isDeleteModified` 清除元信息）、`history_read_processed`（Interpolative/Average/TimeAverage/Total/Minimum/Maximum/MinimumActualTime/MaximumActualTime/Range/Delta/Count/DurationGood/DurationBad/PercentGood/PercentBad/WorstQuality 固定桶聚合，应用 `AggregateConfiguration` 质量百分比/Uncertain/斜率外推并输出聚合质量与 Calculated 信息位，每页 1000 桶）、`history_read_events`（事件源分区容量/保留期、分页、数值比较/SourceName/Message 等值/Like 通配符/IsNull/整数位运算/Cast(ElementOperand 值引用)/OfType(NodeId 字面量与配置 EventType 继承链)/AND-OR-NOT 过滤）与 `history_update`（`updateData` Insert/Replace/Update/Remove、`deleteRawModified` 闭区间删除、`deleteEvent` 按 EventId 删除），点位 `Historizing` 与 `HistoryRead`/`HistoryWrite` 权限位、事件源 `EventNotifier` 的 HistoryRead/HistoryWrite 位、客户端 `client/history.rs` 已接入，`server/history_sqlite.rs` 提供 `sqlite_path` 持久化（容量 4096 有界队列 + 后台线程最多 128 条/事务批量落盘（WAL）、队列满丢最旧并记录、`flush_sqlite()`/Drop 排空队列、启动恢复、容量/保留期裁剪，样本与事件共用配置）；测试 `crates/comm-opcua/tests/history.rs`、`tests/events.rs`；事件历史 `InView`/`RelatedTo` 事件专用操作符仍未实现。
- 完整 `points.toml` 热更新/热替换 NodeManager、CRL/OCSP、服务端证书热轮换：未实现，文档与代码均已明确限制；`RunningServer::reload_history` 热更新 `[history]` 段与点位历史字段并同步节点历史属性，`run_server_with_source` 每秒轮询 `points.toml`，仅在变更局限于历史字段、陈旧阈值（`stale_after_ms`）或纯 DTSP 映射（可组合）时自动应用；不重载节点结构（T12 已先修正 TUI/文档提示，T19 恢复服务端逐点陈旧降级与阈值热更新）。（服务端 LDS 注册已实现，标准 LDS 服务由独立 `opcua-lds` 提供；mDNS 广告/浏览已基于 `mdns-sd` 实现。）
- `server/values.rs` 中结构体相关函数与旧测试保留部分未使用辅助函数（warnings），未暴露给上层；结构与数组基础类型映射已迁移。

## 6. 构建与依赖清理

- `Cargo.toml` workspace 已移除 `open62541`/`open62541-sys`、`[patch.crates-io]` 与 `crates/open62541`；`crates/open62541` 目录与 vendored FFI 代码已删除。
- `comm-opcua/Cargo.toml` 仅保留实际使用的 `async-opcua = "=0.20.1"`（features `all`）及项目依赖；未使用的 `mdns-sd`、`rusqlite` 已移除。
- 源码中 `open62541` 引用清零（`grep -rn open62541 crates apps` 无输出）；`Cargo.lock` 不再包含 `open62541*`。
