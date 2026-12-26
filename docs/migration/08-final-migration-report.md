# 08 · 最终迁移报告（open62541 → async-opcua 0.20.1 + Tokio）

- 日期：2026-12-23
- 仓库：`/Users/xupeng/Documents/rustWorkspace/opcua-lab`
- 分支/基线：`feat/reliability-hardening` / `bed907728a6e5f00aa6248cb6e1916572805229e`
- 版本策略：`async-opcua = { version = "=0.20.1", features = ["all"] }`，lib 名 `opcua`，Tokio 运行时
- 提交状态：迁移改动已按用户要求分批提交至 `feat/reliability-hardening`（`8272246`、`f6f41dd`、`63708f5`、`d9f522e`、`7fa1357` 以及本轮网络中断故障注入测试提交），未 push；基线中 26 个旧测试与旧实现可在 Git 历史中查看

## 1. 交付结论

已完成从 open62541（vendored FFI 0.12.1 + `open62541-sys`）到 **async-opcua 0.20.1 纯 Rust 协议栈 + Tokio** 的主体迁移：

1. **依赖清理**：workspace 与 `comm-opcua` 移除 `open62541`/`open62541-sys`、`[patch.crates-io]`、`crates/open62541` 目录；源码/锁文件无 `open62541` 引用；只直接依赖统一入口 crate `async-opcua`。
2. **协议适配层**：`comm-opcua` 重新实现为 `client/`（ClientHandle、NodeRef、NamespaceScope、discovery、browse、read、write、attributes、subscription、diagnostics、call、events/structure/scan/write_queue 兼容 facade）、`server/`（lifecycle、基于 `InMemoryNodeManagerImplBuilder` 的 `LabNodeManagerImpl`、LabAuthManager、values、lds stub）、`runtime/`（TaskManager、ConnectionManager、SubscriptionManager）、`security/`（证书/CA/信任/审批/轮换/预检）、`mapping`/`node_mapping`/`error`/`reliability`、`managed`/`lds`/`mdns`。
3. **Client**：端点发现与选择、连接/会话、Namespace 动态解析、Browse、单/批量 Read/Write、方法调用（客户端）、订阅/监控项（有界通道）、心跳探测、重连/会话恢复路径、优雅关闭；`managed.rs` 全量改为 Tokio 任务，不再使用 `LocalSet`/`spawn_local`。
4. **Server**：`ServerBuilder`→`Server::run_with(TcpListener)`；基于自定义 NodeManager 将 `PointStore` 绑定到 AddressSpace（对象层级、Variable、元数据属性节点、诊断节点）；读写校验与只读拒绝；外部 PointStore 变化经 watcher 推送订阅；多实例共享 PointStore；优雅关闭与任务回收。
5. **安全**：None / Basic256Sha256 等策略映射、PKI 临时目录、双向 trust_list、用户名密码 + 多用户角色 AuthManager、证书生成/CA/CSR/审批/轮换/预检工具保留并修复了 async-opcua RSA 签名缓冲区问题；安全端点与 viewer/writer 多角色节点级写权限端到端测试通过。
6. **TUI/Apps**：`comm-tui`、`opcua-client`、`opcua-server`、`opcua-client-tui`、`opcua-server-tui` 全部编译通过；`comm-tui` 109 项单测、`opcua-client-tui` 21 项、`opcua-server-tui` 12 项通过；TUI 通过兼容 facade 使用业务 API，不直接持有 async-opcua Session。
7. **验证**：`cargo check --workspace --offline`、`cargo test --workspace --offline`（**501 passed / 0 failed / 2 ignored**）、`cargo clippy --workspace --offline --all-targets -- -D warnings`（0 warning）、`cargo fmt --all -- --check` 通过；`x86_64-pc-windows-gnu` 全目标交叉检查通过；原型 23/23，且迁移后的 `comm-opcua` 通过 `examples/interop_{server,client}.rs` 与 Python asyncua 3.0.1 双向互操作（读/写/只读拒绝/订阅）；`reconnect_recovery.rs` 验证同端口重启后 ManagedConnection 断线检测、重连与订阅恢复；`network_recovery.rs` 通过可控 TCP 代理切断连接并短时拒连，验证网络中断检测、重连、会话重激活与订阅推送恢复；`multi_client_concurrent.rs` 验证 4 客户端并发会话/读写/共享订阅推送；`security_username.rs` 覆盖多角色读/写/监控项权限与安全端点匿名会话开关。
8. **性能冒烟**：`examples/perf_smoke.rs`（1000 点位、本机两次采样）：debug 构建 Server 启动 195–522ms，顺序写 3.6k–4.3k ops/s，顺序读 4.9k–5.2k ops/s，批量写 140k–153k points/s，批量读 187k–192k points/s；release 构建 Server 启动 43–75ms，顺序写 4.95k–5.20k ops/s，顺序读 11.4k–11.6k ops/s，批量写 882k–898k points/s，批量读 1.18M–1.19M points/s。仅作迁移回归观察，不是完整基准（无多配置、长稳或与 open62541 对比）。

## 2. 交付文档索引

| 文档 | 内容 |
| --- | --- |
| `00-async-opcua-crate-architecture.md` | 官方仓库、0.20.1 crate 列表/职责/依赖图、直接依赖策略、公开 API 边界、需自实现能力 |
| `01-current-architecture-audit.md` | 基线 open62541 架构、FFI/unsafe/模块/测试盘点（迁移前） |
| `02-async-opcua-capability-audit.md` | 0.20.1 能力逐项状态与迁移方案 |
| `03-prototype-validation.md` | 最小原型、23 项自测、Python asyncua 双向互操作 |
| `04-security-migration.md` | 安全支持矩阵、PKI/Auth 链路、验证记录、CRL/CA 链限制 |
| `05-new-architecture.md` | 迁移后分层、运行时/Client/Server/发现/多实例/通道有界化 |
| `06-api-mapping.md` | open62541 → async-opcua → 项目 facade 的 API/类型映射 |
| `07-test-report.md` | 验证命令、测试计数、旧测试处置、警告与未执行项 |
| `08-final-migration-report.md` | 本报告 |

## 3. 关键设计变更

- **统一入口依赖**：只声明 `async-opcua`，使用 `opcua::{client,server,types,crypto,nodes}` 重导出，不直接依赖子 crate。
- **NodeManager 桥接取代 DataSource**：`ServerShared` + `LabNodeManagerImpl` 将 PointStore、绑定表、诊断节点、权限/写校验接入 async-opcua AddressSpace；外部 store 更新通过 `PointStore::subscribe` 广播 + `ServerHandle::subscriptions().notify_data_change` 推送给监控项。
- **动态命名空间索引**：实测主命名空间索引为 2（ns=1 被服务端内部/类型树占用），服务端实例持有 `namespaces` 映射，客户端通过 NamespaceArray/`NamespaceScope` 动态解析，测试不硬编码 ns=1。
- **命名空间一致性**：`sync_points_to_store` 幂等注册点位与元数据；多实例共享 PointStore 时命名空间索引一致，外部写入对两个实例可见。
- **有界高频通道**：订阅回调 → 有界 `mpsc::Sender<PointUpdate>`（4096，满时 `try_send` 失败累计 `dropped_notifications`）；`managed.rs` 连接事件通道容量 1024；消除无界高频队列。
- **配置与启动诊断**：async-opcua 0.20.1 不支持内嵌 LDS，仓库 `server-no-security.toml` / `server_common.toml` 的 `lds_server.enabled` 保持关闭；`opcua-server-tui` 启动前预检 `lds_server.enabled=true` 并给出可执行错误，子进程退出时附带最近日志，避免只显示误导性的 `Server process exited`。标准发现改由独立进程 `opcua-lds` 提供（独立配置 `config/lds.toml`，监听 4840）；三套 Server/Client 配置的 `discovery.lds.enabled` 默认开启并指向 `opc.tcp://127.0.0.1:4840`，Server 周期注册、停服注销，Client TUI 按 `l` 可发现，LDS 未启动只打失败日志。
- **独立标准 LDS**：`crates/comm-opcua/src/discovery_server/{mod,framing,registry,service}.rs` 基于 `opcua::core`/`opcua::types` 公开类型手工封装 OPC UA TCP（HEL/ACK/OPN/CLO/MSG，None/匿名），实现 `GetEndpoints` / `FindServers` / `FindServersOnNetwork` / `RegisterServer` / `RegisterServer2` / 会话与基础 `Read`；注册表带 TTL 清理与容量淘汰；`apps/opcua-lds` 提供独立二进制与 `--config/--help`，`Ctrl-C` / `SIGTERM` 优雅关闭。端到端测试 `crates/comm-opcua/tests/lds_discovery.rs` 覆盖 LDS 自身查询/注册/注销与真实 `start_server_instance` 注册到独立 LDS 的完整链路。
- **安全修复**：`validate_key_pair` 改用 async-opcua RSA 签名/验签，签名缓冲区按证书公钥模长分配（修复 2048 位 RSA 配置 512 字节缓冲导致的 panic）；修复 `LabNodeManagerImpl::read_values` 对点位/诊断 Value 直接返回绕过读权限的问题，Value 读取与监控项初始读现经 `effective_user_access_level` 校验，非 Value 属性回落 AddressSpace 标准校验。
- **TUI 兼容层**：补齐 `client/{call,events,structure,scan,write_queue}`、`lds`、`mdns`、`server::LdsServer`、`ClientHandle::probe_server_state` 等 facade，使 TUI/apps 编译并无缝使用新协议栈。

## 4. 明确未实现 / 降级能力（不虚报）

以下能力在 async-opcua 0.20.1 上未实现、仅保留显式报错/占位，或本轮未完成端到端验证：

| 能力 | 当前状态 |
| --- | --- |
| 服务端独立 LDS | **已实现**：独立进程 `opcua-lds`（`config/lds.toml`，标准 DiscoveryServer，None/匿名）；内嵌 `LdsServer::start` 仍返回 Unsupported |
| LDS 查询与注册 | **已实现**：Client 侧 `find_servers_async` / `find_servers_on_network` / `query_lds`；Server 侧 `LdsRegistration` 接入 `start_server_instance` 立即注册 + 周期刷新 + 停服注销 |
| mDNS 浏览/广告 | **已实现（应用层 `mdns-sd`）**：Server 启动注册 `_opcua-tcp._tcp.local.`、`RunningServer` 停服/Drop 注销；Client `browse_mdns` 浏览并逐台 `GetEndpoints`；多播受限时失败只打日志 |
| 事件订阅/事件源发现 | **已实现**：`client/events.rs` 基于 `EventFilter` + `EventCallback`，支持 `discover_event_sources`、`EventSession::start/shutdown`、自定义字段与 `min_severity` 服务端 WhereClause（拒绝时回退客户端过滤）；`server/events.rs` 恢复 `[[events]]` 阈值上升沿触发、`EventNotifier` 与自定义 EventType 节点/字段通知；测试 `crates/comm-opcua/tests/events.rs` 2 用例通过 |
| 结构体字段写入 | **迁移后已补齐**（截至 `3e12b8c`）：`prepare_struct_field_write` 已支持结构字段读-改-写与嵌套字段 JSON 写入；结构类型支持嵌套结构、结构数组、可选字段、整值 JSON 读写、订阅、Raw/Modified/AtTime 历史与 `HistoryUpdate`；仍不支持 `Union`，结构点 processed 聚合返回 `BadHistoryOperationUnsupported`。详见 §4.1 |
| 服务端 Method 节点 / 方法调用服务端 | **已实现**：`server/methods.rs` 以 `MethodBuilder` 注册 Method 及 `InputArguments`/`OutputArguments` 属性节点，`InMemoryNodeManagerImpl::call` 执行固定值/输入参数写 `PointStore`（复用 `write_external` 校验与 limits）、返回输出并通知订阅，`LabAuthManager::is_user_executable` 做角色授权；支持 `type = "structure"` + `struct_type` 的结构体输入/输出参数（含结构点位目标，`InputArguments` DataType 指向配置结构类型节点，服务端按目标结构 codec 编解码并校验）；`MethodCalls`/`MethodRejects`/`ExternalWrites` 计数生效；`crates/comm-opcua/tests/methods.rs` 端到端 + `comm-points` 结构方法配置校验 + `server::auth` 单测通过；方法写入成功后与 Client Write 同一路径推入共享 `WriteBackQueue`（fake DTSP 端到端验证）；不支持多维数组参数、不随配置热更新；方法写入经 `PointStore` 广播，可被 `PointStore` watcher 采集为历史样本 |
| 历史访问（Raw 读写） | **部分实现**：`server/history.rs` 内存环形缓冲按 `[history]`/点位 `history` 配置记录 `PointStore` 变化，支持容量、保留期、采样间隔、数值死区；点位节点设置 `Historizing` 与 `AccessLevel`/`UserAccessLevel` 的 `HistoryRead`/`HistoryWrite` 位（分别联动 `read_roles`/`write_roles`）；`LabNodeManagerImpl::history_read_raw_modified` 支持时间范围、`returnBounds`、`numValuesPerNode` 分页与 continuation point，`TimestampsToReturn` 四模式，历史读取结果设置 DataValue/Raw/Interpolated/Calculated 信息位；`history_update` 支持 `updateData`（Insert/Replace/Update/Remove，逐条操作状态，按点位类型校验并拒绝 NUL/非有限值）与 `deleteRawModified`（闭区间删除，空范围成功；`isDeleteModified=true` 清除修改元信息并保留 raw）；`history_read_at_time` 支持保持值/线性插值/末尾保持/早于首条 `BadNoData` 与 1000 点分页；`readModified` 返回 `HistoryModifiedData`（Insert/Replace/Update + 修改时间/用户名，`deleteRawModified(isDeleteModified=true)` 清除修改元信息并保留 raw）；`history_read_processed` 支持 Interpolative/Average/TimeAverage/Total/Minimum/Maximum/MinimumActualTime/MaximumActualTime/Range/Delta/Count/DurationGood/DurationBad/PercentGood/PercentBad/WorstQuality 固定时间桶聚合，完整应用 `AggregateConfiguration`（treatUncertainAsBad、按持续时间计算 percentDataBad/percentDataGood、TimeAverage 可用保持值与 useSlopedExtrapolation 斜率外推），按可用数值样本聚合，结果 DataValue StatusCode 输出桶质量（Good/Uncertain/Bad），空桶跳过、Count 返回 UInt32、每页 1000 桶并写回 continuation point，估算桶数 >1,000,000 返回 `BadInvalidArgument`；事件历史：`server/event_history.rs` 按事件源分区保存内部阈值事件（容量/保留期复用 `[history]` 配置），`LabNodeManagerImpl::history_read_events` 支持事件 `Time` 闭区间、每页 1000 条与 continuation point、标准字段与自定义字段选择、`whereClause` 的数值比较（Equals/GT/LT/GTE/LTE/Between/InList）、SourceName/Message/自定义文本等值、`Like` 通配符模式（`%`/`_`/转义/字符类）、`IsNull` 空值判断、整数 `BitwiseAnd`/`BitwiseOr`（非零为真）、`Cast`（内置 DataType 1–12 转换并支持 ElementOperand 前向值引用）及 AND/OR/NOT 组合（元素数 >64 或深度 >32 返回 `BadFilterNotAllowed`，不支持操作符返回 `BadHistoryOperationUnsupported`）；`history_update` 处理 `DeleteEventDetails` 按 EventId 逐条删除（`Good`/`BadEventIdUnknown`），历史启用时事件源对象 `EventNotifier` 带 HistoryRead/HistoryWrite 位；客户端 `client/history.rs` 提供 `read_history_raw`/`continue_history_raw`/`read_history_at_time`/`read_history_modified`/`continue_history_modified`/`read_history_processed`/`read_event_history`/`read_event_history_with_filter`/`delete_event_history`/`update_history_data`/`delete_raw_modified_history`/`clear_modified_history`；测试 `crates/comm-opcua/tests/history.rs` 9 用例 + `tests/events.rs` 3 用例 + `server::history` 15 单测 + `server::event_history` 9 单测 + `server::history_sqlite` 1 单测 + `server::auth` 历史权限单测通过。SQLite 持久化：`server/history_sqlite.rs` 在配置 `sqlite_path` 时打开 SQLite（WAL、`busy_timeout=500ms`），写路径经容量 4096 有界队列由后台线程按最多 128 条/事务批量落盘（队列满丢最旧并记录日志，`flush_sqlite()`/Drop 排空队列），启动时按容量/保留期恢复；相对路径按 `points.toml` 所在目录解析（`start_server_instance_in`），`HistoryStore`/`EventHistoryStore` 提供 `from_config_in`；测试 `tests/history.rs` 9 用例（含 `history_sqlite_persists_across_server_restart`、`history_processed_aggregate_configuration_round_trips`）+ `tests/events.rs` 3 用例 + `server::history` 15 单测 + `server::event_history` 9 单测 + `server::history_sqlite` 1 单测；未实现：事件历史 `InView`/`RelatedTo` 事件专用操作符与历史热更新；`HistoryServerCapabilities` 节点未置 true（上游无公开写入入口） |
| 事件历史 / 热更新 / 热重载 NodeManager / 服务端证书热轮换 | 事件历史已恢复（内存 + SQLite、分页/删除、过滤操作符含 Like/IsNull/位运算/Cast/OfType；仍缺 `InView`/`RelatedTo`）；历史配置热更新通过 `RunningServer::reload_history` 应用 `[history]` 段与点位历史字段、合并内存窗口并更新 `Historizing`/`AccessLevel`/`UserAccessLevel`/事件源 `EventNotifier` 与权限策略，`run_server_with_source` 每秒轮询 `points.toml` 对历史字段、点位/数据源陈旧阈值与纯 DTSP 映射自动应用；**完整 `points.toml` 节点结构热重载 NodeManager 与入口配置/证书自动重载仍未迁移（T12 已先修正 TUI/文档提示）**，服务端证书热轮换仍无运行时接口；**服务端 Browse/BrowseNext/TranslateBrowsePaths 角色裁剪已恢复**（2026-12-25 T11：`server/browse_acl.rs` 包装 `NodeManager`，按会话 `CURRENT_READ` 过滤引用并使用自定义 continuation point 保持分页，见 §4.1） |
| CRL / OCSP | 不生效（无上游校验注入点） |
| 服务端 CA 链完整校验 | 受限：async-opcua 0.20.1 服务端仅按 PKI 目录规范文件名匹配信任叶子，未注入 ICertificateValidator；客户端 `FileTrustValidator` 有链校验 |
| TransferSubscriptions | 项目级显式入口 `client::transfer_subscriptions`/`TransferResult` 已移除（async-opcua 在新 Session 侧无公开 API 挂载旧订阅回调，保留占位会误判可用）；managed 连接断线恢复走外层重建会话/重新发现/重建订阅；async-opcua 内部会话重激活按上游机制调用 TransferSubscriptions/重建 |
| 写入队列持久化 | 已支持条目/队列 JSON 与 Client TUI 按连接原子落盘、启动恢复 |
| 旧 26 个集成测试 | 因直接依赖 open62541 FFI/内部布局已移除（基线 Git 历史保留）；新 e2e 覆盖读写/订阅/元数据/诊断/多实例/安全/多角色读写订阅授权/匿名安全端点/多客户端并发/基础重连恢复/短时网络中断拒连故障注入与 debug+release 轻量性能冒烟，但 channel renewal/高丢包/长时网络分区等复杂故障注入与压力/soak/正式基准/CTT 未覆盖 |
| 跨平台 | macOS 实测；迁移时 `x86_64-pc-windows-gnu` 交叉 `cargo check --all-targets` 通过（未在 Windows 真机/MSVC 运行测试）；最新 async-opcua 状态下的 Windows MSVC CI、Linux glibc 2.35 发布包 job 与 Windows 24h Soak 未在托管/目标环境实跑 |
| 正式性能基准/长时间稳定性/CTT | 未执行（仅 `perf_smoke` debug + release 单机短时冒烟，无多配置/与 open62541 对比基准、无 soak/CTT） |
| 第三方互操作 | 已通过双向验证：`examples/interop_server.rs`（Python asyncua 客户端读写/只读拒绝/订阅）与 `examples/interop_client.rs`（连接 Python asyncua 服务端读写/订阅） |
| 匿名安全端点端到端 | 已覆盖：默认 `allow_none_sessions=false` 拒绝匿名；显式开启后匿名会话可建立，但匿名令牌有效权限为空，读/写/创建监控项均 `BadUserAccessDenied` |


## 4.1 迁移后能力增量与现状同步（截至 2026-12-25，T16 工作区改动，已提交基线 `84b1871`）

本节补充 2026-12-23 迁移报告落盘后继续完成的能力与当前真实边界；与 §4 表格冲突时以本节为准。

- **类型与历史**：补齐配置内结构字段嵌套结构、结构数组、可选字段（`StructureWithOptionalFields` + `Variant::Empty` 掩码）、整值/嵌套字段 JSON 读写、字段级读-改-写、MQTT 桥接、写队列与 TUI 链路；结构点支持 Raw/Modified/AtTime 历史、`HistoryUpdate` 与 SQLite 持久化；仍缺 `Union`、结构点 processed 聚合（返回 `BadHistoryOperationUnsupported`）、类型成员嵌套对象/方法成员与可选成员。
- **其他已落地能力**：客户端绝对死区与基于 `EURange` 的百分比死区、`SubscriptionSession::modify_intervals`、`modify_deadband`/`modify_item_deadband`（运行期改/清过滤器、逐项状态校验与失败回滚）、`AnnotationCount` 等全部 37 个标准聚合、`EUInformation`/`EURange` 分离与 `WriteLimits`、`IoType` 模型、独立标准 LDS 进程 `opcua-lds`、事件历史、SQLite 历史持久化、Client TUI 订阅管理视图、Server TUI F1/F2/F3 布局。
- **仍未迁回/受限**：`points.toml` 非历史配置（对象/点位/类型/Methods/Events/Views）的运行期增量热更新（T12 已先完成 UI/文档提示一致性修正）、入口配置/证书自动热重载（T13）；服务端证书运行时热轮换、CRL/OCSP 与服务端 CA 链完整校验（async-opcua 0.20.1 限制）；事件历史 `InView`/`RelatedTo` 与 `HistoryServerCapabilities` 标志（T14 已核对 0.20.1 公开 API，保持明确 `BadHistoryOperationUnsupported` 与文档限制，`events.rs` 回归锁定）；Methods 多维数组/长任务参数（结构体输入/输出已补齐）；async-opcua 0.20.1 `ModifyMonitoredItems` 不刷新 EURange（非 Percent 创建后运行期切 Percent 会 `BadDeadbandFilterInvalid` 并回滚，需初始以 Percent 创建或重建订阅）。
- **服务端 Browse ACL（T11，2026-12-25）**：`crates/comm-opcua/src/server/browse_acl.rs` 以公开 `NodeManagerBuilder`/`NodeManager` 扩展点包装 `InMemoryNodeManager<LabNodeManagerImpl>`：`browse` 对源节点与每条引用目标调用 `effective_user_access_level(CURRENT_READ)`，源节点受限返回 `BadUserAccessDenied`，引用目标受限被过滤；过滤后的引用进入自定义 continuation point，`BrowseNext` 每页 1 条也不会返回受限节点；`TranslateBrowsePathsToNodeIds` 同步逐跳过滤（受限目标返回 `BadNoMatch`）。生命周期从包装层取出 `LabNodeManager` 供地址空间填充与热更新。新增 `server::browse_acl::tests` 2 个安全端点测试覆盖 viewer/operator/writer/admin、每页 1 条 BrowseNext、直接 Browse/Read Value/BrowseName 拒绝、TranslateBrowsePaths 与无角色限制场景。
- **DTSP 对接收敛**：T10.1 已在 `comm-points` 落地映射契约、T10.2 在 `comm-simulation` 落地值源/写回/生命周期运行时、T10.3 完成 `apps/opcua-server --source dtsp` 与 Server TUI 透传、`WriteBackQueue` 写回链路、纯 DTSP 映射热更新与 fake 端到端测试，旧 `comm-dtsp-source` 已删除；仅 T10.4 真实 DTSP 环境手工验收待外部环境，详见 `docs/DTSP对接收敛目标.md`。
- **T12 配置热更新与 UI/文档一致性（2026-12-25，选项②）**：当前自动热更新覆盖 `points.toml` 的 `[history]` 段、点位 `history`/`sample_interval_ms`/`deadband`、点位/数据源 `stale_after_ms`（T19 扩展）与纯 DTSP 映射（`dtsp.id`/映射增删），解析/校验失败保留旧配置；完整对象/点位/View/类型增量热更新仍未实现。TUI View/非历史字段/安全页写回提示已改为需重启 Server 生效，历史字段提示约 1 秒自动热更新；`run_server_with_source` 轮询状态机拆为 `PointsFileWatcher`/`PointsWatchOutcome` 并新增解析失败保留旧配置与分类测试。
- **T13 安全材料边界（2026-12-25）**：服务端信任提升（`--trust` / TUI 安全页）始终写入客户端叶子证书，找到签发 CA 时额外写入 CA；`PkiLayout` 跳过已信任的 rejected 项，避免重启后仍被 rejected 优先拒绝；证书轮换脚本与安全页明确需重启 Server，无运行时热轮换；CRL/OCSP 不生效与服务端 CA 链限制已写入验收矩阵；`apps/opcua-server/tests/security_rotation.rs` 覆盖信任提升 → `--check-security` → 安全连接 → 轮换 → 备份恢复 → 预检与重连。
- **T19 服务端逐点陈旧降级与阈值热更新（2026-12-25，待审核/提交）**：新增 `crates/comm-opcua/src/server/freshness.rs` 与 `comm-core::PointState::reported_quality_at`，在 `LabNodeManagerImpl::read_values`、监控项初始值、写入/方法通知、`point_store_watcher` 接入逐点/数据源/全局 `FreshnessPolicy`（仅 `Good → Uncertain`，保留值与 SourceTimestamp），新增 100ms `stale_sweeper` 仅在质量转换时推送订阅通知；`PointsFileWatcher` 解析 + 校验并扩展 `HotReloadPlan { history, freshness, dtsp_mapping }`，`RunningServer::reload_freshness` 原地刷新策略、保留会话/订阅/值，非法阈值整份拒绝；`docs/时间语义与陈旧判定.md` 与 `docs/DTSP数据源适配器.md` 已同步。测试新增 `comm-opcua/tests/stale_threshold.rs` 3 用例、`apps/opcua-server/tests/stale_threshold.rs` 进程级热更新/非法阈值用例、`dtsp.rs` 时钟偏移/跨发布间隔用例及 freshness/lifecycle 单测。
- **T14 事件历史/历史服务能力核对（2026-12-26，待审核/提交）**：核对 async-opcua 0.20.1 源码确认 `ServerBuilder`/`ServerHandle` 无修改 `ServerInfo.capabilities` 的公开入口，`InView`/`RelatedTo` 当前事件模型无 View 节点与事件关联关系；保留 `BadHistoryOperationUnsupported` 明确报错，`tests/events.rs` 新增 InView/RelatedTo 拒绝回归，结构点 processed 聚合拒绝仍由 `tests/history.rs` 覆盖；文档 `docs/history_趋势.md` 记录限制与上游跟踪点。
- **T15 Methods 结构体参数（2026-12-26，待审核/提交）**：`MethodArgType` 新增 `structure`（`MethodArgConfig.struct_type`），配置校验要求结构类型存在且与目标结构点位 `struct_type` 一致、拒绝非 structure 参数携带 `struct_type`、结构目标不支持固定 `value`；服务端 `InputArguments`/`OutputArguments` 使用实际结构 DataType NodeId，按目标结构 codec 解码输入、编码输出并拒绝非 `ExtensionObject`/空对象/非有限值；客户端 TUI 文本解析对结构体参数给出明确不支持提示；新增 `tests/methods.rs::methods_support_structure_input_output_and_reject_invalid` 与 `comm-points` 结构方法校验单测；剩余多维数组、长任务/异步回调与状态点位未实现。
- **T16 订阅运行期动态调整与 TransferSubscriptions 收口（2026-12-25，待审核/提交）**：`SubscriptionSession` 新增 `modify_deadband` / `modify_item_deadband`，支持运行期设置或清除 DataChangeFilter，复用数值标量+`EURange` 解析（非数值/无有效量程回退无过滤器），非法值发请求前拒绝；`modify_monitored_items_transactional` 逐项校验 `ModifyMonitoredItems` 结果数量与 StatusCode，任一 Bad 或请求失败时按旧参数批量回滚服务端，`modify_intervals` 在监控项失败时同时回滚发布间隔；本地 runtime/options/快照仅成功后更新，快照反映动态修改后的发布/采样间隔。移除 `client::transfer_subscriptions`/`TransferResult` 占位与导出（async-opcua 0.20.1 新 Session 无法挂载旧订阅回调，managed 断线恢复仍重建连接/订阅）。文档记录上游限制：`ModifyMonitoredItems` 不刷新 EURange，非 Percent 创建后切 Percent 会 `BadDeadbandFilterInvalid` 并触发回滚。测试新增 `subscription_adjust.rs` 2 个端到端用例与 `subscription.rs` 3 个单测（含真实服务端部分失败回滚）。
- **T17 本地性能基线、故障与事件突发（2026-12-25，分两次提交/待提交）**：恢复 `apps/opcua-server/tests/performance.rs` 到 async-opcua 并采集 1k/10k 点位 + 5 客户端基线（`docs/T17-迁移后性能基线/`、`docs/T17-迁移后性能指标与基线.md`，两场景 0 错误；10k Browse 30.7s 退化已记录）；修复大订阅三处阻塞（客户端 `CreateMonitoredItems` 1000 项/请求分片、服务端解除单订阅 1000 监控项上限、单次 Publish 最多 1000 条通知），新增 7000 点位大订阅回归 `subscription_large.rs`；移除 bench workflow 失效 `--test stress` 步骤。本地故障/事件突发（`docs/T17-迁移后故障与稳定性验证.md`）：服务端 `max_monitored_item_queue_size` 从 async-opcua 默认 10 放宽到 1000（事件突发 1000 条从仅收到 40 条恢复为全部送达）、6s 长分区 + 2 轮 500ms 断链抖动恢复、慢消费者隔离（`slow_consumer.rs`）；持续事件洪泛 `event_flood_1000_per_second_keeps_delivery_and_server_responsive` 默认 5s 5000/5000（3 轮）、`EVENT_FLOOD_SECS=30` 30000/30000 且探测读取 0 错误/最大延迟 21.20ms；正式 1h 事件洪泛与事件历史 SQLite 磁盘吞吐修复并验证（共享 `Arc<HistorySqlite>` 单写线程、`HistoryCounts` 行数缓存、按 `excess` 裁剪替代 OFFSET 全量扫描；有效 3652.79s 内 3.6M/3.6M 事件、probe 34,891 次 0 错误、事件 100k/样本 7.2M、integrity ok、队列满 0、持久化 991.7 events/s、DB 853 MiB；`docs/T17-迁移后1小时事件洪泛基线.md`，宿主机休眠缺口 11 段已如实记录）。同轮修复 Server TUI 会话数诊断：ServerBuilder 启用 `diagnostics_enabled(true)`，`server_session_count` 读取 async-opcua `CurrentSessionCount`（含读取端自身，TUI 展示扣除自身连接），新增 `crates/comm-opcua/tests/server_diagnostics.rs` 覆盖 0/1/2/1/0 会话变化。
- **验证基线**：`cargo fmt --all -- --check`、`cargo clippy --workspace --all-targets --offline -- -D warnings` 通过；`PATH=/opt/homebrew/bin:$PATH cargo test --workspace --offline` 为 **704 passed / 0 failed / 7 ignored**（2026-12-26 本机，含 T14/T15 增量、Methods 写回队列接入、多订阅端事件洪泛与 SQLite 历史强杀恢复回归，日志 `/tmp/opcua_t17_sqlite_recovery_workspace.log`；此前会话计数基线 698 passed）。恢复 `apps/opcua-server/tests/stress.rs`（1k 默认、10k ignored、`soak_read_write` ignored）并抽取公共夹具 `tests/common/mod.rs`，1k 全链路 4.25s、10k 全链路 45.37s、30s Soak 冒烟 30 轮通过；恢复 `soak_24h.rs` 并完成 macOS 55s 冒烟（三类故障各 1 次，测试 62.22s）；正式 1h Soak 与 CPU/RSS 资源曲线已完成（`docs/T17-迁移后1小时Soak基线.md`：3603.36s、3540 轮、0 错误，CPU 平均 6.58%/峰值 13.93%，RSS 20 分钟后均值 29,572 KB 无持续增长）；Windows 24h（只在 Windows 执行）仍未完成。此前故障增量首次全量出现一次既有 `stale_notification_respects_long_publish_interval_and_is_not_repeated` 5s 超时，单独与重复 3 轮通过、复跑与后续两轮全量均无超时。迁移前 852/501 等测试数、长时 Soak 证据属于旧协议栈基线，不能替代迁移后正式验证。

---

## 5. 构建/运行注意

- 纯 Rust 依赖，不再需要 CMake/mbedTLS/open62541 原生构建。
- `cargo clippy --workspace --offline --all-targets -- -D warnings` 已通过（0 warning）；CI workflow 注释已更新，仍保留原系统工具步骤，未在 GitHub Actions 实跑。
- 配置文件与 CLI 入口保持兼容；迁移及后续能力迭代未改动私有本地配置（`config/server*.toml` 等按约定不入库）。
- 改动已按用户要求按轮次提交到 `feat/reliability-hardening`（未 push）；提交前已通过上述验证。
