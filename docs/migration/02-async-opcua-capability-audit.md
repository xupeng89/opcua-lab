# 02 · async-opcua 0.20.1 能力审计

- 审计日期：2026-12-23
- 目标版本：`async-opcua 0.20.1`（crates.io 当前最新稳定版，2026-08-20 发布）
- 配套子 crate：`async-opcua-client` 0.20.1、`async-opcua-server` 0.20.1、`async-opcua-types` 0.20.1、`async-opcua-crypto` 0.20.1、`async-opcua-nodes` 0.20.1、`async-opcua-core` 0.20.1、`async-opcua-macros` 0.20.1
- Rust 最低版本：1.85（`Cargo.toml` 声明）
- 审计方式：
  1. 下载 crates.io 0.20.1 源码逐项核对 API 实现（非仅文档/规划）；
  2. 阅读上游 `tests/integration/*` 测试用例；
  3. 编写独立原型 `prototypes/async_opcua_probe` 并实际运行（23 项自测 + Python `asyncua 3.0.1` 双向互操作，详见 03）。
- 注意：crate 名为 `async-opcua`，但 lib 名为 **`opcua`**（`src/lib.rs` 通过 `pub use opcua_client as client; pub use opcua_server as server; ...` 重导出）。代码中 `use opcua::client::...`。

## 0. 状态定义

| 状态 | 判定标准 |
| --- | --- |
| 已验证支持 | 已阅读 0.20.1 源码确认 API 真实存在且实现完整；并已在本项目原型/上游集成测试中实际跑通 |
| 部分支持 | 库提供了底层机制/API，但需要应用层实现、或只验证了其中一部分路径（文档中明确说明已验证范围与缺口） |
| 不支持 | 0.20.1 未提供该能力（需应用层自实现、保留独立实现或上游贡献） |
| 尚未验证 | 源码存在但尚未做端到端验证；不得当作已完成能力使用 |

> 这里的状态是**迁移验收状态**，不是单纯的“库有没有这个符号”。

## 1. 能力对照表（必备项）

| 功能 | 当前实现（open62541） | async-opcua 支持情况 | 迁移方案 | 验收方式 |
| --- | --- | --- | --- | --- |
| Client 连接 | `managed.rs` + `LocalSet`/`spawn_local`；`ClientHandle(AsyncClient)` 包装；`connect_with_discovery`；用户名/密码/匿名 | **已验证支持**。`ClientBuilder`（`opcua-client/src/builder.rs`）→ `Client::connect_to_matching_endpoint`（`session/client.rs:171`）返回 `(Arc<Session>, SessionEventLoop<TcpConnector>)`；`SessionEventLoop::{run,spawn,enter}` 必须被 poll；原型中 async-opcua Client 连接本库 Server、Python asyncua Server 均成功 | 新 `comm-opcua::client` 封装 `Client`+`Session`+EventLoop 任务；`ConnectionManager` 管理状态（Disconnected/Connecting/Connected/Reconnecting/Closing/Failed）；禁止把 `Session`/`Client` 暴露给 TUI | 集成测试（连接、超时、断开、重连）+ 原型 03 |
| Server 启动 | `ServerBuilder`（open62541）+ `thread::scope` 线程模型；`ServerRuntime` | **已验证支持**。`ServerBuilder`（`async-opcua-server/src/builder.rs`）：endpoint、证书/私钥、trust、AuthManager、NodeManager、limits、`token(CancellationToken)`；`builder.build() -> (Server, ServerHandle)`；`server.run_with(TcpListener)`；`ServerHandle::cancel()` 停止；原型验证取消后任务退出且端口可重新绑定 | 新 `comm-opcua::server` 用 `ServerBuilder` + 自定义 `NodeManager`；生命周期交给 `TaskManager`（CancellationToken + JoinHandle）；保留多实例结构 | 集成测试（启停、端口释放、优雅关闭）+ 原型 03 |
| Browse | `client/browse.rs` + `comm-tui` 直接调用 `browse_tree_scoped` 等 | **已验证支持**。`Session::browse(nodes_to_browse, max_references_per_node, view)`（`session/services/view.rs:536`）；`Browser` 流式分页（`browser/mod.rs`）；原型验证 Browse Objects/Probe、asyncua Client 浏览 Probe 成功 | 业务层封装 `browse_node`/`browse_tree`，返回 `NodeRef`（含 `ExpandedNodeId`、`NamespaceUri`），内部处理 BrowseNext 与并发 | 集成测试 + 原型 03 |
| Read | `client/read.rs`；`ua::DataValue` | **已验证支持**。`Session::read(&[ReadValueId], TimestampsToReturn, max_age)`（`session/services/attributes.rs:569`）返回 `Vec<DataValue>`；原型验证单点/多点 Read（Double/Int32/Int64）与坏节点 `BadNodeIdUnknown`；asyncua Client 读取 Probe.Value 成功 | 封装单点/批量 Read、属性 Read；`Variant`/`DataValue` → 业务模型映射保留原始类型、时间戳、StatusCode、空值 | 集成测试 + 类型映射矩阵单测 + 原型 03 |
| Write | `client/write.rs` + 服务端 `PointDataSource::write` 校验 | **已验证支持**。`Session::write(&[WriteValue]) -> Vec<StatusCode>`（`session/services/attributes.rs:638`）；服务端 `AddressSpace::validate_node_write` 校验 AccessLevel/UserAccessLevel/DataType（`address_space/utils.rs:184`）；原型验证 Good、`BadNotWritable`、`BadTypeMismatch`、`BadOutOfRange`（应用层）、`BadNodeIdUnknown`，Python asyncua 写入 Probe.Value 成功、写 ReadOnly 返回 `BadNotWritable` | 业务层 Write 前校验 + 服务端 NodeManager 校验 + 返回逐项 StatusCode；绝不把 Bad Status 转成成功；写入成功后通知订阅并写 PointStore/WriteBackQueue | 集成测试 + 故障测试 + 原型 03 |
| Subscription | `client/subscription.rs` `SubscriptionSession`；open62541 `AsyncSubscription` | **已验证支持**。`Session::create_subscription(...)`（`subscriptions/service.rs:1718`）接受 `OnSubscriptionNotification` 回调；`create_monitored_items`（:2000）、`modify_subscription`（:1783）、`modify_monitored_items`（:2067）、`delete_subscription`（:1922）；`SubscriptionCache::data_notifier/notify_data_change`（`subscriptions/mod.rs`）；原型验证客户端值变化通知、服务端周期推送、asyncua Client 订阅 Probe.Counter 收到 2 次更新 | `SubscriptionManager` 维护 `SubscriptionId ↔ MonitoredItemId ↔ PointId` 三层映射；回调通过有界 channel（容量可配）送入业务；支持采样/发布间隔修改、监控项增删 | 集成测试 + 高频/队列溢出故障测试 + 原型 03 |
| Reconnect | `reliability.rs` 状态机 + `run_managed_connection` 外层循环重建 `ClientHandle`，退避 1s→30s；心跳 `ServerStatus.State` | **部分支持**。库内建：`SessionRetryPolicy`（`opcua-client/src/retry.rs:45`，默认重试 10 次、初始 500ms、最大 30s、支持 `infinity`/`never`）；`SessionEventLoopState` 自动重连并重新激活/重建会话；`ClientBuilder::recreate_subscriptions(true)`（默认 true，先 `TransferSubscriptions`，失败再重建）；上游测试 `session_lifecycle.rs`（reconnect_after_connection_loss、secured_session_is_reactivated_after_connection_loss、secured_user_name_session_is_reactivated_after_connection_loss）与 `subscriptions.rs::transfer_subscriptions` 覆盖；**缺口**：本项目尚未做断线/重启故障注入验证，且连接错误语义需由 `SessionPollResult::{ConnectionLost,ReconnectFailed,Reconnected,BeginConnect}` 映射到业务 ConnectionState | `ConnectionManager` 订阅 EventLoop 事件流（`event_loop.enter()` 而非静默 `spawn`，以便拿到 `SessionPollResult`）；配置最大重试/退避；限定同一连接只有单一重连任务；断线期间对上层补发 `Bad` 质量 | 故障测试（Server 中途退出/网络中断/证书变更/订阅恢复）+ 上游测试对照 |
| Security | 自定义证书/信任/ACL/用户名密码 + 多证书组；拒绝默认信任 | **部分支持**。已验证：`SecurityPolicy::Basic256Sha256` + `MessageSecurityMode::SignAndEncrypt`、`None`、应用实例证书（`own/cert.der` + `private/private.pem`）、`CertificateStore` 信任/拒绝目录、显式信任才通过、未信任服务器证书被拒、用户名密码正确通过/错误被拒（`BadIdentityTokenRejected`）、安全端点上拒绝匿名；源码确认支持 `Aes128Sha256RsaOaep`、`Aes256Sha256RsaPss`、Sign/SignAndEncrypt、X.509 用户令牌（`AuthManager`）、自定义 `CertificateValidator`。不支持/需应用层：CRL/OCSP、自动证书续期、None 通道仅发现限制、按节点角色权限（需 `AuthManager` 实现） | 详见 `04-security-migration.md`：证书目录 canonical 文件名、显式 trust 管理、禁止 `trust_client_certs(true)`/`trust_server_certs(true)`/`trust_unknown` 作为生产默认；保留项目证书生成/轮换/审批工具并适配 `CertificateStore::reload()` | 安全测试（证书未信任/过期/错误密码/匿名拒绝/权限裁剪）+ 原型 03 |
| Discovery | `client/discovery.rs` GetEndpoints；`lds.rs`；`mdns.rs`；`server/lds_server.rs`；`discovery_server/`；`apps/opcua-lds` | **部分支持（LDS 已补齐）**。`Client::get_endpoints` / `connect_to_matching_endpoint` 内部调用 GetEndpoints（`session/client.rs:393`）；`find_servers`（:486）、`find_servers_on_network`（:574）、`register_server`（:761）源码存在，原型与端到端测试已验证查询/注册/注销；内嵌 LDS 不可用，但已基于 `opcua::core`/`opcua::types` 公开类型实现独立标准 DiscoveryServer（`opcua-lds`：RegisterServer/RegisterServer2/FindServers/FindServersOnNetwork/GetEndpoints）；**mDNS 由应用层补齐**：async-opcua 0.20.1 无 mDNS 实现，`mdns.rs` 基于 `mdns-sd` 恢复 Server 注册/Client 浏览并接入 `start_server_instance`/`RunningServer` | GetEndpoints/FindServers/RegisterServer 走 async-opcua Client；独立 LDS 进程 `opcua-lds`（`config/lds.toml`）；`LdsRegistration` 接入 `start_server_instance` 与 `RunningServer::shutdown`（周期注册/停服注销）；`MdnsRegistration` 挂在 `RunningServer`，停服/销毁时注销；Client `browse_mdns` 逐台 `discover_endpoints` | 端到端 `crates/comm-opcua/tests/lds_discovery.rs`（3 用例）；`opcua-lds` 实机启动 + `lds_check` 冒烟；mDNS 单元测试 + `mdns_check` 实机浏览 |
| 多实例 | 每连接独立 Server/Runner/Endpoint/证书，共享 PointStore/WriteStats/HistorySlot/WriteBackQueue | **部分支持**。`ServerBuilder` 每次 `build()` 产生独立 `Server` + `ServerHandle` + 独立 `NodeManager` 地址空间；每实例可独立 endpoint、证书、AuthManager；库本身不管共享 PointStore（应用层 `Arc<PointStore>` 注入多个 NodeManager 即可，原型 NodeManager 已验证外部 `Arc` 状态共享模式）。**缺口**：未做多实例并发/故障隔离端到端验证 | 每实例独立 `ServerRuntime` + `CancellationToken`；`PointStore` 由 `Arc` 共享、节点值读写通过 NodeManager 回调访问；实例级配置（Namespace、Endpoint、安全）互不共享 | `multiple_servers_share_point_store` 迁移测试 + 多实例并发关闭故障测试 |

## 2. 扩展能力审计（按用户要求的源码检查项）

| 能力 | async-opcua 0.20.1 结论 | 证据/说明 | 迁移影响 |
| --- | --- | --- | --- |
| ClientBuilder / ClientConfig / SessionBuilder | 已验证支持 | `opcua-client/src/builder.rs`、`config.rs`：endpoint、证书、pki、trust/verify、retry/keepalive/request_timeout/session_timeout、channel_lifetime、limits、recreate_subscriptions、endpoint/user_token | 业务配置 DTO → ClientBuilder 映射层 |
| Session 生命周期 | 已验证支持（需显式驱动 EventLoop） | `Session::wait_for_connection() -> bool`；`SessionEventLoop::{run,spawn,enter}`；`Session::disconnect()`；`close_on_drop()`；`disable_automatic_reconnects()`；`SessionEventLoop::enter()` 产出 `SessionPollResult`（ConnectionLost/ReconnectFailed/Reconnected/BeginConnect/FinishedDisconnect 等） | 必须将 EventLoop 交给 `TaskManager`；禁止 EventLoop 停止后继续使用 `Session`；业务层用状态机包装 |
| SecureChannel 生命周期 | 部分支持 | `channel_lifetime`/`max_secure_channel_token_lifetime_ms` 可配；`session/connection.rs` 内建 SecureChannel 重建；上游 `channel_renewal.rs` 测试覆盖 | 轮换/重连由 EventLoop 处理，业务层无需直接操作 SecureChannel |
| Endpoint 选择 | 已验证支持 | `connect_to_matching_endpoint((url, policy, mode, token_policy))` 自动 GetEndpoints 并匹配；原型验证 None 与 Basic256Sha256 端点选择；`connect_to_endpoint_directly` 支持直连 | Discovery 模块保留自定义选择策略（安全等级/策略排序/证书预检） |
| Read 多节点 / Write 多节点 | 已验证支持（单节点/多点 API 同一接口） | `Session::read(&[ReadValueId])`、`Session::write(&[WriteValue])` 原生批量；原型 `read_multi` 通过 | 批量并发/分片策略由业务层控制 |
| 获取节点属性 / 服务端状态 | 已验证支持 | `ReadValueId.attribute_id` 可读任意属性（BrowseName/DisplayName/DataType/AccessLevel 等），`read_node_value` 支持；原型读取 node 属性未单独断言但同一 Read 路径 | 属性映射与用户权限裁剪需注意服务端返回 `UserAccessLevel` 已按 `AuthManager` 计算 |
| Call（方法） | 已验证支持 | 客户端 `Session::call_one`/`call`（`session/services/method.rs`）已封装为 `client::call_method`；服务端 `InMemoryNodeManagerImpl::call` 可覆写并按 `MethodCall` 设置状态/输出，`MethodBuilder` 创建 Method 与 `InputArguments`/`OutputArguments` 属性节点；已用 `crates/comm-opcua/tests/methods.rs` 端到端验证固定值/输入参数/输出/数组/枚举/拒绝路径与订阅通知 | 业务 Methods 已迁移到 `server/methods.rs`；上游预检（如参数个数多出签名）在进入 `call` 前拒绝，不计入 `MethodRejects`；不支持结构体/多维数组/异步长任务 |
| Events | 已验证支持 | 服务端：`SubscriptionCache::notify_events`（`subscriptions/mod.rs:548`）+ `BaseEventType`/自定义 `EventField` 实现，`InMemoryNodeManager` 默认支持 `EventNotifier` 事件监控项；客户端：`Session::create_subscription` + `EventCallback` + `CreateMonitoredItems(AttributeId::EventNotifier, EventFilter)`，WhereClause `Severity >= min_severity` 已验证服务端过滤。实现见 `server/events.rs`、`client/events.rs`，测试 `crates/comm-opcua/tests/events.rs`（2 用例通过） | 服务端阈值上升沿事件、自定义 EventType 字段、客户端事件源发现/订阅/severity 过滤已接入；事件历史与热更新仍属项目层未实现能力 |
| History | 部分支持（Raw 已验证） | `InMemoryNodeManager` 外层 `validate_history_read_nodes` 校验节点存在、`UserAccessLevel` 含 `HistoryRead` 并分派到 `InMemoryNodeManagerImpl::history_read_raw_modified`；`HistoryNode::{node_id, continuation_point, set_result, set_status, set_next_continuation_point}` 与 `HistoryData` 可用于 raw 分页；`HistoryServerCapabilities` 能力节点读取 `context.info.capabilities.history`，但 0.20.1 `ServerBuilder`/`ServerHandle` 未暴露修改 `ServerInfo.capabilities` 的公开可写入口；无内置历史存储/SQLite；`InMemoryNodeManagerImpl::{history_read_processed, history_read_events}` 已可被外层覆写，`ReadProcessedDetails`/`ReadEventDetails`/`HistoryData`/`HistoryEvent` 与 continuation point 可用；事件历史外层按对象 `EventNotifier` 的 HistoryRead/HistoryWrite 位校验，`DeleteEventDetails` 走 `HistoryUpdate` | 已实现 `HistoryStore`（内存 + 可选 SQLite 持久化）+ raw 读取 + `readAtTime` + `readModified`（`HistoryModifiedData`/`ModificationInfo`，`isDeleteModified` 清除元信息并保留 raw）+ `readProcessed`（Interpolative/Average/TimeAverage/Total/Minimum/Maximum/MinimumActualTime/MaximumActualTime/Range/Delta/Count/DurationGood/DurationBad/PercentGood/PercentBad/WorstQuality 固定桶聚合，完整使用 `AggregateConfiguration` 质量阈值/Uncertain 处理/TimeAverage 斜率外推，结果带质量状态，每页 1000 桶）+ 事件历史（`EventHistoryStore`，按事件源分区容量/保留期、`readEvent` 分页与数值比较/SourceName/Message 等值/Like 通配符/IsNull/整数位运算/Cast(ElementOperand 值引用)/OfType(NodeId 字面量与配置 EventType 继承链)/AND-OR-NOT 过滤、`deleteEvent` 按 EventId 删除）+ `HistoryUpdate`（`updateData`、`deleteRawModified`、`deleteEvent`，`HistoryUpdateNode::{details,set_status,set_operation_results}`，外层校验 `UserAccessLevel`/`EventNotifier` 权限位）与客户端封装（`server/history.rs`、`server/history_sqlite.rs`、`server/event_history.rs`、`client/history.rs`、`tests/history.rs`、`tests/events.rs`）；`sqlite_path` 已支持（相对 `points.toml` 目录解析，样本/事件经 4096 容量有界队列后台批量事务写入（WAL，128 条/事务）并在启动恢复，`flush_sqlite()`/Drop 排空队列）；事件历史 `InView`/`RelatedTo` 事件专用操作符待迁移 |
| Diagnostics（服务端统计） | 部分支持 | `ServerInfo.diagnostics` 提供 `ServerDiagnosticsSummary`（current/cumulated session count、security rejected session count 等，`diagnostics/server.rs`），需 `diagnostics_enabled(true)`；无 open62541 `UA_Server_getStatistics`/`service_hook` 等价全局统计钩子 | 诊断节点改用 `ServerInfo.diagnostics` + 自有计数器；无法等价项记录在报告 |
| AuthManager（用户认证/权限） | 已验证支持 | `AuthManager` trait（`authenticator.rs:96`）：匿名/用户名/X.509/Issued token 认证、`effective_user_access_level(token, user_access_level, node_id)`、`is_user_executable(token, method_id)`、`user_token_policies(endpoint)`；`ServerInfo.authenticator`；地址空间写校验与读 `UserAccessLevel` 会调用 authenticator（`address_space/utils.rs`）；项目 `LabAuthManager` 已实现角色→`UserAccessLevel` 裁剪、点位 ACL 与方法可执行性（`server/auth.rs`） | 角色读写授权已由 `security_username.rs` 端到端覆盖；方法角色策略由 `server::auth` 单测覆盖，未配置 `security.users` 时角色认证不启用（与点位 ACL 一致） |
| None 通道仅用于发现 | 不支持（内建） | 0.20.1 没有 open62541 式 AccessControl 全局回调；可通过端点配置（不暴露 None 端点，或 None 端点只声明发现相关 token）+ 自定义 `AuthManager`（对 None 通道拒绝会话激活）实现；上游测试 `certificate_validator_gates_password_on_none_channel` 仅涉及密码加密策略 | 在 `server/security` 应用层实现会话级策略；需补测试 |
| SecurityPolicy / MessageSecurityMode | 部分支持（已验证 Basic256Sha256 + SignAndEncrypt/None） | `opcua-crypto/src/security_policy.rs` 枚举含 None/Basic128Rsa15/Basic256/Basic256Sha256/Aes128Sha256RsaOaep/Aes256Sha256RsaPss；Basic128/Basic256 标注 deprecated；Aes 系列未在本项目原型实测 | 配置映射 + 按策略矩阵逐项测试；禁用弱策略 |
| 证书校验 / 过期 | 部分支持 | `CertificateStore::validate_certificate`（`certificate_store.rs:693`）：trusted/rejected 目录、`check_time` 用 `cert.is_time_valid`、hostname/application_uri 校验、`CertificateValidator` 可插拔；`KeyPairCheck::Degraded` 检测自身证书过期（`certificate_store.rs:543`）；**未做过期证书端到端测试** | 启动预检 + 过期告警；证书验证失败必须映射为明确安全错误，禁止降级 |
| 证书续期（Renewal） | 不支持（无内建 auto-renew） | 0.20.1 仅有 `create_certificate_and_key` 生成/读取/PKI reload；无自动轮换调度 | 保留项目 `security/rotate.rs` + 脚本；以 `CertificateStore::reload()` 加载自身新密钥对；连接/服务端重载策略应用层实现；需补测试 |
| TrustList / CRL | TrustList 部分支持；CRL 不支持 | 信任列表 = `pki_dir/trusted`、`rejected` 目录，目录内文件名必须为 `CertificateStore::cert_file_name(cert)`（`<CN> [thumbprint].der`，空格/方括号敏感，原型实测任意文件名不被识别）；`rejected` 优先于 `trusted`（原型实测）；全库无 CRL/OCSP 实现 | 证书导入/审批工具生成 canonical 文件名；CRL 若合规必须，列为缺口（应用层自定义 `CertificateValidator` 可接 CRL 库实现，需评估） |
| 证书认证（X.509 用户令牌） | 部分支持 | `IdentityToken::X509`（client）与 `authenticate_x509_identity_token`（server）；`DefaultAuthenticator` 支持 `ServerUserToken { x509 }`；上游测试涉及 x509 | 当前项目用户认证仅用户名/密码/匿名，作为后续能力；如需启用需测试 |
| NodeId 映射 | 部分支持 | `NodeId` 支持 Numeric/String/Guid/ByteString；`ExpandedNodeId` 支持 NamespaceUri + ServerIndex；`NamespaceMap` 维护 URI↔Index；`QualifiedName`；库不强制应用层缓存旧 NamespaceIndex | 建立 `NodeRef { namespace_uri, identifier }`，按每个会话解析 NamespaceIndex→URI 映射，禁止长期保存裸 `u16` index 做跨服务器标识 |
| Variant / DataValue 映射 | 部分支持 | `Variant` 覆盖 Boolean/SByte/Byte/Int16/UInt16/Int32/UInt32/Int64/UInt64/Float/Double/String/DateTime/Guid/ByteString/NodeId/ExpandedNodeId/StatusCode/QualifiedName/LocalizedText/ExtensionObject/DataValue/Variant/DiagnosticInfo 及数组（`variant/type_id.rs`）；矩阵以 Array + `ValueRank`/`ArrayDimensions` 表达（无独立 Matrix variant）；`DataValue` 保留 value/status/source_timestamp/server_timestamp/picoseconds；空值为 `Variant::Empty`/`None` 与默认值需在映射层区分 | 映射层不得只转 `serde_json::Value`；保留原始类型、时间戳、状态码、数组维度与 ExtensionObject 类型 ID；补全覆盖测试 |
| 任务取消 / 并发 | 部分支持 | `ServerHandle::cancel()`/`token: CancellationToken`；`ServerBuilder::token(...)`；客户端 EventLoop 为普通 Future，可通过 TaskManager 取消/abort；内部使用 Tokio 原生任务，无 `LocalSet` 要求（原型在 multi_thread runtime 运行通过） | `TaskManager` 统一持有 CancellationToken + JoinHandle，禁止重复启动/泄漏；`comm-opcua` 不暴露 async-opcua 类型 |
| 多连接/多会话并发 | 部分支持 | `Client` 可创建多个 Session（`SessionBuilder`）；Server 按 session/channel 并发处理；limit 配置（`max_sessions`、`max_sessions_per_channel`、`max_sessions_per_user`、`max_anonymous_sessions`）；未做本项目并发压测 | 并发/多客户端集成测试迁移后执行 |
| 连接断开检测 / 心跳 | 部分支持 | `keep_alive_interval`、`max_failed_keep_alive_count`、`SessionPollResult::ConnectionLost`/`FinishedDisconnect`；上游 session_lifecycle 测试；本项目未验 | ConnectionManager 订阅事件流并驱动状态机/重连任务 |
| Session 恢复 / 订阅恢复 | 部分支持 | 内建会话重建 + `recreate_subscriptions`（默认 true）+ `transfer_subscriptions` API；上游 `transfer_subscriptions` 测试；本项目未做故障注入 | 需在 03 之外补断线重连+订阅恢复测试，验证 PointId 通知不丢/不重复/质量补 Bad |
| 跨平台编译 | 尚未验证 | 纯 Rust（`opcua-crypto` 使用 ring/openssl? 见下），未在本项目 Linux/Windows CI 上编译过 | CI 三平台矩阵迁移后验证；确认 crypto 后端（`Cargo.toml` features 查看） |
| 内存管理 | 尚未验证 | 库使用 Arc/RwLock/Tokio 任务；无本项目长时间运行内存数据 | 24h soak + 内存基线测试迁移后执行 |
| 已知缺陷/陷阱 | 见 §4 | 原型与源码发现的真实行为约束 | 设计阶段规避 |

## 3. 上游源码核对证据（关键文件）

| 能力 | 源码位置（0.20.1） |
| --- | --- |
| ClientBuilder / config | `async-opcua-client/src/builder.rs`、`config.rs` |
| Client 连接/发现 | `async-opcua-client/src/session/client.rs`（`connect_to_matching_endpoint:171`、`get_endpoints:393`、`find_servers:486`、`find_servers_on_network:574`、`register_server:761`） |
| Session 服务 | `session/services/attributes.rs`（read:569, write:638）、`view.rs`（browse:536）、`subscriptions/service.rs`（create_subscription:1718, modify_subscription:1783, delete_subscription:1922, create_monitored_items:2000, modify_monitored_items:2067, transfer_subscriptions:1891）、`method.rs`（call:141） |
| EventLoop / 重连 | `session/event_loop.rs`（`SessionPollResult` 定义与 `run/spawn/enter`）、`retry.rs`（`SessionRetryPolicy`）、`session/mod.rs`（disconnect/close_on_drop/wait_for_connection） |
| 浏览器 | `opcua-client/src/browser/mod.rs` |
| ServerBuilder / 运行 | `async-opcua-server/src/builder.rs`、`server.rs`（`run_with:306`、`run:472`）、`server_handle.rs`（cancel/token/node_managers/subscriptions/session_manager/diagnostics 入口） |
| NodeManager | `node_manager/mod.rs`（NodeManager trait、history 钩子）、`node_manager/memory/memory_mgr_impl.rs`、`node_manager/memory/simple.rs`（read/write/method 回调、SyncSampler）、`node_manager/memory/core.rs`（CoreNodeManager、诊断节点） |
| 地址空间与写校验 | `address_space/mod.rs`（insert/delete/add_namespace/validate_node_read/validate_node_write）、`address_space/utils.rs`（is_readable/is_writable/validate_value_to_write/read_node_value） |
| 订阅通知 | `subscriptions/mod.rs`（`SubscriptionCache::{data_notifier, event_notifier, notify_data_change, notify_events}`） |
| 认证/权限 | `authenticator.rs`（`AuthManager`、`DefaultAuthenticator`） |
| 证书/安全 | `async-opcua-crypto/src/certificate_store.rs`（`validate_certificate:693`、`reload:371`、`cert_file_name:959`、trusted/rejected 逻辑:835）、`security_policy.rs` |
| 类型系统 | `async-opcua-types/src/variant/*`、`data_value.rs`、`expanded_node_id.rs`、`namespaces.rs` |
| 限流/订阅队列 | `config/limits.rs`（默认 `max_subscriptions_per_session=100`、`max_monitored_item_queue_size=10`）、`lib.rs`（`MAX_DATA_CHANGE_QUEUE_SIZE = 10`） |
| 上游集成测试覆盖 | `tests/integration/session_lifecycle.rs`（断线重连/安全会话重激活）、`subscriptions.rs`（`transfer_subscriptions`、`test_event_subscriptions`）、`channel_renewal.rs`、`core_tests.rs`（加密用户名令牌、证书校验器、证书链） |

## 4. 已知限制与实测发现（必须带入设计）

1. **连接成功是异步的**：`connect_to_matching_endpoint` 返回 `(Session, SessionEventLoop)` 时仅完成客户端对象构造/端点匹配，真正的 SecureChannel/CreateSession/ActivateSession 在 EventLoop 被 poll 后发生。原型中第一版未检查 `wait_for_connection()` 返回值，导致证书/权限失败被误判为“连接成功”。迁移后 `ConnectionManager` 必须：
   - 把 `SessionEventLoop::enter()` 作为流消费并记录 `SessionPollResult`（`ConnectionLost`、`ReconnectFailed`、`Reconnected`、`FinishedDisconnect`），以产生结构化连接事件和错误原因；
   - 连接建立以 `Reconnected`/`wait_for_connection()==true` 为准；失败必须保留错误阶段（证书、认证、通道、超时）。
2. **证书目录文件名严格**：`trusted/` 中文件名必须为 `<CN去非法字符> [hex thumbprint].der`（`CertificateStore::cert_file_name`），否则不会命中；`rejected/` 中的同名文件优先级高于 `trusted/`，一旦被拒绝需人工/工具从 rejected 移除。迁移证书导入、审批、轮换工具必须按 canonical 名称写入。
3. **默认允许“信任未知证书”的开关存在**：`ServerBuilder::trust_client_certs(true)`、`ClientBuilder::trust_server_certs(true)`、`CertificateStoreConfig.trust_unknown(true)`。生产配置必须禁止；仅测试/显式开发模式可用，且日志/启动预检应给出警告。
4. **无 CRL/OCSP**：`async-opcua-crypto` 无 CRL 实现；如有合规要求需通过自定义 `CertificateValidator` 或上游贡献实现。
5. **无自动证书续期**：仅支持生成/加载/`reload()` 自身密钥对；证书轮换需应用层调度（可复用项目 `rotate.rs`/脚本，但需适配 canonical 文件名与 Server/Client 重建或 reload 语义）。
6. **LDS Server / mDNS 缺失（均已补齐：LDS 独立进程，mDNS 应用层）**：async-opcua 只有客户端 FindServers/OnNetwork/RegisterServer 与可选向外部 LDS 注册；无内嵌 LDS Server、无 mDNS。已通过独立进程 `opcua-lds`（`comm-opcua::discovery_server`，手工封装 OPC UA TCP + 公开消息类型）补齐标准 DiscoveryServer，并向 `LdsRegistration` 提供真实注册目标；`server/lds_server.rs` 仍为报错占位（不再随业务 Server 启用）；mDNS 基于 `mdns-sd` 在应用层恢复（`mdns.rs`），Server 注册接入 `start_server_instance` 并随 `RunningServer` 停服注销，Client 侧 `browse_mdns` 可用。
7. **订阅队列默认上限较小**：`max_monitored_item_queue_size` 默认 10，`max_subscriptions_per_session` 默认 100；高频场景需在 `ServerBuilder::limits` 中调优，并设置业务侧有界 channel。
8. **服务端动态数据模型没有 SQLite/历史/聚合内建实现**：`NodeManager` 只提供钩子；项目需保留自有历史存储并实现 `history_read_*`/`history_update`。
9. **服务端在线重配置能力有限**：`ServerHandle` 暴露 `node_managers()`（可在 `InMemoryNodeManager` 的 `address_space()` 上增删节点）与 `subscriptions()`，但没有“热替换 NodeManager/配置”API。热重载需设计为：
   - 点位/属性/方法/视图增量更新：直接操作 NodeManager 的地址空间并通知订阅（需验证并发安全与一致性）；
   - 安全/端点/证书/端口变化：重建 `Server` 实例（新 `ServerBuilder`），旧实例 `cancel()` + 等待退出；客户端证书变更由 `CertificateStore::reload()` + 重建连接处理。
10. **SimpleNodeManager 采样器最小周期 100ms**（`simple.rs` 注释强制 `.max(100.0)`），高频采样需自定义 NodeManager 使用 `SubscriptionCache::data_notifier` 推送（原型已验证推送路径）。
11. **`ServerBuilder::build()` 错误类型是 `String`**；`session` 错误为 `Error { status_code, message }`，业务层需分类映射（连接/超时/证书/认证/服务状态/参数）。
12. **`ServerInfo.diagnostics` 非全量统计**：可提供会话计数等 summary（需开启 diagnostics），但没有 open62541 的 service hook/全局统计等；诊断 TUI 指标需基于自有计数 + `ServerInfo.diagnostics`。
13. **多实例共享 PointStore 完全由应用层实现**：库不提供跨 Server 共享节点/存储抽象；原型已验证自定义 InMemoryNodeManagerImpl 可持有外部 `Arc<Mutex<...>>` 状态并推送通知。多实例隔离需每实例独立 NodeManager 实例 + 各自 Namespace/Endpoint/证书，仅共享 `Arc<PointStore>` 与写入队列。
14. **Subscription 回调在 EventLoop 任务上下文中同步执行**：`OnSubscriptionNotification` 是同步 trait；回调内不能长时间阻塞或 `await`，必须通过有界 channel 投递（原型用 `mpsc::Sender::try_send`）。
15. **权限校验钩子**：`effective_user_access_level` 同时用于读取 `UserAccessLevel` 与写入校验（`address_space/utils.rs`），因此自定义 `AuthManager` 是迁移角色权限的核心入口；但 Browse 过滤与节点可见性仍需 NodeManager/应用层配合，没有 open62541 `UA_AccessControl` 的全局 browse 回调。
16. **默认值 vs 空值**：`Variant::Empty` 表示空；`DataValue.value: Option<Variant>` 表示字段是否编码；映射层需区分“无值/默认值”，不能把 `None` 填成 `0`。
17. **`opcua-crypto` 依赖**：0.20.1 的 `Cargo.toml` 使用纯 Rust 加密栈（`rsa 0.10`、`aes`、`sha1/sha2`、`x509-cert`、`spki` 等），**不依赖 OpenSSL/ring 或系统 C 库**，有利于 Windows/Linux/macOS 跨平台构建与摆脱 C 工具链；本项目原型使用 `features = ["all"]` 编译通过，迁移后仍需清理 open62541-sys 带来的 cmake/libclang 依赖。
18. **跨平台/长期运行未验证**：仅 macOS arm64 Debug 构建+原型运行通过；Linux/Windows 构建、Release 性能、24h 稳定性均尚未验证。

## 5. 结论

- async-opcua 0.20.1 具备完成本次迁移的核心能力：原生 Tokio 异步 Client/Server、自定义 NodeManager 动态数据、读写校验、订阅推送、安全通道/证书信任/用户名认证、事件循环重连/订阅恢复框架。
- 能直接替换的：Client 连接/发现/浏览/读写/订阅、Server 启动/停止、地址空间装配、证书加载与信任校验、用户认证、订阅通知。
- 必须应用层实现或保留项目资产的：ConnectionManager 状态机与事件映射、SubscriptionManager 三层 ID 管理、TaskManager、PointStore↔NodeManager 数据流与写队列、历史存储与聚合、角色权限映射、热重载编排、独立 LDS 进程 `opcua-lds`（已实现）、mDNS（基于 `mdns-sd` 已实现）、证书续期/CRL（如需）、诊断面板指标。
- 不能从库获得、需要明确记录限制的：内嵌 LDS Server（改由独立 `opcua-lds` 提供，仅 None/匿名）、mDNS（库无实现，靠 `mdns-sd` 应用层实现且依赖多播/系统防火墙放行）、CRL/OCSP、证书自动续期、open62541 等价全局统计/服务钩子、None 通道仅发现的全局 ACL 回调。