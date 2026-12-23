# open62541 类型与 API 边界审计（T5.3）

> 审计日期：2026-12-22  
> 代码基线：分支 `main`，HEAD `094c200098d5e1398ff9e5de142f83ad87896813`，工作区干净（`feat/reliability-hardening` 指向同一提交）  
> 审计性质：只读架构审计；本次不修改任何 Rust 源码、Cargo 依赖或测试  
> 验证基线：`cargo fmt --all -- --check` 通过；`cargo check --workspace --all-targets` 通过；`cargo test --workspace` 为 **832 passed / 0 failed / 8 ignored**
>
> 后续状态（2026-12-23）：T5.4 改造 A 已提交（`1671f14`），改造 B 已提交（`22dc398`），其后的低层 `comm-opcua::client` 签名收敛已提交；上述问题清单保留为 T5.3 审计快照，实际收敛结果与验证数字见第 8 节实施记录。

## 0. 结论摘要

- **协议核心层干净**：`comm-core`、`comm-config`、`comm-points`、`comm-simulation`、`comm-dtsp-source`、`comm-modbus`、`comm-mqtt` 不依赖 `open62541`；四个应用 crate 的 `src/` 也没有直接引用 `open62541`。
- **Server 对外边界干净**：`run_server_with_source`、Collector 接口、`LdsServer` 的公共 API 不暴露 open62541 类型，server 内部模块全部为私有模块。
- **Client 对外边界存在真实泄漏**：`comm-opcua::client` 的公开接口以裸 `AsyncClient` / `Client`、`ua::NodeId` / `Variant` / `DataValue` / `StatusCode` 为参数或返回值；扫描到 `comm-opcua` 中 80 处公开声明直接提及 open62541/UA 类型，其中 64 处在 `client` 模块。
- **唯一直接违反分层约定的上层是 `comm-tui`**：它在 `Cargo.toml` 直接依赖 `open62541`，并在 `state.rs`、`input.rs`、`runtime.rs`、`tree.rs`、`point_page.rs` 使用 `ua::*` 与 `AsyncClient`，同时把这些类型放进了公开类型和公开函数。
- **存在 1 个真实的错误类型跨层泄漏**：`MethodCallError::Protocol(open62541::Error)` 与 `Rejected { status: ua::StatusCode }` 被 `comm-tui::runtime` 直接模式匹配和格式化。
- **存在若干仅内部使用却被标为 `pub` 的模块/方法**：`authorization`、`data_source`、`security` 的 4 个辅助方法、`reliability::wait_for_reconnection`、`StructSchema.encoding_id`、`PointMetadata::format_variant` 等，工作区内没有外部调用者。
- **不需要通用 Adapter 或双协议栈抽象**。建议的后续工作分为两步，均涉及公共 API / 可见性变更，需确认后另立任务：
  1. **改造 A（小）**：收窄内部模块与辅助方法的可见性，无行为变化；
  2. **改造 B（中等）**：在 `comm-opcua` 内建立最小客户端封装与自有节点引用类型，移除 `comm-tui` 对 `open62541` 的直接依赖。
- 未发现 Subscription / MonitoredItem / Server 内部句柄泄漏（`SubscriptionSession`、`EventSession`、`LdsServer` 均正确隐藏内部字段），未发现不合理的生命周期约束，未发现重复的 Variant 格式化实现。

## 1. 审计范围

- **协议核心与配置**：`comm-core`、`comm-config`、`comm-points`。
- **数据源与桥接**：`comm-simulation`、`comm-dtsp-source`、`comm-modbus`、`comm-mqtt`。
- **协议适配层**：`comm-opcua`（`client`、`server`、`common`、`security`、`lds`、`mdns`、`node_mapping`、`authorization`、`data_source`、`reliability`、`managed`）。
- **共享 TUI 层**：`comm-tui`（`runtime`、`state`、`input`、`tree`、`point_page` 等）。
- **应用入口**：`apps/opcua-server`、`apps/opcua-client`、`apps/opcua-client-tui`、`apps/opcua-server-tui`。
- **调用方证据**：`apps/opcua-server/tests` 集成测试作为外部调用者检查（仅用于确认 API 是否被外部依赖，不修改）。
- **不在范围**：行为变更、性能调优、DTSP 业务契约、重构、vendored `open62541` 源码修改。

方法：核对 `Cargo.toml` 与 `cargo tree`；扫描 `open62541` / `open62541_sys` 引用；扫描 `pub` 声明、公开结构体字段与枚举变体；对每个候选 API 在全工作区检索外部调用者；以全量测试确认审计基线。

## 2. 当前 crate 依赖关系

| crate | 直接依赖的 workspace crate | 直接依赖 open62541 | 角色 / 边界判定 |
| --- | --- | --- | --- |
| `comm-core` | `comm-points` | 否 | 协议无关点位模型、质量、时间语义；干净 |
| `comm-config` | 无 | 否 | 配置解析/校验；不依赖协议层；干净 |
| `comm-points` | 无 | 否 | 点位配置模型；干净 |
| `comm-simulation` | `comm-core`、`comm-points` | 否 | 数据源；干净 |
| `comm-dtsp-source` | `comm-core`、`comm-points` | 否 | DTSP 适配器；干净 |
| `comm-modbus` | `comm-config`、`comm-core`、`comm-points` | 否 | Modbus 采集/写回；干净 |
| `comm-mqtt` | `comm-config`、`comm-core` | 否 | MQTT 桥接；干净 |
| `comm-opcua` | `comm-config`、`comm-core`、`comm-points` | **是**（`open62541`、`open62541-sys`） | 协议适配层；内部合理，但 `client` 公共 API 裸露 UA 类型 |
| `comm-tui` | `comm-core`、`comm-opcua`、`comm-points` | **是**（`open62541`） | 共享 UI 层；**真实分层泄漏** |
| `opcua-server` | `comm-config`、`comm-core`、`comm-modbus`、`comm-opcua`、`comm-points`、`comm-simulation` | 否（dev-dependencies 中有 `open62541`、`open62541-sys`） | `src/` 干净；测试直接用协议库作为原始客户端 |
| `opcua-client` | `comm-config`、`comm-opcua` | 否 | `src/` 干净 |
| `opcua-client-tui` | `comm-config`、`comm-opcua`、`comm-tui` | 否 | 自身源码不引用 open62541，但经 `comm-tui` 公共 API 间接继承 |
| `opcua-server-tui` | `comm-config`、`comm-opcua`、`comm-tui` | 否 | 同上 |

```
comm-config ──> comm-opcua ──> comm-core ──> comm-points
                     │              ^
                     │              ├── comm-simulation
                     │              ├── comm-dtsp-source
                     │              └── comm-modbus ──> comm-config
                     ├── open62541 (vendored 0.12.1)
                     ├── open62541-sys 0.6.5
                     └── comm-tui ──> open62541   ← 分层泄漏点
apps/* ──> comm-opcua / comm-config / comm-points（opcua-server 测试另用 open62541 原始客户端）
```

## 3. 关键类型的传播路径

### 3.1 `ua::NodeId`

1. 源头：`open62541::ua::NodeId`。
2. 协议适配层公开出口：`comm-opcua::client::{connection, browse, read, write, write_queue, subscription, events, structure, attributes, call, history}` 均以 `&ua::NodeId` 或 `ua::NodeId` 为参数/返回值；`BrowseNode.node_id`、`BrowseNode.data_type`、`BatchReadItem.node_id`、`PreparedWrite.node_id`、`MethodArgument.data_type`、`StructSchema.encoding_id` 为公开字段。
3. 进入 UI 层：
   - `comm-tui::state::{Entry.node_id, BrowseRoot::Node { node_id }, PendingCall.{object_id, method_id}, PendingWrite.node_id, App.point_names: HashMap<ua::NodeId, String>, App.batch_points: Vec<(String, ua::NodeId)>}`，以及 `batch_picks()` / `readable_visible()` 返回值；
   - `comm-tui::input::Command::{Read, ReadVisible, Write, WriteStructField, PrepareCall, Call}` 携带 `ua::NodeId`；
   - `comm-tui::point_page::point_id_from_node(&ua::NodeId)`；
   - `comm-tui::runtime` 的 7 个内部函数参数、`ua::NodeId::string/numeric` 构造。
4. 判定：在 `comm-opcua` 适配层内部使用是合理的；进入 `comm-tui` 公共 API 是真实泄漏。

### 3.2 `ua::Variant`

1. `comm-opcua::common::conversion::{variant_to_string, parse_write_variant, parse_write_variant_by_rank}` 公开且经 `client` 再导出。
2. `comm-opcua::client::attributes::PointMetadata::format_variant(&ua::Variant)` 公开（外部无调用者）。
3. `comm-opcua::client::call::{call_method, call_method_with_default_timeout, parse_method_arguments}` 以 `Vec<ua::Variant>` 为输入/输出；`MethodArgument` 将 `data_type: ua::NodeId` 作为公开字段。
4. `comm-tui::state::PendingCall.values: Vec<ua::Variant>`、`input::Command::Call { arguments: Vec<ua::Variant> }`，`runtime.rs` 经 `variant_to_string` 展示、经 `call_method` 发送。
5. 判定：转换 helper 存在于适配层合理；`Variant` 进入 TUI 状态与命令枚举属于泄漏。

### 3.3 `ua::DataValue`

1. `comm-opcua::client::write::{PreparedWrite { node_id: ua::NodeId, value: ua::DataValue }, prepare_typed_write, write_prepared}`。
2. `comm-opcua::client::write_queue`：`QueuedWrite.write: PreparedWrite` 是公开字段；`resolve_replay_target(..., &ua::DataValue)`、`flush_one(&AsyncClient, ...)`；JSON 序列化内部会 `decode_variant` 后重建 `ua::DataValue`（`write_queue.rs:367-430`）。
3. `comm-tui::state::App.write_queue: WriteQueue` 间接持有 `ua::DataValue`，`runtime.rs` 传入 `flush_one` / `write_prepared`。
4. `comm-opcua::client::history` 公开返回 `Vec<ua::DataValue>`（仅集成测试消费）。
5. 判定：队列的稳定身份模型 `WriteTarget` / `ServerIdentity` / JSON 设计良好，但把会话缓存 `PreparedWrite`（含 `DataValue`）作为公开字段，扩大了协议类型的传播面。

### 3.4 `ua::StatusCode`

1. `comm-opcua::common::conversion::status_to_quality(Option<ua::StatusCode>) -> PointQuality`。
2. `client::read::BatchReadItem.status: Option<ua::StatusCode>`。
3. `client::write::{BatchWriteItem.status: ua::StatusCode, write_failure_kind(&ua::StatusCode)}`。
4. `client::call::MethodCallError::Rejected { status: ua::StatusCode, .. }` 与 `status_code() -> Option<ua::StatusCode>`。
5. `client::history` 的更新/删除函数返回 `ua::StatusCode`（仅测试）。
6. `comm-tui::runtime.rs:953-956` 对 `MethodCallError::Rejected { status, .. }` 直接格式化。
7. 对照：`client::diagnostics::{SubscriptionDiagnosticsSnapshot, MonitoredItemSnapshot, ServerMetrics}` 已把状态归一化为 `u32` + 名称字符串（如 `status_code_is_bad(u32)`，`diagnostics.rs:330`），是更干净的边界模式。

### 3.5 `open62541::Error`

1. `comm-opcua::client::call::MethodCallError::Protocol(#[from] Error)`（`call.rs:48-49`）是公开错误枚举变体。
2. `comm-tui::runtime.rs:958-960` 直接匹配 `Err(MethodCallError::Protocol(error))` 并格式化。
3. `client::write::classify_write_error(&anyhow::Error)` 只在内部 `downcast_ref::<open62541::Error>()`，签名不暴露 UA 错误，属于正确做法。

### 3.6 `AsyncClient` / `Client`（连接句柄）

1. `comm-opcua::client::connection`：`connect_checked -> Result<AsyncClient>`（L12）、`connect_with_discovery -> Result<(AsyncClient, Option<EndpointInfo>)>`（L31）、`connect_sync -> Result<open62541::Client>`（L47）；`resolve_namespace(s)` 也接收 `&AsyncClient`。
2. 所有细粒度客户端函数（browse / read / write / attributes / call / subscription / events / diagnostics / structure / write_queue）均以 `&AsyncClient` 或 `&mut open62541::Client` 为首参。
3. `comm-tui::runtime.rs:30` 直接 `use open62541::{AsyncClient, ua}`，7 个内部函数接收 `&AsyncClient`；`runtime.rs:1122` 直接调用 `client.read_value(&ua::NodeId::numeric(0, SERVER_STATUS_STATE_NODE_ID))` 做心跳，`runtime.rs:1675` 直接 `client.disconnect().await`。
4. `comm-opcua::managed::run_managed_connection` 与 `comm-opcua::client::run::run_client` 内部自行管理 `AsyncClient`，对外不暴露句柄——这两处是协议无关业务接口的正面样例。
5. 判定：`comm-opcua` 缺少一个最小会话封装，导致所有上层调用者必须自己持有并依赖 `AsyncClient`。

### 3.7 Subscription / MonitoredItem / Server 内部句柄

- `SubscriptionSession`（`subscription.rs:314`）字段私有，内部持有 `AsyncSubscription` 与任务集合；对外仅有 `start*`、`diagnostics()`、`shutdown()`、订阅命令等方法，返回 `PointUpdate`、`SubscriptionDiagnosticsSnapshot` 等纯数据；**无句柄泄漏**。
- `EventSession`（`events.rs:272-280`）字段私有（`AsyncSubscription`、`Vec<MonitoredItemHandle>`、`keepalive_tx`），Drop 清理；**无句柄泄漏**。
- `LdsServer`（`server/lds_server.rs:167`）与 `comm_opcua::lds::LdsServer`、`MdnsRegistration` 等字段私有；server 内部模块（`address_space`、`hot_update`、`node_registry`、`methods`、`history` 等）均为私有 `mod`；**无 Server 内部类型泄漏**。
- 残留的句柄入口只有 `connection::connect_*` 返回的 `AsyncClient` / `Client`，以及 `subscription::transfer_subscriptions(&mut Client, ...)`、`history::*` 的 `&mut Client`。

### 3.8 生命周期与资源释放相关类型

- 公开 API 中没有带借用生命周期的 UA 句柄、裸指针或 `'static` 回调类型；`EndpointPreference<'a>` 仅借用配置字符串，属普通配置参数。
- `SubscriptionSession` / `EventSession` / `LdsServer` 不自带生命周期参数，资源由内部字段 Drop 释放（`shutdown -> SubscriptionCleanupReport` 显式收尾）；未发现不合理生命周期约束或泄漏的 guard 类型。
- `open62541-sys` 的裸指针与 `unsafe` 调用全部封装在 `comm-opcua` 内部（`lds.rs`、`rejected.rs`、`server/browse_acl.rs`、`server/history.rs`、`client/history.rs`、`client/subscription.rs` 等），未出现在公共签名。

## 4. 对外 API 泄漏清单

统计口径：扫描 `comm-opcua/src`（排除 `#[cfg(test)]` 的内部集成测试）中直接提及 `ua::`、`open62541`、`AsyncClient`、`Client` 或 UA 数据类型的 `pub` 声明，共 **80 处**；其中 `client` 模块 64 处、其余模块 16 处。该计数未包含公开结构体内部字段（另有 `BrowseNode`、`BatchReadItem`、`PreparedWrite`、`QueuedWrite`、`StructSchema`、`PointDataSource` 等字段级暴露，均在下表列出）。

| 模块 / 文件 | 公开接口示例 | 暴露的 UA 类型 | 外部调用者（工作区核对） | 判定 |
| --- | --- | --- | --- | --- |
| `comm-opcua::authorization`（`authorization.rs:67,127,149,211,223`） | `Authorization`、`register_point` / `unregister_point` / `register_method` / `unregister_method` | `ua::NodeId` | 无（仅 `comm-opcua::server` 内部） | **多余暴露**，可降为 `pub(crate)` |
| `comm-opcua::data_source`（`data_source.rs:24,215-224`） | `WriteStats`、`PointDataSource { pub node_id, pub enum_type }` | `ua::NodeId`、`CustomDataType` | 无（仅 `comm-opcua::server` 内部） | **多余暴露**，可降为 `pub(crate)` |
| `comm-opcua::security`（`security.rs:114,389,419,549`） | `SecurityMode::to_ua`、`load_certificate`、`server_trust_list`、`certificate_verification` | `ua::MessageSecurityMode`、`open62541::{Certificate, PrivateKey}`、`ua::TrustListDataType`、`ua::CertificateVerification` | 无（仅 `client/connection.rs`、`server/builder.rs` 与自身单测） | **多余暴露**，可降为 `pub(crate)` |
| `comm-opcua::reliability`（`reliability.rs:259`） | `wait_for_reconnection` | `&open62541::AsyncClient` | 无（仅 `managed.rs:305`、`client/run.rs:203`） | **多余暴露**，可降为 `pub(crate)` |
| `comm-opcua::client::connection`（`connection.rs:12,31,47`） | `connect_checked`、`connect_with_discovery`、`connect_sync` | `AsyncClient`、`open62541::Client` | `comm-tui::runtime`、集成测试 | **真实问题（根因）** |
| `comm-opcua::client::browse`（`browse.rs:22-26,39,45,106,117`） | `BrowseNode { pub node_id, pub node_class, pub data_type }`、`browse_objects*`、`browse_tree*` | `ua::NodeId`、`ua::NodeClass`、`AsyncClient` | `comm-tui::tree`、`comm-tui::state`、集成测试 | **真实问题（类型进入 UI 逻辑）** |
| `comm-opcua::client::attributes`（`attributes.rs:42-45,86,338` 等） | `StructSchema.encoding_id`、`PointMetadata::format_variant`、`read_data_type`、`read_*` | `ua::NodeId`、`ua::Variant`、`AsyncClient` | 原始读函数仅集成测试；`PointMetadata` 被 TUI 使用 | **部分多余暴露**（`encoding_id`、`format_variant` 无外部调用者） |
| `comm-opcua::client::read`（`read.rs:12-15,23-73`） | `BatchReadItem { node_id, status }`、`read_values*`、`read_typed_value*` | `ua::NodeId`、`ua::StatusCode`、`AsyncClient` | `comm-tui::runtime` 使用 typed 读；`BatchReadItem` 仅测试 | 适配层低层接口公开 |
| `comm-opcua::client::write`（`write.rs:17-27,42,78-153`） | `PreparedWrite { node_id, value }`、`BatchWriteItem`、`write_failure_kind`、`prepare_typed_write`、`write_prepared` | `ua::NodeId`、`ua::DataValue`、`ua::StatusCode`、`AsyncClient` | `comm-tui::runtime`（经 `PreparedWrite`/`write_prepared`）、集成测试 | 适配层低层接口公开，随客户端封装收敛 |
| `comm-opcua::client::call`（`call.rs:38-49,65,75-77,82,125,199`） | `MethodCallError::{Rejected, Protocol}`、`status_code`、`MethodArgument.data_type`、`call_method`、`parse_method_arguments` | `open62541::Error`、`ua::StatusCode`、`ua::NodeId`、`ua::Variant`、`AsyncClient` | `comm-tui::runtime.rs:950-960`、集成测试 | **真实问题（错误类型跨层泄漏）** |
| `comm-opcua::client::subscription`（`subscription.rs:291,314,553-579,1010`） | `unavailable_updates`、`SubscriptionSession::start*`、`transfer_subscriptions` | `ua::NodeId`、`AsyncClient`、`open62541::Client` | `comm-tui::runtime`（`unavailable_updates`/`start*`）、集成测试 | 句柄与 NodeId 参数泄漏；会话对象本身封装良好 |
| `comm-opcua::client::events`（`events.rs:167,255,272,292`） | `event_filter_with_min_severity`、`discover_event_sources`、`EventSession::start` | `ua::EventFilter`、`ua::NodeId`、`AsyncClient` | 集成测试 / `apps/opcua-server/tests/events.rs:1476` | 低优先；测试依赖公开 filter helper |
| `comm-opcua::client::history`（17 个 `pub fn`，如 `history.rs:69,133,357,594,1006`） | `read_raw_history`、`read_modified_history*`、`read_event_history*`、`read_processed*`、`read_at_time*`、`update_history_data`、`delete_*` | `open62541::Client`、`ua::NodeId`、`ua::DateTime`、`ua::DataValue`、`ua::StatusCode`、`ua::EventFilter` | 仅集成测试（`events.rs`、`history.rs`、`reconnect.rs` 等） | 维护风险；无上层业务依赖，本次不改 |
| `comm-opcua::client::structure`（`structure.rs:273,294`） | `read_struct_field`、`prepare_struct_field_write` | `AsyncClient`、`ua::NodeId`（返回 `PreparedWrite`） | `comm-tui::runtime.rs:1007`、集成测试 | 适配层低层接口公开 |
| `comm-opcua::client::diagnostics`（`diagnostics.rs:33`） | `read_server_metrics` | `&AsyncClient` | `comm-tui::runtime.rs:567` | 返回值均为纯数据，仅入参句柄泄漏 |
| `comm-opcua::client::write_queue`（`write_queue.rs:116,146,257-269,584,840`） | `WriteTarget::{from_node_id, to_node_id}`、`QueuedWrite.write: PreparedWrite`、`resolve_replay_target`、`flush_one` | `ua::NodeId`、`ua::DataValue`、`AsyncClient` | `comm-tui::runtime`、集成测试 | `WriteTarget` 合理；`QueuedWrite.write` 暴露会话缓存类型 |
| `comm-opcua::common::conversion`（`conversion.rs:14,40,119,124,188`） | `status_to_quality`、`variant_to_string`、`parse_write_variant*`、`data_type_name` | `ua::StatusCode`、`ua::Variant`、`ua::NodeId` | `comm-tui`（`variant_to_string`、`data_type_name`）、集成测试 | 协议转换 helper，位于适配层合理；被 TUI 直接消费是 TUI 泄漏的一部分 |
| `comm-opcua::node_mapping`（`node_mapping.rs:29,73,120,131`） | `identifier_of`、`NodeMapper::{identity, mapping}` | `ua::NodeId` | `apps/opcua-server/tests/mapping.rs`、内部 `subscription`/`run` | 协议映射工具，合理边界 |
| `comm-opcua::server`（`server/mod.rs`、`lifecycle.rs:381`、`lds_server.rs:167`） | `run_server_with_source`、Collector traits、`LdsServer` | 无 | 所有 app / 测试 | **合理设计，保持**
| `comm-opcua::{lds, mdns}` 与 `security::{ca, certificate, trust, approval, initialize}` | 发现/证书 DTO 与命令结果 | 无（公共签名均为自有纯数据类型） | app / TUI / 测试 | **合理设计，保持**
| `comm-tui`（`Cargo.toml:12`、`state.rs`、`input.rs`、`runtime.rs`、`tree.rs`、`point_page.rs`） | 公开状态/命令类型与函数 | `ua::NodeId`、`ua::Variant`、`ua::NodeClass`、`AsyncClient` | `opcua-client-tui` / `opcua-server-tui` 及自身测试 | **真实问题（UI 层直接依赖协议栈）** |
| `apps/*/src` | 无 | 无 | — | 干净；仅 `opcua-server/tests` 中 21 个测试文件直接使用 `open62541`（作为协议级测试客户端，可接受） |

## 5. 真实存在的问题

### 问题 1：`comm-tui` 直接依赖 `open62541`，并把 UA 类型放进公共 API 与运行循环

- **文件路径**：`crates/comm-tui/Cargo.toml:12`；`crates/comm-tui/src/state.rs:47-50,59-66,101-106,191-197,248-250,383,449,996,1005`；`crates/comm-tui/src/input.rs:78-119`；`crates/comm-tui/src/runtime.rs:30,287,305,318,368,381,438,528,563,1122,1675`；`crates/comm-tui/src/tree.rs:25`；`crates/comm-tui/src/point_page.rs:129`。
- **具体类型或方法**：
  - `Entry.node_id: ua::NodeId`、`BrowseRoot::Node { node_id: ua::NodeId }`、`BrowseRoot::node_id(ns) -> ua::NodeId`；
  - `PendingCall.{object_id, method_id}: ua::NodeId`、`values: Vec<ua::Variant>`；`PendingWrite.node_id: ua::NodeId`；
  - `App.point_names: HashMap<ua::NodeId, String>`、`App.batch_points: Vec<(String, ua::NodeId)>`、`batch_picks()`、`readable_visible()`；
  - `Command::{Read, ReadVisible, Write, WriteStructField, PrepareCall, Call}` 携带 `ua::NodeId` / `Vec<ua::Variant>`；
  - `point_id_from_node(&open62541::ua::NodeId)`；
  - `runtime.rs` 的 `client: &AsyncClient` 参数与直接 `client.read_value(...)` / `client.disconnect().await`。
- **当前调用关系**：`comm-tui` 的 `state` / `input` / `runtime` / `tree` / `point_page` 直接消费 `comm_opcua::client` 返回的 `BrowseNode`、`PointMetadata`、`MethodArgument`、`PreparedWrite` 等类型，并在状态与命令中保存 `ua::*`；`opcua-client-tui` / `opcua-server-tui` 调用 `comm_tui::runtime::run` 与 `App`。
- **为什么存在问题**：违反 `docs/成熟度与演进路线.md` 第四节的分层建议——应用/界面层不应直接依赖 OPC UA 底层实现。`comm-tui` 名义上是共享 UI 层，却把绑定库类型纳入自身公共契约，任何使用 `comm-tui` 的前端都被迫间接绑定 `open62541 0.12.1`。
- **是否影响实际维护**：目前能正常编译并通过测试，不影响现有功能；但一旦升级/替换 open62541，或出现第二个前端（如 Electron/Web UI）复用 `comm-tui`，必须同时改动 UI 状态模型、命令枚举和运行循环，而不是只改 `comm-opcua`。这是本次审计确认的最高优先级架构耦合。
- **建议修改方式**：不新建 crate、不引入 trait 抽象；按“最小化改造方案 B”在 `comm-opcua` 增加自有节点引用与会话封装，逐步替换 `comm-tui` 中的 `ua::*` 与 `AsyncClient`，最后从 `comm-tui/Cargo.toml` 删除 `open62541` 依赖。涉及公共 API，需单独确认后实施。

### 问题 2：`comm-opcua::client` 以裸 `AsyncClient` / `Client` 为公共句柄，缺少协议无关的客户端入口

- **文件路径**：`crates/comm-opcua/src/client/connection.rs:12,31,47`；`browse.rs:39,45,106,117`；`read.rs:23,31,68,73`；`write.rs:78,132,141,153`；`attributes.rs:338-395`；`call.rs:199,219`；`subscription.rs:291,553,563,579,1010`；`events.rs:255,292`；`diagnostics.rs:33`；`structure.rs:273,294`；`write_queue.rs:584,840`；`history.rs` 全模块。
- **具体类型或方法**：`connect_checked -> Result<AsyncClient>`、`connect_with_discovery -> Result<(AsyncClient, Option<EndpointInfo>)>`、`connect_sync -> Result<open62541::Client>`；上述所有函数均以 `&AsyncClient` / `&mut Client` 为首参。
- **当前调用关系**：`comm-opcua::managed::run_managed_connection` 与 `client::run::run_client` 在内部创建并持有 `AsyncClient`，对外仅暴露配置/事件/DTO；但 `comm-tui::runtime` 为驱动交互式会话，直接调用 `connect_with_discovery` 获得 `AsyncClient`，再把它传给各项低层函数，并自行执行心跳与断开。
- **为什么存在问题**：所谓“通信服务 API 层已收口到 `comm_opcua::client`”（`docs/成熟度与演进路线.md`）在代码层面只是函数集合的收口，调用者仍必须持有协议库句柄；协议句柄与连接生命周期成为公共契约，任何句柄 API 变化都会外溢。
- **是否影响实际维护**：对 CLI 路径（`managed`/`run_client`）和 Server 无影响；对 `comm-tui` 有直接影响；对 async-opcua 迁移是核心工作量之一（所有低层函数签名都要改）。当前不影响功能。
- **建议修改方式**：在 `comm-opcua::client` 增加薄封装 `ClientHandle`（或 `OpcUaClient`，内部持有 `AsyncClient`），提供 `probe_server_state` / `disconnect` 等会话操作，低层函数逐步改为接收 `&ClientHandle`；旧的 `connect_sync` / `&AsyncClient` 入口可保留给测试过渡。不要做泛型 trait 客户端。

### 问题 3：`MethodCallError` 把 `open62541::Error` 与 `ua::StatusCode` 泄漏到 `comm-tui`

- **文件路径**：`crates/comm-opcua/src/client/call.rs:38-49,65-68`；消费方 `crates/comm-tui/src/runtime.rs:950-960`。
- **具体类型或方法**：`MethodCallError::Rejected { status: ua::StatusCode, failure: MethodCallFailure }`、`MethodCallError::Protocol(#[from] open62541::Error)`、`MethodCallError::status_code() -> Option<ua::StatusCode>`。
- **当前调用关系**：`comm-tui::runtime` 对 `call_method` 的返回值做三路 `match`：`Timeout { timeout }`、`Rejected { status, failure }`、`Protocol(error)`，其中 `status:?` 与 `{error}` 直接依赖 open62541 的 `Debug`/`Display`。
- **为什么存在问题**：错误类型是公共契约，这一枚举把底层协议库错误原样穿透到 UI 层。`comm-tui` 不需要也不应该知道 `open62541::Error` 的具体结构；协议库升级或替换会直接破坏 TUI 的匹配与日志格式。`MethodCallFailure` 本身已是归一化分类，但被 `Rejected.status` 和 `Protocol(Error)` 拖回底层类型。
- **是否影响实际维护**：是。它是当前唯一被实际消费（非仅测试）的跨层错误类型泄漏；替换协议栈时必须同步改 `comm-tui`。
- **建议修改方式**：把 `Rejected` 归一化为 `status_code: u32` + `status_name: String`（沿用 `diagnostics` 的归一化做法）+ `failure: MethodCallFailure`；把 `Protocol` 改为不透明变体（如 `Protocol { message: String }` 或封装 `anyhow::Error`）；`status_code()` 可改为返回 `Option<u32>` 或移除。TUI 只需调整日志输出。涉及公共 API，需随改造 B 一起实施。

### 问题 4：仅内部使用的模块与辅助方法被标为 `pub`

- **文件路径与具体项**：
  - `crates/comm-opcua/src/lib.rs:1` `pub mod authorization`；`authorization.rs:67,127,149,211,223`（`Authorization` 与 4 个接收 `ua::NodeId` 的注册方法）；
  - `crates/comm-opcua/src/lib.rs:4` `pub mod data_source`；`data_source.rs:24,215-224`（`PointDataSource.node_id: ua::NodeId`、`enum_type: Option<CustomDataType>`、`WriteStats`）；
  - `crates/comm-opcua/src/security.rs:114,389,419,549`（`SecurityMode::to_ua`、`load_certificate`、`server_trust_list`、`certificate_verification`）；
  - `crates/comm-opcua/src/reliability.rs:259` `wait_for_reconnection(&open62541::AsyncClient, ...)`；
  - `crates/comm-opcua/src/client/attributes.rs:45` `StructSchema.encoding_id: Option<ua::NodeId>`；`attributes.rs:86` `PointMetadata::format_variant(&ua::Variant)`；
  - `crates/comm-opcua/src/client/events.rs:167` `event_filter_with_min_severity(u16) -> ua::EventFilter`（被 `apps/opcua-server/tests/events.rs:1476` 直接调用）。
- **当前调用关系**：上述前三组仅被 `comm-opcua::server` / `client::connection` / `server::builder` 与 `comm-opcua` 自身单测调用；`format_variant` 仅被 `comm-opcua/src/server/integration_test.rs:2540` 调用；`encoding_id` 仅被 `comm-opcua` 内部（`attributes.rs`、`structure.rs`、`write_queue.rs`）与 `comm-tui/src/input.rs:1291` 的测试字面量使用。
- **为什么存在问题**：它们是协议适配层的内部实现细节，公开后扩大了 `comm-opcua` 的语义版本与迁移契约，也让不相关的 `ua::*` / `Certificate` / `PrivateKey` / `TrustListDataType` 类型出现在 crate 顶层 API 中。并非“因为类型底层所以错误”，而是**没有外部消费者却被公开**。
- **是否影响实际维护**：当前无功能影响；但缩窄可见性后，未来重构这些内部实现无需背负对外兼容负担；同时减少 `docs.rs`/阅读者误以为这些是稳定业务接口的误导。
- **建议修改方式**：按“最小化改造方案 A”收窄为 `pub(crate)`；`StructSchema.encoding_id` 与 `event_filter_with_min_severity` 因 TUI / 集成测试引用，先保留或提供测试辅助入口，不阻塞 A。

### 问题 5：`BrowseNode` 把 `ua::NodeClass` / `NodeId` 直接交给 UI，UI 按协议枚举分支

- **文件路径**：`crates/comm-opcua/src/client/browse.rs:22-26`（`BrowseNode { pub node_id: ua::NodeId, pub node_class: ua::NodeClass, pub data_type: Option<ua::NodeId> }`）；消费方 `crates/comm-tui/src/tree.rs:25-31`。
- **具体类型或方法**：`node.node_class == ua::NodeClass::METHOD` 判断；`data_type_name(v)`。
- **当前调用关系**：`browse_tree_scoped` / `browse_objects_scoped` 返回 `BrowseNode`，`comm-tui::state::Entry` 保存 `node_id` 与 `data_type: String`，`tree.rs` 根据 `ua::NodeClass` 决定是否展示为 Method。
- **为什么存在问题**：展示层直接编码了 OPC UA 的节点类别语义，且 `BrowseNode` 的三个公开字段全部绑定 `ua::*`。替换绑定库时 UI 分支与测试构造都要改。
- **是否影响实际维护**：中等；目前代码清晰、测试充分，不构成当前缺陷，但属于 UI 层与协议类型耦合的具体载体，应与问题 1 一并处理。
- **建议修改方式**：在 `comm-opcua` 中为 `BrowseNode` 提供协议无关的 `NodeClass` 枚举（或最小化的 `is_method: bool` / `is_variable: bool`），`node_id` 改为自有 `NodeRef`，`data_type` 改为自有类型或 `u32`；TUI 只使用自有类型。涉及公共 API，随改造 B 实施。

### 问题 6：`QueuedWrite.write: PreparedWrite` 让写入队列的公共数据模型携带 `ua::DataValue` / `ua::NodeId`

- **文件路径**：`crates/comm-opcua/src/client/write_queue.rs:257-269`（`pub write: PreparedWrite`）、`write.rs:24-27`（`PreparedWrite { pub node_id: ua::NodeId, pub value: ua::DataValue }`）。
- **当前调用关系**：`QueuedWrite` 通过 `to_json` / `from_json` 维护稳定的 `WriteTarget` 身份，但结构体内同时公开 `PreparedWrite` 会话缓存；`comm-tui::state::App.write_queue` 持有 `WriteQueue`，`queued_write()` 等处读取/构造 `PreparedWrite`。
- **为什么存在问题**：队列设计本身明确区分了“跨重启稳定身份”（`WriteTarget` + JSON）与“当前会话快速发送缓存”（`PreparedWrite`），这一设计是正确的；但会话缓存被做成公开字段后，队列对外的类型签名仍然依赖 UA `DataValue`，并且测试需要构造 `ua::DataValue`。这使得业务层若想持有/序列化队列，必须连带理解 UA 值类型。
- **是否影响实际维护**：目前只影响 TUI 与测试，不影响功能；但它是改造 B 中必须一起处理的点，否则 `comm-tui` 去掉 `open62541` 后会卡在 `write_queue` 上。
- **建议修改方式**：把 `write` 字段改为私有，仅提供 `pub(crate)` 访问或通过 `flush_one` / `prepare_replay` 等方法由 `comm-opcua` 内部消费；对外保持 `WriteTarget`、`QueuedWrite` 元数据与 JSON 不变。需与改造 B 一起做，避免破坏 `apps/opcua-server/tests/write_queue.rs` 的接口。

## 6. 潜在维护风险（非当前缺陷）

- **`client/history.rs` 整块是同步原始客户端 API**：17 个 `pub fn`（`history.rs:69-1017`）以 `&mut open62541::Client`、`ua::DateTime`、`ua::EventFilter`、`ua::DataValue`、`ua::StatusCode` 为参数/返回值，内部直接调用 `open62541-sys` FFI。当前只有集成测试消费，`comm-tui` 与 `run_client` 都不使用。若未来切换 async-opcua，这一整块需要重写；当前不建议为它增加抽象，但应保持“仅测试依赖”的状态，避免业务代码开始调用。
- **`open62541-sys` 内部布局与 FFI 依赖**：`server/browse_acl.rs`、`server/lds_server.rs`、`lds.rs`、`rejected.rs`、`server/history.rs`、`client/history.rs`、`client/subscription.rs::transfer_subscriptions`、`server/address_space.rs`、`server/methods.rs` 等直接使用 `open62541_sys`；其中 Browse ACL 包装依赖服务描述表 / `UA_Session` 布局（已在 `docs/成熟度与演进路线.md` 与 TODO T8.2 记录）。升级或替换协议栈时必须按 TODO T8.2 回归 `auth`、`write_queue`、`reconnect`、`browse_acl`。
- **集成测试与协议栈强绑定**：`apps/opcua-server/tests` 中 21 个测试文件直接使用 `open62541` / `open62541_sys`（`hot_reload.rs` 91 处、`lds.rs` 25 处、`common/mod.rs` 23 处、`source.rs` 18 处、`events.rs` 14 处、`history.rs` 12 处、`subscription.rs` 10 处、`reconnect.rs` 5 处等）。作为协议级/白盒测试可以接受，但迁移时需要适配层或重写，尤其 `hot_reload`、`auth` 对内部布局的断言。
- **TUI 自行解析 NodeId 文本格式**：`comm-tui/src/state.rs:95,143` 用 `format!("n={node_id}")` / `parse()`，`point_page.rs:129` 用 `node_id.as_string()`，`runtime.rs:563,1122` 直接构造 `ua::NodeId::string/numeric`。这与 `comm-opcua::node_mapping::identifier_of` 及 `WriteTarget::to_node_id` 形成两处协议标识知识，当前规则简单、无重复 bug，但改造 B 时应把解析/格式化收口到 `comm-opcua`。
- **TUI 运行循环与 `client/run.rs` 职责部分重叠**：`comm-tui::runtime` 自己驱动连接、心跳、断开与会话生命周期（直接操作 `AsyncClient`），而 `comm-opcua::client::run::run_client` 与 `managed::run_managed_connection` 也有各自的会话循环。两者服务对象不同（交互式 TUI vs CLI/多连接），当前可接受；但这是 `comm-tui` 需要 `AsyncClient` 的直接原因，改造 B 可把心跳探测/断开下沉一层。
- **`client/mod.rs` 的扁平 `pub use`**：`client/mod.rs:36-95` 把全部低层函数与 UA 类型化 DTO 直接提到 `comm_opcua::client::*`，可发现性高、迁移时改名成本也高。未来若建立封装，建议新增清晰入口并在一个版本内保留旧路径，而不是再做一次 `client_api` 兼容层。

## 7. 不需要处理的合理设计

- **协议核心与配置/数据源层**：`comm-core`、`comm-config`、`comm-points`、`comm-simulation`、`comm-dtsp-source`、`comm-modbus`、`comm-mqtt` 零 open62541 依赖（源码中仅有注释提及），继续保持。
- **Server 对外入口**：`run_server_with_source`（`server/lifecycle.rs:381`）、`Collector*` / `PointValueSource` 等 trait 由 `comm_core` 定义并在 `server/mod.rs:30-35` 再导出，`LdsServer`（`server/lds_server.rs:167`）字段私有，server 内部模块全部私有。上层业务注入数据源即可，不需要理解 UA 类型。
- **协议无关的会话/诊断/事件 DTO**：`PointUpdate`（`subscription.rs:35`）、`SubscriptionDiagnosticsSnapshot` / `MonitoredItemSnapshot` / `ServerMetrics`（`diagnostics.rs`，状态已归一化为 `u32` + 名称）、`EndpointInfo` / `ResolvedEndpoint`（`discovery.rs`）、`WriteTarget` / `ServerIdentity`（`write_queue.rs:106`）、`ManagedConnection` / `ConnectionEvent` / `run_managed_connection`（`managed.rs:25,42,73`）、`run_client`（`client/run.rs:23`）、LDS/mDNS 报告类型。这些接口保持现状即可。
- **Session 对象隐藏内部句柄**：`SubscriptionSession`、`EventSession` 的字段私有并由 Drop/shutdown 管理生命周期，无公开 `AsyncSubscription` / `MonitoredItemHandle` 字段；不需要修改。
- **适配层内部本来就需要 UA 类型的 helper**：`node_mapping::{identifier_of, NodeMapper}`、`common::conversion::*`、`client::{browse, read, write, call, ...}` 在 `comm-opcua` 内部使用 `NodeId` / `Variant` / `DataValue` 是协议适配职责所在，不应为了“完全消除底层类型”再包一层无意义 newtype。问题在于这些类型越过 crate 边界进入 `comm-tui`，而不是它们存在于适配层。
- **错误擦除的写法**：`classify_write_error(&anyhow::Error)` 只在 `comm-opcua` 内部 downcast 协议错误，公开签名不暴露 `open62541::Error`，可保留。
- **转换实现无重复**：`variant_to_string` 只有 `common/conversion.rs:40` 一处实现，`PointMetadata::format_variant` 委托它；`identifier_of` 只有 `node_mapping.rs:29` 一处，`WriteTarget::from_node_id` 复用；`point_ua_data_type` 只有 `server/values.rs:399` 一处。未发现需要合并的重复协议转换。
- **无异常生命周期约束**：没有公开的借用 UA 句柄、原始 FFI 指针或回调生命周期类型；资源所有权清晰。

## 8. 是否需要 Adapter 与最小化改造方案

**结论：不需要新增通用 Adapter / trait 抽象 / 双协议栈层。** 现有耦合集中在 `comm-opcua::client` 的公开签名与 `comm-tui` 的直接依赖；按“正确性 > 稳定性 > 可维护性 > 抽象完整性”，只在真实泄漏处做针对性收敛。

### 改造 A：收窄仅内部使用的公开面（小、低风险、无行为变化）

| 文件 | 现状 | 建议 |
| --- | --- | --- |
| `crates/comm-opcua/src/lib.rs:1` | `pub mod authorization;` | `pub(crate) mod authorization;` |
| `crates/comm-opcua/src/lib.rs:4` | `pub mod data_source;` | `pub(crate) mod data_source;` |
| `crates/comm-opcua/src/security.rs:114,389,419,549` | 4 个 `pub fn` 返回/接收 UA 类型 | 改为 `pub(crate)` |
| `crates/comm-opcua/src/reliability.rs:259` | `pub async fn wait_for_reconnection(&AsyncClient, ...)` | 改为 `pub(crate)` |
| `crates/comm-opcua/src/client/attributes.rs:86` | `pub fn format_variant(&ua::Variant)` | 改为 `pub(crate)`（仅内部集成测试调用） |

- 调用者核对：全工作区 grep 确认上述 `authorization`、`data_source`、`security` 4 个方法、`wait_for_reconnection`、`format_variant` 在 `comm-opcua` 之外均无引用；`security.rs:590` 的自身单测在 `pub(crate)` 下仍可运行。
- 暂不纳入 A（有外部测试引用）：`StructSchema.encoding_id`（`comm-tui/src/input.rs:1291` 测试字面量）、`event_filter_with_min_severity`（`apps/opcua-server/tests/events.rs:1476`）。
- 风险：仅减少公开项，属于 public API 表面收缩；不改变运行时行为、不调整依赖。仍需单独确认后执行。
- 验收：`cargo fmt --all -- --check`、`cargo check --workspace --all-targets`、`cargo clippy --workspace --all-targets -- -D warnings`、`cargo test --workspace`（预期 832 passed / 0 failed / 8 ignored）。
- 实施记录（2026-12-23，T5.4-A，基于 `8a756bb`）：已完成上述 8 处收窄；`format_variant` 仅被 `#[cfg(test)]` 的内部集成测试使用，额外加 `#[cfg(test)]` 以消除非测试构建的 `dead_code` 警告（满足 `clippy -D warnings`）。验证：`cargo fmt --all -- --check`、`cargo check --workspace --all-targets`、`cargo clippy --workspace --all-targets -- -D warnings` 通过；`cargo test --workspace` **852 passed / 0 failed / 11 ignored**（`/tmp/opcua_t54a_workspace_test.log`）。改造 B 尚未开始，仍待单独确认。

### 改造 B：最小客户端封装 + 移除 `comm-tui` 对 open62541 的直接依赖（中等、公共 API 变更、需确认）

范围只覆盖 `comm-tui` 实际触及的路径，不重做 `client/history.rs` 与 server 内部：

1. **客户端句柄封装**：在 `comm-opcua::client` 增加 `ClientHandle`（内部持有 `AsyncClient`），提供 `probe_server_state()`（封装当前 `ua::NodeId::numeric(0, 2259)` 心跳读）与 `disconnect()`；`connect_checked` / `connect_with_discovery` 返回 `ClientHandle`，各低层客户端函数逐步接收 `&ClientHandle`。过渡期可保留现有 `&AsyncClient` 函数供集成测试使用。
2. **自有节点引用**：在 `comm-opcua` 增加轻量 `NodeRef`（包装 `ua::NodeId`，实现 `Clone`/`Eq`/`Hash`/`Display`/`FromStr` 与 `as_string_id() -> Option<String>`），替换 `comm-tui` 的 `Entry.node_id`、`BrowseRoot::Node`、`PendingCall`/`PendingWrite`、`App.point_names`/`batch_points`、`Command` 中的 `ua::NodeId`，并收口 `point_id_from_node`、`parse_browse_root` 等 TUI 侧文本解析。
3. **节点类别与 Browse 数据**：`BrowseNode` 增加协议无关字段/枚举（如 `NodeClass { Object, Variable, Method, ... }` 或至少 `is_method: bool`），`data_type` 改为自有类型/`u32`；`tree.rs` 不再引用 `ua::NodeClass`。
4. **方法调用边界**：`MethodArgument` 改持 `NodeRef`/自有类型；`MethodCallError` 归一化为 `status_code: u32` + `status_name: String` + `MethodCallFailure` + 不透明协议错误消息；`parse_method_arguments` 返回自有参数值或由 `call_method` 接收文本参数，`PendingCall.values` 不再持 `ua::Variant`。
5. **写入队列边界**：`QueuedWrite.write` 改私有（`pub(crate)` 访问或由 `comm-opcua` 内部重放函数消费），对外保持 `WriteTarget` / JSON 格式兼容。
6. **移除直接依赖**：完成上述后从 `crates/comm-tui/Cargo.toml` 删除 `open62541.workspace = true`；如 `comm-tui` 单测仍需构造 UA 值，可先转为 `[dev-dependencies]`，再逐步用 `comm-opcua` 辅助构造替换。
7. **不改动**：`client/history.rs`、server 内部模块、security/LDS FFI、配置模型、`comm-opcua` 内部原本使用 `ua::*` 的实现。

- 验收建议：`comm-tui` 正常依赖中不再出现 `open62541`（`cargo tree -p comm-tui --depth 1 --edges normal` 不含 `open62541`）；`grep -rn "open62541\|ua::" crates/comm-tui/src` 仅出现在测试或为零；`cargo fmt/check/clippy/test --workspace` 通过且仍为 832 passed / 0 failed / 8 ignored；`opcua-client-tui` / `opcua-server-tui` 手工冒烟连接、读、写、订阅、方法调用、心跳断开行为不变。
- **实施记录（2026-12-23，T5.4-B，基于 `1671f14`，已提交）**：
  1. `comm-opcua/src/client/handle.rs` 新增 `ClientHandle`（私有持有 `AsyncClient`，提供 `probe_server_state()` / `disconnect()`，实现 `Debug` 与过渡期 `Deref<Target = AsyncClient>`）；`connect_checked` / `connect_with_discovery` 返回 `ClientHandle`（`connect_with_discovery` 为 `(ClientHandle, Option<EndpointInfo>)`）。低层客户端函数签名**未整体改动**，仍接受 `&AsyncClient`，TUI 通过 `Deref` 调用；这样避免一次性改动 21 个集成测试与扩大公共 API 面，后续按需迁移。
  2. `comm-opcua/src/client/node_ref.rs` 新增 `NodeRef`（包装 `ua::NodeId`，实现 `Clone`/`Eq`/`Hash`/`Display`/`Debug`/`FromStr`/`From`，提供 `numeric`/`ns0`/`string`/`namespace_index`/`as_string_id`/`to_ua_node_id`/`as_ua_node_id`/`data_type_name` 及过渡期 `Deref`）；TUI 的 `Entry.node_id`、`BrowseRoot::Node`、`PendingCall`/`PendingWrite`、`App.point_names`/`batch_points`、`Command` 全部改为 `NodeRef`，`parse_browse_root` 与 `point_id_from_node` 收口到 `NodeRef` 的 `FromStr` / `as_string_id`。
  3. `BrowseNode` 的 `node_id` 改为 `NodeRef`、`node_class` 改为协议无关 `NodeClass` 枚举（`Object`/`Variable`/`Method`/...，并提供 `is_method()`/`is_variable()`）、`data_type` 改为 `Option<NodeRef>`；`browse_tree` / `browse_tree_scoped` 的根参数接受 `impl Into<NodeRef>`；`tree.rs` 不再引用 `ua::NodeClass`/`data_type_name`。`StructSchema.encoding_id` 同步改为 `Option<NodeRef>`，使 TUI 测试也无需构造 UA 类型。
  4. `MethodArgument.data_type` 改为 `NodeRef`；`MethodCallError::Rejected` 改为 `status_code: u32` + `status_name: String` + `failure: MethodCallFailure`，`Protocol` 改为 `{ message: String }`，`status_code()` 返回 `Option<u32>`；新增 `MethodValues`（`parse_method_arguments` 返回、`PendingCall.values` 持有）与 `MethodOutputs`（`call_method` 返回）包装 `Vec<ua::Variant>`，提供 `len`/`is_empty`/`text` 并实现过渡期 `Deref<[ua::Variant]>`，保持既有测试索引访问兼容；TUI 日志改用 `text()` 与归一化后的 `status_name`/`status_code`。
  5. `QueuedWrite.write` 改为私有字段，同模块内部重放/序列化逻辑不变；`WriteTarget`、JSON 字段与外部 API 保持兼容。
  6. `comm-tui/Cargo.toml` 删除 `open62541.workspace = true`（未保留 dev-dependency），TUI 源码与测试中的 `open62541`/`ua::` 引用全部清零；`unavailable_updates` 与 `points_for_subscription` 改为泛型以兼容 `NodeRef`。
  7. 未改动：`client/history.rs`、server 内部模块、security/LDS FFI、配置模型、`comm-opcua` 内部 `ua::*` 实现。
- **验证结果（T5.4-B）**：`cargo fmt --all -- --check`、`cargo check --workspace --all-targets`、`cargo clippy --workspace --all-targets -- -D warnings` 通过；`cargo test --workspace` **854 passed / 0 failed / 11 ignored**（`/tmp/opcua_t54b_workspace_test.log`，较 A 增加 2 个 `NodeRef` 测试）；`cargo tree -p comm-tui --depth 1 --edges normal` 不含 `open62541`；`grep -rn -E "open62541|\bua::" crates/comm-tui/src crates/comm-tui/Cargo.toml` 无输出。**未做真实终端交互式手工冒烟**（无 TTY 环境）；连接、读写、订阅、方法调用、事件、重连等由全量集成测试覆盖。剩余公共 API 泄漏（`browse_objects` 返回 `ua::NodeId`、`read_*`/`write_*`/`call_method` 等仍直接接受 UA 类型、`resolve_namespace` 等仍接受 `&AsyncClient`）保留为协议适配层过渡接口，等后续第二前端或 async-opcua 立项时再统一迁移，不在本任务内扩大改动。
- **后续实施记录（2026-12-23，低层 `comm-opcua::client` 签名收敛，基于 `22dc398`，已提交）**：
  1. **会话句柄收敛**：connection / attributes / browse / read / write / structure / call / diagnostics / events / subscription / write_queue 的公共入口，以及 `run.rs`、`managed.rs` 内部调用，统一从 `&AsyncClient` 改为 `&ClientHandle`；`ClientHandle` 仅在 `handle.rs` 内部包装 `AsyncClient`，新增 `raw()` 供协议适配层使用，并保留 `from_async` 供自定义 `ClientBuilder` 的协议级测试（`channel_renewal.rs`）；`Deref` 仅供协议级集成测试与内部适配沿用。
  2. **节点引用收敛**：单点参数改为 `impl Into<NodeRef>`，批量参数使用 `for<'a> &'a N: Into<NodeRef>` 泛型以同时兼容 `NodeRef` 与协议测试中的 `ua::NodeId`；`browse_objects*` 返回 `HashMap<String, NodeRef>`，`BatchReadItem.node_id`、`BatchWriteItem.node_id`、`read_data_type`、`WriteTarget::from_node_id` / `to_node_id`、`resolve_replay_target` 改用 `NodeRef`；`NodeRef` 新增 `From<&ua::NodeId>` / `From<&NodeRef>` 与对称 `PartialEq`。
  3. **写入与结构边界**：`PreparedWrite.node_id` / `value` 字段私有化，仅提供 `node_id()` 公开访问器与 `pub(crate)` 写入值访问，`write_queue` 内部重放/序列化保持原样；`structure.rs`、`write.rs`、`attributes.rs` 在边界处将 `NodeRef` 转为内部 UA 引用。
  4. **TUI/调用方同步**：`comm-tui::runtime` 删除 `to_ua_points`、`event_source_ids`、`ua_ids` 等反向转换，直接传递 `NodeRef`；`managed.rs` 点位改为 `Vec<(String, NodeRef)>`，心跳改用 `client.probe_server_state()`；集成测试夹具与辅助函数相应改为 `ClientHandle`/`NodeRef`，协议级断言与原始客户端调用通过 `Deref`/转换兼容。
  5. **刻意保留的协议级边界（不继续包装）**：`connect_sync`、`client/history.rs`、`subscription::transfer_subscriptions` 仍使用同步 `open62541::Client`；`call_method` 参数、`write_values`/`resolve_replay_target` 的写入值、`BatchReadItem.status`/`BatchWriteItem.status`、`write_failure_kind`、`event_filter_with_min_severity` 仍保留 `ua::Variant`/`ua::DataValue`/`ua::StatusCode`/`ua::EventFilter`。这些属于协议适配层的原始值/状态/filter 边界，业务层（TUI）已不再直接依赖；不新增 `ValueRef` 等包装类型。
  6. 未改动：`client/history.rs`、server 内部、security/LDS FFI、配置模型、vendored `open62541`。
- **验证结果（低层签名收敛）**：`cargo fmt --all -- --check`、`cargo check --workspace --all-targets`、`cargo clippy --workspace --all-targets -- -D warnings` 通过；`cargo test --workspace` **854 passed / 0 failed / 11 ignored**（`/tmp/opcua_t54c_workspace_test.log`）；`cargo tree -p comm-tui --depth 1 --edges normal` 不含 `open62541`，`grep -rn -E "open62541|\bua::" crates/comm-tui/src crates/comm-tui/Cargo.toml` 无输出。未执行真实 TTY 交互式手工冒烟。
- 与后续任务的关系：A 可独立执行且不阻塞 T6；B 已完成改造并移除 TUI 直接依赖；低层签名收敛已完成公共业务入口的 `ClientHandle` / `NodeRef` 迁移，保留同步 `Client` 与原始 UA 值边界，后续是否需要进一步包装由第二前端接入或 async-opcua 切换立项决定。

## 9. 对未来 async-opcua 替换的影响分析

| 区域 | 受影响程度 | 说明 |
| --- | --- | --- |
| `comm-core`、`comm-config`、`comm-points`、`comm-simulation`、`comm-dtsp-source`、`comm-modbus`、`comm-mqtt` | 无 | 无 open62541 依赖；点位模型、质量、时间语义、配置、采集/桥接逻辑可原样保留 |
| 四个 app 的 `src/` | 无 | 不直接引用 open62541，只依赖配置/`comm_opcua` 公共入口/`comm_tui` |
| `comm-opcua::server` 对外接口与纯数据 DTO（`run_server_with_source`、Collector traits、`LdsServer`、`ServerMetrics`、`SubscriptionDiagnosticsSnapshot`、`PointUpdate`、`WriteTarget`、`EndpointInfo`、`ResolvedEndpoint` 等） | 无 / 低 | 公共签名不含 UA 类型；迁移时只需保持这些契约/语义，内部可重写 |
| `comm-opcua::client` 低层模块（connection、browse、attributes、read、write、call、events、subscription、diagnostics、structure、write_queue、history） | **高（重写）** | 公共业务入口已统一为 `&ClientHandle` / `NodeRef`，内部仍围绕 `AsyncClient` / `ua::*` 实现；`history` 与 `transfer_subscriptions` 直接使用同步 `Client`（`history` 还调用 `open62541-sys`）；切换时仍是主要工作量 |
| `comm-opcua::server` 内部（address_space、hot_update、node_registry、methods、events、history、values、diagnostics、builder、lifecycle、browse_acl、service_hook） | **高（重写）** | 依赖 open62541 回调/服务钩子/DataSource/AddressSpace API；`browse_acl` 依赖 `open62541-sys` 内部布局与服务表 |
| `comm-opcua::{authorization, data_source, security, rejected, lds, mdns, node_mapping, common::conversion}` | **中～高（部分重写）** | `Authorization` 实现 AccessControl 回调、`PointDataSource` 实现 DataSource trait、`security` 映射证书/信任列表、`lds`/`rejected` 直接 FFI；`mdns`、`node_mapping` 与 `conversion` 的判定逻辑基本可保留，只替换边界类型 |
| `comm-tui`（`runtime`、`state`、`input`、`tree`、`point_page`） | **无直接依赖（改造 B 已完成）** | 源码仅使用 `comm-opcua` 的 `ClientHandle`/`NodeRef`/`NodeClass`/`MethodValues` 等自有类型，`Cargo.toml` 已无 `open62541`；协议栈切换时 UI 状态模型与命令枚举不需同步改写。低层 `comm-opcua::client` 函数仍可能透传 UA 类型，但调用点通过 `Deref` 过渡，后续收敛低层签名不会反向影响 TUI 业务状态。 |
| `crates/open62541`（vendored 0.12.1 补丁） | **高（丢弃/等价实现）** | `application_uri`、`SetMonitoringMode`、事件回调等本地补丁需在 async-opcua 中找等价 API 或重写；这是切换的隐性成本 |
| 集成测试（`apps/opcua-server/tests` 21 个文件） | **中～高** | 直接使用 `open62541`/`-sys` 构造原始客户端、断言状态码/服务编码/内部布局；`hot_reload.rs`、`auth.rs`、`lds.rs`、`events.rs` 依赖最深，需要测试适配层或重写 |
| 已有协议无关资产（`managed::run_managed_connection`、`ConnectionEvent`、`SubscriptionSession` 封装、诊断归一化、`WriteTarget` JSON 身份） | 低 | 这些设计可作为迁移时的稳定业务边界保留 |

**需要隔离的关键类型**（跨 crate 边界前应收敛）：`AsyncClient`、`open62541::Client`、`ua::NodeId`、`ua::Variant`、`ua::DataValue`、`ua::StatusCode`、`ua::NodeClass`、`ua::EventFilter`、`ua::DateTime`、`open62541::Error`、`open62541::{Certificate, PrivateKey}`、`ua::TrustListDataType`、`ua::CertificateVerification`、`CustomDataType`。T5.4-B 后 `comm-tui` 已不再直接接触这些类型；后续低层签名收敛已把 `comm-opcua::client` 公共业务入口迁移为 `ClientHandle` / `NodeRef`，仍保留同步 `Client` 与原始 `ua::Variant`/`DataValue`/`StatusCode`/`EventFilter` 值边界，迁移时按调用方逐项处理。

**切换主要工作量**集中在 `comm-opcua` 协议适配层本身（server 内部实现、ACL/历史/LDS 的 FFI、客户端低层接口）与测试适配；上层业务核心、配置、数据源、Server 公共入口、Client DTO/托管连接设计已具备协议无关性，不需要重写。T5.4-B 已把 `comm-tui` 的直接依赖移除，后续立项 async-opcua 评估时可避免 UI 层同步改写，而不是现在提前构建双协议栈。

## 10. 验证记录与未覆盖范围

- **仓库状态**（审计起点）：`git status --short --branch` → `## main...origin/main`，工作区干净；HEAD `094c200098d5e1398ff9e5de142f83ad87896813`；`feat/reliability-hardening` 与 `main` 指向同一提交。
- **环境**：macOS 27.3（arm64），rustc 1.100.1，cargo 1.100.1。
- **命令与结果**：
  - `cargo fmt --all -- --check` → 通过；
  - `cargo check --workspace --all-targets` → 通过；
  - `cargo test --workspace` → **832 passed / 0 failed / 8 ignored**（48 个测试二进制/文档测试汇总，日志 `/tmp/opcua_t53_workspace.log`）。
- **T5.4 实施后验证**（2026-12-23，T5.4-B 已提交）：`cargo fmt --all -- --check`、`cargo check --workspace --all-targets`、`cargo clippy --workspace --all-targets -- -D warnings` 通过；`cargo test --workspace` → **854 passed / 0 failed / 11 ignored**（日志 `/tmp/opcua_t54b_workspace_test.log`）；`cargo tree -p comm-tui --depth 1 --edges normal` 不含 `open62541`。
- **T5.4 后续低层签名收敛验证**（2026-12-23，基于 `22dc398`，已提交）：`cargo fmt --all -- --check`、`cargo check --workspace --all-targets`、`cargo clippy --workspace --all-targets -- -D warnings` 通过；`cargo test --workspace` → **854 passed / 0 failed / 11 ignored**（日志 `/tmp/opcua_t54c_workspace_test.log`）。
- **未覆盖 / 外部待确认**（沿用 TODO 的 `[?]`，不因本次审计改变状态）：
  - UaExpert 对 Browse/BrowseNext 权限行为的手工验证；
  - 真实 DTSP 环境的数据契约、集成验收与类型样本；
  - Client/TUI 是否需要同步服务端逐点陈旧阈值；
  - 本次未执行 async-opcua 实际替换试验，替换影响为基于当前代码结构和公开签名的静态评估。
- **本次改动范围**：仅新增本审计报告并更新 `TODO.md` 与本目录索引，不修改任何 Rust/Cargo 文件；因此未新增或删除测试，测试基线即当前 HEAD 的实测结果。