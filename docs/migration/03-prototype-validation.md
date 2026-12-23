# 03 · 最小原型验证（async-opcua 0.20.1 + Tokio）

- 验证日期：2026-12-23
- 环境：macOS（Apple Silicon），`rustc 1.100.1`，Tokio multi-thread runtime
- 原型位置：`prototypes/async_opcua_probe`（独立 Cargo workspace，不加入根 workspace，不引入到现有 crate 构建；`Cargo.toml` 内含 `[workspace]`）
- 依赖：`async-opcua = "=0.20.1" features=["all"]`、`tokio 1`（rt-multi-thread/macros/net/time/signal/sync）、`tokio-util 0.7`、`anyhow`、`async-trait`、`tracing`
- 第三方互操作：Python `asyncua 3.0.1`（临时 venv `/tmp/ua_interop_venv` 安装，未写入仓库依赖）

## 1. 原型目标与实现

| 验证项 | 实现位置 | 说明 |
| --- | --- | --- |
| async-opcua Server 启动 | `src/server.rs::RunningProbeServer::start` | `ServerBuilder::new()` → 应用名/URI、`create_sample_keypair(true)`、`pki_dir`、`certificate_path`、`private_key_path`、`check_cert_time(true)`、`trust_client_certs(false)`、`DefaultAuthenticator`、None + Basic256Sha256 双端点、`discovery_urls`、`token(CancellationToken)`、`with_node_manager` → `build()` → `tokio::spawn(server.run_with(listener))`（`TcpListener` 绑定 `127.0.0.1:0` 动态端口） |
| Namespace | `server.rs::ProbeNodeManagerBuilder::build` / `namespaces()` | 注册 `urn:opcua-lab:probe`，通过 `TypeTree::namespaces_mut().add_namespace` + `address_space.add_namespace`；`ServerHandle::get_namespace_index` 解析 |
| Object | `server.rs::RunningProbeServer::start` | `ObjectBuilder::new(ns:1000, "Probe", "Probe").organized_by(ObjectsFolder).insert(address_space)` |
| Variable | 同上 | `Value`（Double，可读写）、`ReadOnly`（Int32，只读）、`Counter`（Int64，服务端周期更新），均 `BaseDataVariableType`，`component_of(Probe)` |
| 自定义数据源与写入验证 | `ProbeNodeManagerImpl`（`InMemoryNodeManagerImpl`） | `read_values` 返回外部 `Arc<Mutex<f64>>`/`Arc<AtomicI64>` 状态并带 SourceTimestamp/ServerTimestamp/StatusCode；`write` 先调用 `AddressSpace::validate_node_write`（AccessLevel/UserAccessLevel/DataType），再做范围 0..=100 校验、只读节点拒绝、未知节点 `BadNodeIdUnknown`，成功后 `context.subscriptions.notify_data_change` 推送订阅；`create_value_monitored_items` 返回初始值 |
| async-opcua Client 连接 | `src/client.rs::ProbeClient::connect` | `ClientBuilder`（名称/URI、sample keypair、pki_dir、`trust_server_certs(false)`、`verify_server_certs(true)`、retry/timeout）→ `connect_to_matching_endpoint((url, policy, mode, Anonymous), IdentityToken)` → 将 `SessionEventLoop` 作为独立 Tokio 任务 `run()` → 等待 `session.wait_for_connection()`（5s 超时） |
| Browse | `ProbeClient::browse_children` | 使用 `Session::browse`（HierarchicalReferences, include_subtypes, max 100）递归一层；检查 Objects → Probe、Probe → Value/ReadOnly/Counter |
| Read / 读多节点 | `ProbeClient::read_value` + `Session::read` | 单点 DataValue 校验值+状态；多节点一次 Read 返回 3 项且类型/值正确 |
| Write | `ProbeClient::write_double` + `Session::write` | 正常写入后回读；错误用例：只读 `BadNotWritable`、类型不匹配 `BadTypeMismatch`、越界 `BadOutOfRange`、未知节点 `BadNodeIdUnknown` |
| Subscription / MonitoredItem | `ProbeClient::subscribe` | `Session::create_subscription(100ms, lifetime=100, keep_alive=20, max_notif=1000, priority=0, publishing_enabled=true, ChannelCallbacks)`，回调通过 `mpsc::Sender::try_send` 投递有界 channel；`create_monitored_items` 监控 Value + Counter；客户端写入 Value 后收到数据变化通知；服务端 `data_notifier().notify` 周期更新 Counter，客户端收到 ≥2 次推送 |
| 断开连接 / 资源释放 | `ProbeClient::disconnect`、`RunningProbeServer::shutdown` | `Session::disconnect().await` 后取消事件循环任务；服务端 `CancellationToken::cancel()` 后等待 `server_task`（3s 超时）与 ticker 任务退出；随后重新 `TcpListener::bind` 同一端口成功，证明监听端口/后台任务已释放 |
| 安全连接 | `ProbeClient::connect` + `server.rs` | `Basic256Sha256` + `SignAndEncrypt`；服务端仅配置 `probe`/`secret` 用户名令牌（该端点不声明匿名）；客户端/服务端均显式信任对方证书（按 `CertificateStore::cert_file_name` 规范文件名放入 `trusted/`）；验证：未信任服务器证书被拒、显式信任后连接+读+写成功、错误密码被拒、安全端点匿名被拒 |
| 异常处理 | 上述错误用例 | 见自测输出；所有失败断言均在 `report.check` 中显式输出，不吞错 |
| 第三方互操作 | `interop/asyncua_server.py`、`interop/asyncua_client.py`、`main.rs -- interop-client` | 双向验证（详见 §3） |

`RunningProbeServer` 另外在 `shutdown` 前解析端口并验证可重新 bind；`ProbeClient::connect` 在 5s 内未达到连接状态时返回错误并中止事件循环任务（避免后台任务泄漏）。

## 2. 自测结果（async-opcua Client ↔ async-opcua Server）

执行命令：

```bash
cd prototypes/async_opcua_probe
cargo run
```

实际输出（23 项全部通过）：

```text
server endpoint: opc.tcp://127.0.0.1:59455/
[PASS] connect_plain: endpoint=opc.tcp://127.0.0.1:59455/
[PASS] browse_objects: children=4
[PASS] browse_probe_object: children=["ReadOnly", "Counter", "Value"]
[PASS] read_value: value=Some(Double(25.0)) status=Good (0)
[PASS] read_multi: len=3 first=Some(Double(25.0))
[PASS] write_value: status=Good readback=Some(Double(42.5))
[PASS] create_subscription: sub_id=1 item_statuses=[Good (0), Good (0)]
[PASS] write_for_subscription: status=Good
[PASS] monitored_item_datachange: value_notification_received=true
[PASS] monitored_item_server_push: counter_updates=2
[PASS] write_readonly_rejected: status=BadNotWritable
[PASS] write_type_mismatch_rejected: status=[BadTypeMismatch (...)]
[PASS] write_out_of_range_rejected: status=BadOutOfRange
[PASS] write_unknown_node_rejected: status=BadNodeIdUnknown
[PASS] read_unknown_node_rejected: status=BadNodeIdUnknown (...)
[PASS] disconnect: session closed
[PASS] secure_untrusted_server_cert_rejected: result=rejected
[PASS] secure_connect_and_read: policy=Basic256Sha256 mode=SignAndEncrypt value=Some(Double(55.25))
[PASS] secure_write: status=Good
[PASS] username_wrong_password_rejected: result=rejected
[PASS] anonymous_on_secure_endpoint_rejected: result=rejected
[PASS] server_shutdown: cancellation token + server task joined
[PASS] server_port_released: rebind_port_59455=true

probe summary: 23 checks, 23 passed, 0 failed
```

关键日志（证明拒绝路径是真实的证书/认证错误，而不是伪造成功）：

- 未信任服务器证书：`Rejected server certificate in create session response: BadCertificateUntrusted: Certificate CN_async-opcua_Probe_Server [ce117c…].der is unknown and untrusted`
- 错误密码：`opcua_server::authenticator: Cannot authenticate "probe", password is invalid` → `BadIdentityTokenRejected`
- 未信任服务器证书/拒绝目录优先级：证书被拒后进入 `rejected/`，后续同名证书即使复制到 `trusted/` 也会被 `rejected` 优先拒绝（原型通过使用独立 PKI 目录 + 预置 canonical 文件规避，并记录为设计约束）。

## 3. 第三方互操作测试（Python asyncua 3.0.1）

### 3.1 async-opcua Client → asyncua Server

```bash
/tmp/ua_interop_venv/bin/python interop/asyncua_server.py 48420 &   # Partner/Value Double 12.5, Counter Int32 周期更新
cargo run -- interop-client opc.tcp://127.0.0.1:48420/
```

实际输出：

```text
INTEROP_CLIENT_OK value_before=Some(Double(12.5)) value_after=Some(Double(33.25)) counter_updates=[Some(Int32(9)), Some(Int32(10))] sub_id=78
```

验证了：Browse（Objects → Partner → Value/Counter）、Read、Write、回读一致、MonitoredItem 订阅接收第三方服务端周期更新。

### 3.2 asyncua Client → async-opcua Server

```bash
cargo run -- serve &   # 监听 127.0.0.1:48410
/tmp/ua_interop_venv/bin/python interop/asyncua_client.py opc.tcp://127.0.0.1:48410/
```

实际输出：

```text
Requested session timeout to be 3600000ms, got 60000ms instead
ASYNCUA_READONLY_REJECTED The access level does not allow writing to the Node.(BadNotWritable)
ASYNCUA_CLIENT_OK value_before=25.0 value_after=77.7 counter_updates=[5, 6]
```

验证了：第三方客户端连接、递归 Browse 找到 Probe/Value/Counter/ReadOnly、Read（25.0）、Write（77.7）并回读、只读节点写入被拒（`BadNotWritable`）、订阅 Counter 收到服务端推送。

### 3.3 互操作结论

- async-opcua 0.20.1 的 Client 与 Server 均能与 Python asyncua 3.0.1 完成标准 OPC UA TCP 二进制协议互通（None 安全策略 + 匿名）。
- 这不等同于 OPC Foundation CTT 认证；安全策略矩阵（Aes128/Aes256）、X.509 用户令牌、历史/事件/方法等高级服务的第三方互操作尚未验证。
- 原型阶段未进行第三方工具 UaExpert/Prosy（本环境无 GUI/许可工具）；用 asyncua 作为可自动化的第三方实现对等验证。

## 4. 原型阶段发现的问题与架构结论

1. **EventLoop 必须显式驱动并观测**：`connect_to_matching_endpoint` 返回不代表已连接；必须用 `SessionEventLoop::enter()` 流或 `wait_for_connection()` + 状态事件判断成功/失败，并把 `SessionPollResult::{ConnectionLost, ReconnectFailed, Reconnected, BeginConnect, FinishedDisconnect}` 映射到业务的 `ConnectionState`/`CommunicationEvent`。禁止 `spawn` 后丢弃 JoinHandle（否则任务泄漏、错误不可见）。
2. **自定义 NodeManager 可直接承载 PointStore 业务模型**：外部 `Arc` 状态 + `read_values`/`write`/`create_value_monitored_items` + `notify_data_change` 路径可行；写入校验可用 `AddressSpace::validate_node_write` 覆盖 AccessLevel/UserAccessLevel/DataType，业务范围校验在 NodeManager 写回调中完成。
3. **服务端推送通知**：`ServerHandle::subscriptions().data_notifier()`（或 `RequestContext.subscriptions`）可对任意节点推送 DataValue 并触发 MonitoredItem；适合 PointStore → AddressSpace 同步。`SimpleNodeManager` 的 SyncSampler 最小 100ms，不适合高频，需推送模型。
4. **安全配置严格化可落地**：关闭 `trust_client_certs` / `trust_server_certs` 后，必须按 `certificate_file_name` 规范显式信任；证书拒绝优先级为 `rejected/` > `trusted/`，拒绝了就必须处理 rejected 文件；`CertificateStore::cert_file_name` 是公共 API，可用于迁移工具。
5. **Tokio 多线程 runtime 直接可用**：Server/Client 均无需 `LocalSet`，事件循环/服务端任务可直接 `tokio::spawn`，取消通过 `CancellationToken`（Server）与任务 abort/drop（Client EventLoop）实现。
6. **测试辅助注意**：进程内动态端口需先 bind `TcpListener` 再 `ServerBuilder::discovery_urls` 写入实际端口；服务端启动后等待极短时间（原型 150ms）让 NodeManager 初始化完成，再执行客户端请求；正式实现应改用显式就绪信号/重试而非 sleep。
7. **原型的边界**：仅验证核心 CRUD + 订阅 + 基础安全 + 互操作；重连/订阅恢复/多实例共享 PointStore/历史/事件/方法/热重载/权限角色/性能均未在本原型中完成端到端验证，列入后续阶段与测试计划。

## 5. 复现说明

```bash
# 自测
cd prototypes/async_opcua_probe && cargo run

# 互操作（需自备 Python 3.10+ 与 asyncua 3.0.1；脚本位于 interop/）
python -m venv /tmp/ua_interop_venv
/tmp/ua_interop_venv/bin/pip install asyncua==3.0.1
/tmp/ua_interop_venv/bin/python interop/asyncua_server.py 48420 &
cargo run -- interop-client opc.tcp://127.0.0.1:48420/
cargo run -- serve &
/tmp/ua_interop_venv/bin/python interop/asyncua_client.py opc.tcp://127.0.0.1:48410/
```

原型验证通过，按计划进入第二阶段（新架构与统一异步生命周期）。