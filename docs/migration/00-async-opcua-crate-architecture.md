# 00 · async-opcua Crate 体系与依赖体系审计

- 审计日期：2026-12-23
- 目标版本：`async-opcua = 0.20.1`（crates.io 当前最新稳定发布版；本项目锁定 `=0.20.1`）
- 官方仓库：<https://github.com/freeopcua/async-opcua>
- 许可证：MPL-2.0；最低 Rust 版本 1.85（本项目使用 `rustc 1.100.1` / edition 2024）
- 审计依据：crates.io 发布的 0.20.1 各 crate `Cargo.toml` 与源码（解压于 `/tmp/async_opcua_audit/`）、根目录 `async-opcua-0.20.1/Cargo.toml`、各子 crate `src/lib.rs` 与测试目录。禁止按名称猜 API；下面列出的职责与依赖均来自 0.20.1 实际清单/源码。

## 1. 关键事实

1. **`async-opcua` 是统一入口 crate，lib 名为 `opcua`**。`src/lib.rs` 直接 `pub use` 子 crate：
   - `pub use opcua_client as client;`
   - `pub use opcua_server as server;`
   - `pub use opcua_core as core;`
   - `pub use opcua_crypto as crypto;`
   - `pub use opcua_types as types;`
   - `pub use opcua_nodes as nodes;`（`base-server`/`server` 特性启用）
   - 另有 `opcua_xml as xml`、`opcua_core_namespace as core_namespace`（可选特性）。
2. **本项目只直接依赖统一入口 crate**：
   ```toml
   async-opcua = { version = "=0.20.1", features = ["all"] }
   ```
   其中 `all = ["server", "client"]`，`server = ["base-server", "generated-address-space"]`，`base-server = ["async-opcua-server", "async-opcua-nodes"]`。
   不在 `Cargo.toml` 重复声明 `async-opcua-client/server/types/...`，避免版本漂移和重复依赖；需要类型时通过 `opcua::client::*`、`opcua::types::*` 等统一入口的公开重导出使用。
3. **lib 名不是 `async_opcua`**：Rust 代码使用 `use opcua::...`。
4. 0.20.1 为纯 Rust 协议栈与加密实现（`rsa`、`aes`、`sha2`、`x509-cert` 等），**不再需要 C 编译器/CMake/mbedTLS 构建原生库**。

## 2. Workspace Crate 完整列表（0.20.1 发布体系）

| Crate | 角色 | 关键职责（来自源码/清单） |
| --- | --- | --- |
| `async-opcua` | 统一入口（umbrella） | 按 feature 重导出子 crate，提供 `opcua::client/server/core/crypto/types/nodes` 等统一命名空间；feature：`client`、`server`、`base-server`、`generated-address-space`、`discovery-server-registration`、`json`、`xml`、`all` |
| `async-opcua-client` | 客户端协议栈 | `ClientBuilder`、`Client`、`Session`、`SessionEventLoop`、`SessionRetryPolicy`、订阅/监控项、Browse/Read/Write/Call/TranslateBrowsePaths、证书验证器、客户端重连与会话恢复；依赖 `core`、`crypto`、`nodes`、`types`、`tokio` |
| `async-opcua-server` | 服务端协议栈 | `ServerBuilder`、`Server`、`ServerHandle`、`ServerEndpoint`、`AuthManager`（含 `DefaultAuthenticator`）、`NodeManager`/`InMemoryNodeManager`、`AddressSpace`、`SubscriptionCache`、`RequestContext`；feature `generated-address-space`（默认）、`discovery-server-registration`（可选，依赖 client） |
| `async-opcua-core` | 公共基础设施 | 同步原语封装、编解码/通道/配置工具、运行时事件与错误类型；依赖 `crypto`、`types`、`tokio`、`tokio-util`、`tracing` |
| `async-opcua-core-namespace` | 标准命名空间节点集 | 生成式 ns=0 地址空间数据（`generated-address-space` 使用） |
| `async-opcua-crypto` | 加密与证书 | 纯 Rust 安全策略实现（None/Basic256Sha256/Aes128_Sha256_RsaOaep/Aes256_Sha256_RsaPss 等）、`CertificateStore`、`CertificateValidator`、`X509`/`PrivateKey`/`PublicKey`、`SecurityPolicy`、安全通道加解密；依赖 `types` |
| `async-opcua-nodes` | 节点 API | 节点类型、`NodeManager` 节点构造与地址空间构建辅助、标准节点类型；依赖 `types` |
| `async-opcua-types` | 协议类型与编解码 | `NodeId`/`ExpandedNodeId`、`Variant`/`DataValue`、`StatusCode`、`LocalizedText`、`ExtensionObject`、请求/响应结构、内置 DataType 与 OPC UA 二进制编码；依赖 `macros` |
| `async-opcua-macros` | 过程宏 | 事件/节点/扩展对象等派生宏（`Event`、`EventField` 等） |
| `async-opcua-xml` | XML 编解码（可选） | NodeSet2/XML 支持；仅 `xml` 特性启用，本项目未使用 |

> 未发布的仓库内部测试/工具不在依赖范围内；上表覆盖 0.20.1 发布清单中与本项目相关的全部 crate。`async-opcua-core-namespace`、`async-opcua-macros`、`async-opcua-xml` 在本项目中均为传递依赖，不直接声明。

## 3. Crate 依赖关系图（真实依赖，方向：上层 → 下层）

```mermaid
graph TD
    APP["opcua-lab<br/>comm-opcua"] --> UMB["async-opcua (lib: opcua)<br/>features = all"]
    UMB --> CLIENT["async-opcua-client"]
    UMB --> SERVER["async-opcua-server"]
    UMB --> CORE["async-opcua-core"]
    UMB --> CRYPTO["async-opcua-crypto"]
    UMB --> TYPES["async-opcua-types"]
    UMB --> NODES["async-opcua-nodes"]
    UMB --> MACROS["async-opcua-macros"]
    UMB -. optional xml .-> XML["async-opcua-xml"]
    UMB -. optional server .-> NS["async-opcua-core-namespace"]
    CLIENT --> CORE
    CLIENT --> CRYPTO
    CLIENT --> NODES
    CLIENT --> TYPES
    SERVER --> CORE
    SERVER --> CRYPTO
    SERVER --> NODES
    SERVER --> TYPES
    SERVER -. optional feature .-> CLIENT
    SERVER -. optional .-> NS
    CORE --> CRYPTO
    CORE --> TYPES
    CRYPTO --> TYPES
    NODES --> TYPES
    NODES --> MACROS
    TYPES --> MACROS
```

`comm-opcua` 的 Cargo 依赖仅 `async-opcua` 一个协议库入口；项目自身不直接依赖任何 `async-opcua-*` 子 crate。

## 4. 本项目各层需要的依赖与能力

| 需求 | 上游来源 | 本项目直接依赖 |
| --- | --- | --- |
| Client：连接、会话、Browse/Read/Write、订阅、重连 | `async-opcua-client`（经 `opcua::client`） | `async-opcua`（`all`） |
| Server：Builder、Endpoint、NodeManager、AddressSpace、Auth | `async-opcua-server`（经 `opcua::server`） | `async-opcua`（`all`） |
| 协议类型：NodeId/Variant/DataValue/StatusCode/Date | `async-opcua-types`（经 `opcua::types`） | `async-opcua`（`all`） |
| 加密/证书：SecurityPolicy、X509、CertificateStore/Validator | `async-opcua-crypto`（经 `opcua::crypto`） | `async-opcua`（`all`） |
| 节点构造：ObjectBuilder/VariableBuilder/NodeManager trait | `async-opcua-nodes`（经 `opcua::nodes`） | `async-opcua`（`all`） |
| Tokio 运行时与取消/任务管理 | `tokio`、`tokio-util` | 独立声明（项目通用运行时） |

- 可选功能：`all` 已包含 `client` 与 `server`；未启用 `xml`、`json`、`discovery-server-registration`。如果后续需要 NodeSet2 导入再单独评估开启 `xml`。
- 安全相关依赖：`opcua::crypto` 由 `all` 传递获得，无需单独声明 `async-opcua-crypto`；项目额外使用 `x509-parser` 做证书摘要/SAN/有效期检查（不是协议栈依赖）。

## 5. 公开 API 与内部实现的边界

- 稳定使用面：`opcua::client::{ClientBuilder, Client, Session, SessionEventLoop, MonitoredItem, OnSubscriptionNotification, ClientUserToken, IdentityToken}`、`opcua::server::{ServerBuilder, ServerHandle, ServerEndpoint, AuthManager, NodeManager, InMemoryNodeManager, SubscriptionCache}`、`opcua::types::*`、`opcua::crypto::{SecurityPolicy, MessageSecurityMode, X509, PrivateKey, CertificateStore, CertificateValidator}`。
- 直接使用但需注意版本耦合的 API：`opcua::server::address_space::AccessLevel`、`opcua::server::node_manager::*`、`opcua::server::subscriptions::*`、`opcua::server::authenticator::*` 等（0.20.1 公开导出，但不是长期稳定契约）。
- **不接触内部私有模块/字段**：如 client 的 transport 字段、server 的 session internals；所有对上游的调用集中在 `crates/comm-opcua` 的 `client/`、`server/`、`security.rs`、`lds.rs` 内，TUI/apps 不直接 import `opcua::*` 的会话/节点管理对象。
- 本项目未直接依赖任何子 crate，也未使用 git/patch 依赖；升级版本时只改根 `Cargo.toml` 一处 pin。

## 6. 版本兼容性与风险

- `=0.20.1` 精确锁定，所有子 crate 由入口 crate 统一锁定为 0.20.1，避免混用版本。
- 已知 0.20.1 能力边界（详见 `02-async-opcua-capability-audit.md` 与 `08-final-migration-report.md`）：
  - 服务端不提供内嵌 LDS（`FindServersOnNetwork`/`RegisterServer` 相关服务返回不支持）；标准 LDS 已由独立进程 `opcua-lds` 基于 `opcua::core`/`opcua::types` 公开类型实现（见 `crates/comm-opcua/src/discovery_server/`）；
  - 无 mDNS/DNS-SD 浏览与广告；
  - 无 CRL/OCSP 验证入口；
  - 服务端没有 `certificate_validator` 注入点，仅按 PKI 目录规范文件名匹配信任证书；
  - `SimpleNodeManager` 采样周期下限 100 ms；无热替换 NodeManager API；
  - 默认 `max_monitored_item_queue_size = 10`、`max_subscriptions_per_session = 100`。
- 这些边界在 `comm-opcua` 中以业务 facade 明确降级/报错，不向 TUI 泄漏上游内部类型。

## 7. 需要 opcua-lab 自行实现的能力

1. `ServerShared` + `LabNodeManagerImpl`：把 `comm-core::PointStore`、点位元数据、诊断计数桥接到 async-opcua `NodeManager`/`AddressSpace`，处理外部写入、只读校验、类型校验与订阅通知。
2. `ServerBuilder`/`Server`/`Client`/`Session` 的 Tokio 生命周期封装：`start_server_instance`、`RunningServer::shutdown`、`TaskManager`、`ClientHandle`、`ManagedConnection`。
3. `PointStore` 变化 → `SubscriptionCache::notify_data_change` 的 watcher；Client 订阅回调 → 有界 `PointUpdate` 通道（容量 4096，满时计数丢弃）。
4. 证书生成/轮换/审批/预检工具（保留原有运维工具链，改用 `opcua::crypto` 做密钥匹配/签名验证；服务端 CA 链校验限制见 04）。
5. 业务发现：`lds.rs` 基于 async-opcua Client 实现 `FindServers` / `FindServersOnNetwork` 查询、`query_lds` 与 `register_server`（`LdsRegistration` 周期注册/停服注销）；标准 LDS 服务端由独立 crate `apps/opcua-lds`（`comm-opcua::discovery_server`，复用 `opcua::core`/`opcua::types` 公开类型手工封装 OPC UA TCP）提供；mDNS 广告/浏览基于 `mdns-sd` 恢复（Server 由 `start_server_instance` 注册并持句柄到 `RunningServer` 销毁，Client 用 `browse_mdns` 浏览 + 逐台 `GetEndpoints`）；内嵌 `LdsServer::start` 仍返回 Unsupported，`scan.rs` 保留局域网 TCP+GetEndpoints 探测。
6. 类型/值映射：`comm-opcua::mapping` 与 `node_mapping`（Variant ↔ `PointValue`、DataType/NodeId `Identifier::{Numeric,String,Guid,ByteString}`、StatusCode/时间戳保真）。
7. 事件链路：服务端 `server/events.rs` 用 `SubscriptionCache::notify_events` + `BaseEventType`/自定义 `EventField` 恢复阈值上升沿事件与 `EventNotifier`/自定义 EventType 节点；客户端 `client/events.rs` 用 `EventFilter` + `EventCallback` 实现事件源发现、订阅、自定义字段与 `min_severity` 服务端 WhereClause。事件历史、热更新仍未迁移。
8. 方法服务端已迁移：`server/methods.rs` 用 `MethodBuilder` 注册 Method 与 InputArguments/OutputArguments 属性节点，`LabNodeManagerImpl::call` 执行固定值/输入参数写 `PointStore` 并通知订阅，`LabAuthManager::is_user_executable` 做角色授权；测试 `crates/comm-opcua/tests/methods.rs` 与 `server::auth` 单测覆盖。
9. 未迁移/明确未实现的上游缺失能力：结构体字段写入、历史/事件历史、热更新等，见 08 最终报告“未实现清单”。
