# 07 · 迁移验证与测试报告

- 日期：2026-12-23
- 环境：macOS（Apple Silicon，用户本机），`rustc 1.100.1`，Tokio 运行时；离线依赖缓存
- 分支：`feat/reliability-hardening`，基线 `bed907728a6e5f00aa6248cb6e1916572805229e`（迁移改动已按用户要求分批提交至该分支，未 push）

## 1. 验证命令与结果

| 命令 | 结果 |
| --- | --- |
| `cargo check --workspace --offline` | **通过**（0 error / 0 warning） |
| `cargo test --workspace --offline` | **通过**：`passed=501 failed=0 ignored=2`（31 个 test result 段：含各 crate 单测、集成测试、二进制单测、doc-tests） |
| `cargo clippy --workspace --offline --all-targets -- -D warnings` | **通过**（0 warning / 0 error，严格门禁通过） |
| `cargo fmt --all -- --check` | **通过**（已执行 `cargo fmt --all`） |
| `cargo test -p comm-opcua --offline --lib` | 87 passed / 0 failed |
| `cargo test -p comm-opcua --offline --test async_server_client -- --nocapture` | 1 passed（约 1.3–1.5s） |
| `cargo test -p comm-opcua --offline --test multi_instance_shared_store -- --nocapture` | 1 passed（约 1.8–2.1s） |
| `cargo test -p comm-opcua --offline --test security_username -- --nocapture` | 3 passed（约 7s：用户名认证/错误密码 + viewer/writer 角色读写与订阅权限 + 安全端点匿名会话显式开关） |
| `cargo test -p comm-opcua --offline --test multi_client_concurrent -- --nocapture` | 1 passed（约 1.2s：4 个客户端并发连接/读写/共享订阅推送） |
| `cargo test -p comm-opcua --offline --test network_recovery -- --nocapture` | 1 passed（约 4.3–4.7s：可控 TCP 代理切断连接并短时拒连，验证断线检测、重连与订阅恢复） |
| `cargo check --workspace --all-targets --target x86_64-pc-windows-gnu --offline` | **通过**（Windows GNU 目标交叉编译检查；未在 Windows 运行） |
| Python asyncua 双向互操作（迁移后 `comm-opcua`） | **通过**：① Python asyncua 3.0.1 客户端连接 `examples/interop_server`（读 25.0、写 77.7、只读节点拒绝 `BadNotWritable`、订阅收到 Counter 连续变化）；② `examples/interop_client` 连接 Python asyncua 服务端（读 12.5、写 34.5 并读回、订阅收到 Counter 更新） |
| `grep -rn "open62541" crates apps --exclude-dir=target` | **无输出** |
| `grep -n "open62541" Cargo.lock` | **无输出** |
| 原型 `prototypes/async_opcua_probe` | 既有结果（见 03）：23/23 自测 PASS，Python asyncua 3.0.1 双向互操作通过 |
| 发现能力增量验证（LDS + mDNS，2026-12-24） | `cargo test --workspace --offline` **526 passed / 0 failed / 2 ignored**；`lds_discovery` 3 passed；`opcua-lds` 3 passed；`comm-opcua::mdns` 单测 10 passed；`opcua-lds` + `opcua-server` 注册/查询/注销与 mDNS 跨进程浏览实机冒烟通过，见 §6 |

### 1.1 各包测试明细（来自 `/tmp/opcua_migration_test7.log`）

| 包 | 测试段结果 |
| --- | --- |
| comm-config | 54 passed |
| comm-core | 27 + 11（point_store_test）= 38 passed |
| comm-dtsp-source | 9 passed |
| comm-modbus | 21 + 9（e2e）= 30 passed |
| comm-mqtt | 15 + 8（bridge）= 23 passed |
| comm-opcua | 87（lib）+ 1（async_server_client）+ 1（multi_client_concurrent）+ 1（multi_instance_shared_store）+ 3（security_username）+ 1（reconnect_recovery）+ 1（network_recovery）= 95 passed |
| comm-points | 91 passed |
| comm-simulation | 4 passed |
| comm-tui | 109 passed |
| opcua-client（bin） | 0 tests（编译通过） |
| opcua-client-tui | 21 passed / 1 ignored |
| opcua-server（bin） | 13 passed |
| opcua-server-tui（bin） | 12 passed（新增内置 LDS 配置启动前拒绝测试） |
| doc-tests | 2 passed（comm-modbus 1、comm-mqtt 1），1 ignored（comm-core） |
| **合计** | **501 passed / 0 failed / 2 ignored** |

## 2. 新增端到端集成测试

### 2.1 `crates/comm-opcua/tests/async_server_client.rs`

场景：async-opcua Server 启动（None 端点）→ async-opcua Client 连接 → 动态解析 NamespaceArray（获取主命名空间索引，当前实测 ns=2）→ 读 `temp`（20.5）→ 读元数据 `temp.__meta.Description`（“入口温度”）→ 写 `temp`（42.25）并核对共享 `PointStore` → 写只读 `counter` 返回 Bad 且 store 不变 → 创建订阅并更新 `PointStore`，收到 `PointUpdate`（55.5）→ 读诊断节点 `server_external_writes=1` → `disconnect` + `RunningServer::shutdown`，任务全部退出。

### 2.2 `crates/comm-opcua/tests/multi_instance_shared_store.rs`

场景：两个 `start_server_instance` 共享同一 `PointStore` → 两个 Client 分别连接 → 订阅 B → A 写 77.5：store 更新、B 读到 77.5、B 订阅收到 77.5（Good）→ 外部直接更新 store 为 91.25，B 订阅继续收到更新 → A 诊断 `external_writes=1`、B 诊断 `external_writes=0` → 双端优雅关闭。验证了多实例共享状态与跨实例订阅通知。

### 2.3 `crates/comm-opcua/tests/security_username.rs`

场景 1：生成服务端/客户端自签名证书（SAN 覆盖 endpoint、Application URI）并写入双向 `trust_list` → Server 配置 `Basic256Sha256` / `SignAndEncrypt` + `security.username/password` → Client 带证书/私钥/trust_list + 用户名密码连接成功 → 安全读 20.5、写 63.5 并核对共享 store → 断开并关闭 Server → 使用错误密码再次连接返回 Err。

场景 2（多角色权限）：Server 配置 `users = [viewer/viewer, writer/writer]`（不再配置单 username/password），`temp` 点位 `read_roles = ["viewer", "writer"]`、`write_roles = ["writer"]`，新增 `secret` 点位 `read_roles = ["writer"]`；viewer 连接后可读 `temp` 20.5，但读 `secret` 返回 `BadUserAccessDenied`（且无值）、为 `secret` 创建监控项返回 Err、写 `temp` 99.0 返回 Bad 或错误且 store 仍为 20.5；writer 连接后可读 `temp` 与 `secret`（99.5）、写 33.5 返回 Good 且 store 更新为 33.5。

场景 3（安全端点匿名会话开关）：`Basic256Sha256` + `SignAndEncrypt`，`allow_none_sessions=false`（默认）时无凭据客户端（带受信客户端证书）连接返回 Err；改为 `allow_none_sessions=true` 后匿名会话可建立，但配置了管理员用户（单 username/password 转为 admin）时匿名令牌有效权限为空：读点位返回 `BadUserAccessDenied`、写返回 `BadUserAccessDenied` 且 store 保持 20.5。

本轮同时修复了自定义 `LabNodeManagerImpl::read_values` 绕过 `effective_user_access_level` 的问题：此前点位值/诊断节点 Value 直接返回，未校验读权限；现对 Value 读取先按节点 AccessLevel + `AuthManager::effective_user_access_level` 校验（失败返回 `BadUserAccessDenied`），非 Value 属性回落到 `AddressSpace::read`，监控项初始读也复用同一校验。

### 2.4 `crates/comm-opcua/tests/reconnect_recovery.rs`

场景：启动 Server 与 `ManagedConnection`（短心跳周期：200ms 间隔 / 300ms 超时 / 2 次失败判定），首次 `Connected` 后更新 PointStore 确认订阅收到 22.5；关闭 Server，等待 1.2s（触发断线检测），在同一端口重启 Server（共享 PointStore）；观察 `Disconnected`/`Recovering` 与第二次 `Connected`（约 6.7s 内完成），随后更新 temp=55.5，重连后的订阅再次收到 `PointUpdate(55.5)`。验证了断线检测、重连/会话重建与订阅恢复路径。

### 2.5 `crates/comm-opcua/tests/network_recovery.rs`

场景：Server 启动后，`ManagedConnection` 经测试内可控 TCP 代理连接。代理按 OPC UA TCP 分块帧做等长端口改写（客户端视角为代理端口，服务端端点校验为服务端端口），使代理可插入在客户端与服务端之间；首次 `Connected` 后更新 `temp=22.5` 并确认订阅收到。随后代理主动断开现有连接并在 900ms 内拒绝新连接（模拟短时网络中断），客户端心跳检测断线并进入 `Recovering`/`Disconnected`；代理恢复后重新建立连接并重激活会话，客户端在宽限窗口内收到第二次 `Connected`。重连后连续写入多个不同数值，直到订阅再次收到任意一个重连后的推送；再写入稳定终值 `88.5`，断言精确收到 `PointUpdate(88.5)`。说明：断线瞬间少量在途通知可能丢失（订阅非持久化语义），测试断言的是重连后的订阅通道恢复与后续值可达；实测会话重激活时 async-opcua 自动调用 `TransferSubscriptions`（同会话返回 Good），无需手工重建订阅。

### 2.6 `crates/comm-opcua/tests/multi_client_concurrent.rs`

场景：None 端点 + 4 个并发客户端任务，各自连接、通过 `resolve_namespace` 解析命名空间、并发读写自己的 `c0..c3` 点位并读回验证；每个客户端同时订阅共享 `temp` 点位，全部就绪后主任务更新 PointStore 为 88.5，4 个订阅均收到 `temp=88.5` 推送，最后各自断开并优雅关闭 Server；核对 store 中 4 个点位均为各客户端写入值。

### 2.7 第三方互操作示例

- `crates/comm-opcua/examples/interop_server.rs`：用 `start_server_instance` 启动本地无安全 Server，提供 `Probe/{Value,Counter,ReadOnly}` 并每 100ms 更新 Counter；Python asyncua 3.0.1 客户端（`prototypes/async_opcua_probe/interop/asyncua_client.py`）连接后读写、只读拒绝、订阅均通过。
- `crates/comm-opcua/examples/interop_client.rs`：用 `ClientHandle` + `browse_objects` + `resolve_namespace` + `SubscriptionSession` 连接 Python asyncua 服务端，读写 `Partner.Value` 并订阅 `Partner.Counter` 收到更新。

### 2.8 `crates/comm-opcua/tests/lds_discovery.rs`（独立标准 LDS）

场景：`comm_opcua::DiscoveryServer`（`apps/opcua-lds` 的协议实现）绑定 `127.0.0.1:0` 启动真实标准 LDS，用 async-opcua Client 与仓库 `lds.rs` 验证：

- `standalone_lds_serves_find_and_register`：FindServers 返回 LDS 自身 → RegisterServer 注册 → FindServers 查到注册项 → FindServersOnNetwork 查到记录 → `query_lds` 汇总 → `is_online=false` 注销后消失。
- `standalone_lds_rejects_empty_server_uri`：空 serverUri 的 RegisterServer 返回 `BadServerUriInvalid`。
- `opcua_lab_server_registers_and_unregisters_with_standalone_lds`：真实 `start_server_instance` 启用 `discovery.lds` 向独立 LDS 注册；停服后 `RunningServer::shutdown` 取消注册任务并发送 `is_online=false`，LDS 目录中该 Server 消失。

## 3. 旧测试处置（诚实说明）

- 基线中 `apps/opcua-server/tests/` 的 **26 个集成测试二进制（约 24k 行）** 直接引用 `open62541::ua::*`、vendored FFI 内部布局（`service_hook`、`browse_acl`、`authorization` 等）及旧同步/回调 API，与 async-opcua 架构不兼容，迁移后无法直接编译。
- 本轮将这些 FFI 专用测试从工作区移除（完整保留在基线提交 `bed9077` 的 Git 历史中），并用新的异步端到端测试覆盖核心路径（读写/只读拒绝/元数据/订阅/诊断/多实例/安全认证）。**没有通过删除或 `#[ignore]` 掩盖失败**：当前工作区所有保留测试 0 failed。
- 下列旧测试域**尚未有等价的新集成测试**，属于迁移后待补验证项（同时其中部分能力在 async-opcua 0.20.1 下未实现或降级，见 08）：
  - `auth` 分页/角色矩阵（仅管理员单用户安全测试已覆盖；多角色节点级读写未做端到端）
  - `write_queue` 持久化/重启重放（已恢复条目/队列 JSON 与 Client TUI 跨进程快照恢复，覆盖单测）
  - `channel_renewal`、高丢包/长时网络分区等更复杂故障注入（基础同端口重启重连已由 `reconnect_recovery.rs` 覆盖，短时网络中断/拒连已由 `network_recovery.rs` 覆盖）
  - `history` 已由 `crates/comm-opcua/tests/history.rs` 恢复原始历史读写、readAtTime、readModified 与 readProcessed 端到端覆盖（时间范围/边界样本/分页延续点/时间戳模式/采样间隔/死区/关闭历史点位与全局开关/updateData 四模式与逐条校验/deleteRawModified/readAtTime 插值与保持与 BadNoData/readModified 分页与 Insert/Replace/Update 类型及 clear_modified 保留 raw/readProcessed Average=2.5、Minimum=1、Maximum=4、Count=4(UInt32) 与单样本 TimeAverage 1005 个 1ms 桶自动分页续读）并由 `server::history` 单测覆盖容量/乱序/保留期/SQLite 配置拒绝/updateData 与区间删除/readAtTime/修改元信息/聚合与 TimeAverage 保持值及分页；`hot_reload` / `views` / `grouping` 在当前版本明确未实现或仅占位；`methods` 已由 `crates/comm-opcua/tests/methods.rs` 重新覆盖（方法签名、固定值/参数调用、UInt32 收窄、数组、枚举、limits/类型/缺参拒绝、订阅通知与诊断计数）并由 `server::auth` 单测覆盖角色策略；`events` 已由 `crates/comm-opcua/tests/events.rs` 重新覆盖（阈值上升沿、事件源发现、客户端 `EventSession`、自定义 EventType 字段、`min_severity` WhereClause、事件历史 `read_event_history` 分页/过滤、`read_event_history_with_filter` 的 `Like` 通配符、`IsNull`、`BitwiseAnd`、`Cast` 过滤与 `delete_event_history` 逐 ID 删除，并由 `server::event_history` 单测覆盖按源容量/保留期/过滤（含 Like 模式/字符类/转义与非法模式、IsNull、BitwiseAnd/BitwiseOr、Cast 值级转换与 ElementOperand 引用以及非法 Cast 拒绝）/分页/删除与 SQLite 事件恢复；`history` 由 `history_sqlite_persists_across_server_restart` 覆盖 SQLite 相对路径解析、服务端重启后 raw/modified 历史恢复，以及 `server::history` 的 SQLite 样本/修改元信息/删除往返、`sqlite_background_writer_flushes_while_store_stays_open` 与 `server::event_history` 的事件自定义字段持久化单测、原 `lds` 用例已由 `crates/comm-opcua/tests/lds_discovery.rs` 以独立标准 LDS 重新覆盖，原 `mdns` 能力已基于 `mdns-sd` 恢复（单测与 `mdns_check` 实机浏览见 §6）
  - `performance` / `stress` / `soak_24h` / `multi_client` / `metrics` / `stale_threshold` / `fault` / `source` / `mapping` / `communication` / `csr_approval` 等（部分客户端映射/证书单元测试保留，但端到端压力/长时间稳定性/性能未重跑）

## 4. 警告与代码质量

- `comm-opcua` 原有 14 个 dead_code/unused 警告已清理：删除未使用的 browse 路径解析 helper、`ua_security_parts`、`PreparedWrite::value`、`LabNodeManagerImpl::namespace_index` 字段、未迁移结构辅助函数；结构体迁移/写范围测试辅助按 `#[cfg(test)]` 保留。
- 同步修复了 workspace 内 clippy 提示（`cmp_owned`、`unnecessary_to_owned`、`clone_on_copy`、`map` 替代 `and_then(Some)`、重复分支、`is_multiple_of`、`items after test module` 等），`cargo clippy --workspace --offline --all-targets -- -D warnings` 通过。
- `cargo fmt --all -- --check` 通过。

## 5. 未执行/未完成的验证项

| 项目 | 状态 |
| --- | --- |
| Windows 构建/测试 | `x86_64-pc-windows-gnu` 目标 `cargo check --workspace --all-targets` 通过（未在 Windows 真机/MSVC 工具链运行测试） |
| Linux x86_64 构建/测试 | 未执行（本机 macOS，无 Linux 目标交叉检查） |
| Docker/CI workflow 实跑 | 未执行；`.github/workflows` 未针对 async-opcua 调整 |
| 性能基准 | 旧 bench/performance 未迁移为正式 criterion 基准；`examples/perf_smoke.rs` 轻量冒烟（1000 点位，本机两次采样）：debug 构建 Server 启动 195–522ms、顺序写 3.6k–4.3k ops/s、顺序读 4.9k–5.2k ops/s、批量写 140k–153k points/s、批量读 187k–192k points/s；release 构建 Server 启动 43–75ms、顺序写 4.95k–5.20k ops/s、顺序读 11.4k–11.6k ops/s、批量写 882k–898k points/s、批量读 1.18M–1.19M points/s。仅单机短时冒烟，无多配置/长稳/与 open62541 对比，不等价于正式基准 |
| 长时间稳定性 / 24h soak | 未执行 |
| OPC UA CTT | 未执行 |
| Python asyncua 与本项目新 `comm-opcua` 互操作 | **已通过双向验证**（`examples/interop_server.rs` 对 asyncua 客户端、`examples/interop_client.rs` 对 asyncua 服务端，见 §2.6） |
| 多角色权限/匿名安全端点端到端 | 多角色 viewer/writer 节点级读/写/监控项权限已覆盖（含无权限点位读取与订阅拒绝）；安全端点匿名会话开关与匿名无节点权限已覆盖 |
| 断线重连/会话恢复/订阅恢复 | 已覆盖：同端口重启 Server 后重连并恢复订阅推送（§2.4）；可控 TCP 代理切断连接并短时拒连后断线检测、重连与订阅恢复（§2.5）；多客户端并发连接/读写/共享订阅推送（§2.6）。未覆盖：channel renewal/高丢包/长时网络分区等更复杂故障注入、压力与长稳 |


## 6. 独立 LDS 与 mDNS 阶段补充验证（2026-12-24）

在完成独立标准 LDS（`apps/opcua-lds` + `comm-opcua::discovery_server` + `LdsRegistration`）并恢复 mDNS 发现（`mdns-sd`）后重新执行全量门禁：

| 命令 | 结果 |
| --- | --- |
| `cargo fmt --all -- --check` | **通过** |
| `cargo clippy --workspace --all-targets --offline -- -D warnings` | **通过**（0 warning / 0 error） |
| `cargo test --workspace --offline` | **通过**：`passed=526 failed=0 ignored=2`（较迁移基线 501 增加 25 个用例：LDS 协议/注册表/服务/注册逻辑单测 + `lds_discovery` 集成测试 3 个 + `opcua-lds` CLI 单测 3 个 + mDNS 单元测试 10 个） |
| `cargo test -p comm-opcua --offline --test lds_discovery` | **3 passed**（约 3.0s） |
| `cargo test -p opcua-lds --offline` | **3 passed**（参数解析/帮助） |
| 实机冒烟：`./target/debug/opcua-lds --config config/lds.toml` + `lds_check` + `SIGTERM` | **通过**：启动日志输出端点 `opc.tcp://127.0.0.1:4840/UADiscovery` 与注册表策略；`lds_check` 列出 LDS 自身（`DTSP Local Discovery Server` / `urn:dtsp:opcua:lds` / policy=None）；`SIGTERM` 后输出“收到停止信号，正在关闭发现服务... / 已停止”，进程 exit 0，4840 端口释放 |
| 实机冒烟：独立 LDS + `opcua-server --profile no_security --source static` | **通过**：LDS 启动后 Server 日志输出“已向 opc.tcp://127.0.0.1:4840 注册 urn:dtsp:opcua:server（opc.tcp://<本机地址>:8850）”；`lds_check` 显示 2 个 Server（LDS 自身 + 业务 Server）且 `FindServersOnNetwork` 有 1 条记录；`SIGTERM` 停业务 Server 后日志输出“已注销 urn:dtsp:opcua:server”，`lds_check` 只剩 LDS 自身且 OnNetwork 0 条；Server 与 LDS 均 exit 0，4840/8850 端口释放 |
| 实机冒烟：Server mDNS 注册 + `mdns_check` 跨进程浏览 | **通过**：`opcua-server --profile no_security --source static` 日志输出 `[mDNS] 已注册 urn-dtsp-opcua-server-8850@<网卡>._opcua-tcp._tcp.local. → opc.tcp://0.0.0.0:8850`；`mdns_check` 约 0.7s 浏览到该实例并 `GetEndpoints` 得到 `policy=None`；停服 Server exit 0 |

覆盖边界（如实记录）：独立 LDS 当前仅提供 SecurityPolicy None / 匿名通道；支持 `GetEndpoints`、`FindServers`、`FindServersOnNetwork`、`RegisterServer`、`RegisterServer2`、`CreateSession`/`ActivateSession`/`CloseSession` 与基础 `Read`，其余服务返回 `BadServiceUnsupported`；注册表按 TTL/容量淘汰。

mDNS 恢复验证（基于 `mdns-sd`）：`comm-opcua` 单测 10 passed / 0 ignored（覆盖实例名清洗、hostname 规范化、通配地址回退、虚拟网卡过滤、TXT `path=/`/`application`、摘要输出等）；`mdns-sd` 在同一进程内同时起注册与浏览两个 `ServiceDaemon` 时互相收不到多播，因此不保留进程内注册↔浏览自检，改为上方跨进程实机冒烟（Server 注册 + `mdns_check` 浏览）；多播被容器/防火墙拦截时注册失败只打日志，不影响 Server 启动。
