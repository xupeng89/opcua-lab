# 06 · open62541 → async-opcua 0.20.1 API 映射

- 日期：2026-12-23
- 目标：迁移后 `comm-opcua` 对上继续提供业务 facade；对下只使用 async-opcua 0.20.1 公开 API（`opcua::client/server/types/crypto/nodes`）。

## 1. 类型与标识符

| open62541 0.12 绑定 | async-opcua 0.20.1 | 项目封装/处理 | 保真要求 |
| --- | --- | --- | --- |
| `ua::NodeId` | `opcua::types::NodeId` | `client::NodeRef`（含 `numeric/string/guid/byte_string` 构造、文本解析/格式化、`identifier()`） | 保留 Numeric / String / Guid / ByteString 四种 Identifier 与 NamespaceIndex；`mapping`/`node_mapping`/`write_queue` 全程保真 |
| `ua::ExpandedNodeId` | `opcua::types::ExpandedNodeId` | Browse/Namespace 解析；`NamespaceScope` 以 `namespace_uri` 为业务长期标识 | 运行时通过 `GetNamespaceArray` 动态解析索引；**不长期保存裸 NamespaceIndex**；当前业务 `NodeRef` 不携带 `server_index`（跨服务器标识使用 `namespace_uri + identifier`） |
| `ua::Variant` | `opcua::types::Variant` | `mapping::{variant_to_point_value, point_value_to_variant, variant_to_string, parse_text_for_data_type}` | 标量/数组、空值、内置类型与原始 DataType 保真；`data_type_node_id` 数组类型映射（如 DoubleArray→Double、Int32Array→Int32）已修正 |
| `ua::DataValue` | `opcua::types::DataValue`（`value/status/source_timestamp/server_timestamp`） | `mapping::point_data_value` / `data_value_to_point` | 保留原始类型、StatusCode、SourceTimestamp、ServerTimestamp、空值；数组维度（ValueRank）按点位配置映射 |
| `ua::StatusCode` | `opcua::types::StatusCode` | `mapping::status_to_quality`、`client::diagnostics`、`classify_status` | 不把 Bad Status 转成功；Good/Uncertain/Bad 质量映射保留；错误消息含状态码 |
| `ua::LocalizedText` / `QualifiedName` | `opcua::types::{LocalizedText, QualifiedName}` | Browse/元数据属性 DisplayName/Description | — |
| `ua::ByteString` / `DateTime` / `Guid` | `opcua::types::{ByteString, DateTime, Guid}` | `mapping`、`node_mapping` | DateTime 转 `SystemTime`，Guid/ByteString 文本解析与重建 |

## 2. Client 能力映射

| 能力 | open62541 旧实现 | async-opcua 0.20.1 | 项目入口 |
| --- | --- | --- | --- |
| 构建/连接 | `ClientBuilder`/`AsyncClient` + `LocalSet` | `ClientBuilder` → `Client` + `Session` + `SessionEventLoop`（Tokio task） | `ClientHandle::connect`、`connect_with_discovery`、`connect_checked` |
| 端点发现/选择 | `GetEndpoints` 手工调用 | `Client`/`Session::get_endpoints` + `discovery::select_endpoint` | `client/discovery.rs`、`client/connection.rs` |
| 会话与心跳 | `AsyncClient::session`、`ServerStatus` 读 | `Session` + `SessionEventLoop` + `Session::read(ns=0;i=2259)` | `ConnectionManager`、`ClientHandle::probe_server_state` |
| 断开 | 同步/回调等待 | `Session::disconnect().await` + 取消 EventLoop 任务 | `ClientHandle::disconnect` |
| Browse | `browse_tree*` | `Session::browse`（Browse/BrowseNext 由 Session 处理） | `client/browse.rs`、`browse_objects_scoped`、`NamespaceScope` |
| Read | 单点/批量 `read` | `Session::read(&[ReadValueId], TimestampsToReturn, max_age)` | `ClientHandle::read_value`、`read_values`、`attributes::read_point_metadata` |
| Write | 单点/批量 `write` | `Session::write(&[WriteValue]) -> Vec<StatusCode>` | `ClientHandle::write_value`、`prepare_typed_write`、`write_values`、`write_prepared` |
| 方法调用 | `ua::Client::call_method`（同步） | `Session::call_one(CallMethodRequest)` + 超时 | `client/call.rs::{read_method_arguments, parse_method_arguments, call_method}`；读 InputArguments 通过 Browse HasProperty + `into_inner_as::<Argument>()` |
| 订阅/监控项 | `AsyncSubscription` 回调 | `Session::create_subscription` + `OnSubscriptionNotification` + `create_monitored_items` / `modify_monitored_items` / `delete_monitored_items` | `SubscriptionSession::{start, start_with_schemas, start_mapped, shutdown}`、`modify_intervals`、`modify_deadband`/`modify_item_deadband`（批量修改逐项校验并回滚）；回调 → 有界 `mpsc::Sender<PointUpdate>`（容量 `POINT_UPDATE_CHANNEL_CAPACITY=4096`，满时累计 `dropped_notifications`）；项目级显式 `TransferSubscriptions` 占位已移除 |
| 连接恢复 | 重建客户端/会话 + 重订阅 | `SessionRetryPolicy` + `SessionEventLoop` 自动重连/会话恢复；`wait_for_reconnection` | `managed.rs::run_managed_connection`、`reliability.rs`；重连后重新解析命名空间并重建订阅；断线补发 Bad 质量 |
| 节点属性/元数据 | 读属性/浏览 | `Session::read` AttributeId | `client/attributes.rs`（`read_point_metadata`、`read_attributes` 等） |
| 诊断 | 内部计数器 | 业务侧诊断快照 + Int64 节点 | `client/diagnostics.rs`、服务端诊断节点 |

## 3. Server 能力映射

| 能力 | open62541 旧实现 | async-opcua 0.20.1 | 项目入口 |
| --- | --- | --- | --- |
| Server 构建/启动 | `ua::Server` + `ServerConfig` + 线程 | `ServerBuilder` → `build() -> (Server, ServerHandle)` → `Server::run_with(TcpListener)` | `server/lifecycle.rs::{start_server_instance, RunningServer}` |
| 优雅关闭 | 取消标志 + join | `CancellationToken` + `TaskManager::shutdown_all(3s)` | `RunningServer::shutdown`、`run_server_with_source` 信号处理 |
| Endpoint | `UA_Server_addEndpoint` | `ServerBuilder::add_endpoint(ServerEndpoint::new(path, policy, mode, &token_ids))` | `start_server_instance`（主端点；`allow_none_sessions` 时额外加 `/none` 端点） |
| 命名空间 | 手写 namespace index | `TypeTree` + `AddressSpace::add_namespace`（主命名空间实际索引由运行时决定，当前实测为 2） | `ServerShared::namespaces`（URI→index）、`resolve_namespace` |
| 地址空间/对象/变量 | `addObjectNode`/`addVariableNode` + `DataSource` | `InMemoryNodeManagerImplBuilder` + `ObjectBuilder`/`VariableBuilder`/`AddressSpace` | `server/node_manager.rs::LabNodeManagerImpl`、`populate_address_space` |
| 数据源/PointStore | `PointDataSource` 回调 | 自定义 `NodeManager::{read_values, create_value_monitored_items, write}` 桥接 `PointStore` | `ServerShared`、`PointBinding`、`mapping::point_data_value` |
| 读取 | `UA_DataSource.read` | `read_values` 先查 PointStore / 诊断节点，否则 `AddressSpace::read` | `node_manager.rs` |
| 写入校验 | `UA_DataSource.write` + 手写检查 | `AddressSpace::validate_node_write` + `validate_variant_for_data_type` + 绑定/AccessLevel 检查 + `PointStore::write_external` | `node_manager.rs::write`；只读/类型不符返回 Bad 并计数 `write_rejects` |
| 写入通知订阅 | 手写监控项/回调 | 写成功后 `context.subscriptions.notify_data_change(...)`；PointStore watcher 用 `ServerHandle::subscriptions()` 推送外部变化 | `node_manager.rs`、`lifecycle.rs::point_store_watcher` |
| 认证/授权 | `AccessControl` 回调 + 旧 service hook | `AuthManager`（`authenticate_anonymous_token`、`authenticate_username_identity_token`、`effective_user_access_level`、`user_token_policies`） | `server/auth.rs::LabAuthManager`；角色 + `read_roles`/`write_roles` 映射为节点有效 AccessLevel |
| 证书/PKI | `UA_ServerConfig` 证书 + mbedTLS | `ServerBuilder` 证书/私钥路径/`pki_dir`/`trust_client_certs` + `opcua::crypto` | `security.rs::SecuritySettings::prepare_pki_dir`、`PkiLayout` |
| 安全端点 | `UA_Server_addEndpoint` + 安全策略 | `ServerEndpoint::new(..., UaSecurityPolicy, UaMessageSecurityMode, ...)` | `lifecycle.rs::start_server_instance`；Basic256Sha256/SignAndEncrypt 端到端测试通过 |
| LDS 注册 / 独立 LDS | 旧 `lds_server.rs` + FFI `UA_ENABLE_DISCOVERY` | 无内嵌 LDS；`RegisterServer`/`FindServersOnNetwork` 在上游业务 Server 内不支持；已实现独立标准 DiscoveryServer（`discovery_server/` + `apps/opcua-lds`，配置 `config/lds.toml`） | `lds.rs::register_server` + `LdsRegistration` 接入 `start_server_instance` 周期注册/停服注销；`server/lds_server.rs::LdsServer::start` 仍返回 Unsupported（内嵌入口保留报错） |

## 4. 发现/安全/诊断映射

| 旧能力 | 新实现 |
| --- | --- |
| `discover_endpoints` | `ClientBuilder` 一次性 Client `GetEndpoints`；`client/discovery.rs` |
| LDS `FindServers` / `FindServersOnNetwork` | `lds.rs::find_servers_async` / 同步 `find_servers` / `find_servers_on_network`；`query_lds` 汇总；独立 `opcua-lds`（`discovery_server`）完整支持两者，普通业务 Server 不支持时如实降级 |
| mDNS 浏览/广告 | `mdns.rs` 基于 `mdns-sd` 实现：`browse_mdns` 浏览 `_opcua-tcp._tcp.local.` 后逐台 `discover_endpoints`；`MdnsRegistration::register` 在 `start_server_instance` 注册 `_opcua-tcp._tcp.local.`（通配地址自动换本机网卡地址、TXT 带 `path=/` 与 `application`），句柄挂 `RunningServer` 停服/Drop 注销；`register_servers` 供批量连接配置使用 |
| 局域网扫描 | `client/scan.rs`（纯 Tokio TCP 探测 + `discover_endpoints`） |
| 证书解析/校验 | `security/certificate.rs` 使用 `opcua::crypto::{X509, PrivateKey}` + `x509-parser`；`validate_key_pair` 使用 RSA 签名/验签并按证书公钥位数分配签名缓冲区 |
| 证书生成/CA/CSR/审批/轮换/预检 | 保留原 API；`ca.rs`/`openssl.rs` 继续调用系统 OpenSSL 完成证书签发/轮换，解析与校验走 `opcua::crypto`/`x509-parser` |
| 诊断 | `server_diagnostics` 与固定诊断节点；客户端 `diagnostics` 快照保持原有结构 |
| 写入队列 | `client/write_queue.rs` 简化重写：保留 `ServerIdentity`、`WriteTarget`、`ReplayPolicy`、`QueuedWrite`、`WriteQueue`、`flush_one`；条目与队列快照支持 JSON 序列化与原子落盘（Client TUI 按连接持久化并在启动恢复）；重放前校验服务端身份/命名空间/过期/幂等策略、点位路径与稳定 NodeId 一致性、UserAccessLevel 写权限、DataType 与 ValueRank；非幂等写入不自动重放 |

## 5. 不再支持 / 部分支持（API 级）

| 旧入口 | 新状态 |
| --- | --- |
| `EventSession::start` / `discover_event_sources` | 已实现：`start` 在事件源创建 `EventNotifier` 事件监控项并解析 `EventFilter` 字段；`discover_event_sources` 读取 `EventNotifier` 筛选可订阅对象 |
| `prepare_struct_field_write` | 保留 API，明确返回 Unsupported（结构 schema 编解码未迁移） |
| 服务端 Method 节点/调用 | 已实现：`server/methods.rs` 注册 Method 与参数属性节点，`InMemoryNodeManagerImpl::call` 执行写入并返回输出，`LabAuthManager::is_user_executable` 做角色授权；客户端 `call_method`/`read_method_arguments` 已可用 |
| 历史访问（Raw 读写） | **部分实现**：`HistoryStore`（内存）+ `EventHistoryStore`（按事件源分区内存）+ `LabNodeManagerImpl::{history_read_raw_modified, history_read_at_time, history_read_processed, history_read_events, history_update}` + 客户端 `client/history.rs::{read_history_raw, continue_history_raw, read_history_at_time, read_history_modified, continue_history_modified, read_history_processed, read_event_history, read_event_history_with_filter, delete_event_history, update_history_data, delete_raw_modified_history, clear_modified_history}`；`HistoryWrite` 权限位与 `write_roles` 联动，事件源对象 `EventNotifier` 在历史启用时带 HistoryRead/HistoryWrite 位；`readProcessed` 支持 Interpolative/Average/TimeAverage/Total/Minimum/Maximum/MinimumActualTime/MaximumActualTime/Range/Delta/Count/DurationGood/DurationBad/PercentGood/PercentBad/WorstQuality（固定桶、应用 `AggregateConfiguration` 质量百分比/Uncertain/斜率外推、结果带质量状态、每页 1000 桶）；事件历史支持时间范围、分页、数值比较/SourceName/Message 等值/Like 通配符/IsNull/整数位运算/Cast(ElementOperand 值引用)/OfType(NodeId 字面量与配置 EventType 继承链)/AND-OR-NOT 过滤、按 EventId 删除；`sqlite_path` 通过 `HistorySqlite` 的有界队列后台批量写线程落盘样本/事件（4096 容量、128 条/事务、WAL，`flush_sqlite()`/Drop 排空）并在启动恢复；事件历史 `InView`/`RelatedTo` 事件专用操作符未实现 |
| 事件历史/历史热更新 | 事件历史已恢复（内存 + SQLite、HistoryRead/Update、过滤操作符含 Like/IsNull/位运算/Cast/OfType）；历史配置热更新通过 `RunningServer::reload_history(&PointsConfig)` 应用 `[history]` 段与点位历史字段并合并窗口、更新节点属性，`run_server_with_source` 轮询 `points.toml` 对历史相关变更自动调用 `reload_history`，对纯 DTSP 映射变更刷新配置快照并递增 generation；完整 `points.toml` 节点结构热重载仍未迁移（T12 已先修正 TUI/文档提示） |
| 内嵌 `LdsServer::start` | 明确 Unsupported；标准 LDS 改用独立进程 `opcua-lds`（`DiscoveryServer::start`）；mDNS 已基于 `mdns-sd` 实现 |
| `trust_crls` | 可读取配置目录，但 async-opcua 0.20.1 无 CRL 验证注入点，运行时不生效 |
| 服务端证书热重载 | 需重启；`SecurityFileWatcher` 仅客户端检测 |
| 原始 `open62541::ua::*` / `AsyncClient` / `AsyncSubscription` 公共出口 | 已从 `comm-opcua` 删除；上层只使用 `comm-opcua` 业务类型（`NodeRef`、`ClientHandle`、`SubscriptionSession`、`WriteQueue` 等） |

## 6. 保留的兼容 API（TUI 依赖）

- `client::{ClientHandle, NodeRef, SubscriptionSession, SubscriptionOptions, SubscriptionCommand, EventSession, EventOptions, EventNotification, WriteQueue, QueuedWrite, ReplayPolicy, ServerIdentity, WriteTarget, WriteQueueOutcome, MethodArgument, MethodValues, MethodCallError, call_method, parse_method_arguments, read_method_arguments, struct_field_display_from_json, ScanReport, scan_lan, scan_target_cidr, lds::*, mdns::*}` 等沿用旧业务签名，TUI 源码在迁移后基本无需改写；内部实现已全部切换为 async-opcua。
- `comm_opcua::managed::{ManagedConnection, ConnectionEvent, run_managed_connection}` 保持原有事件模型（事件通道改为有界 Sender）。
