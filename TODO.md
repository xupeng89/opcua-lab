# OPC UA Lab — TODO

> 本清单以 `main` 分支当前代码与 `docs/opcua_能力补全计划.md`、`docs/成熟度与演进路线.md`、`docs/CI-与性能基准.md` 为基准整理。
>
> **目标不是补齐 OPC UA 全部规范，而是把当前 OPC UA DA + 常用服务子集做成可长期运行、可集成 DTSP 的通信组件。**
>
> 状态标记：`[ ]` 未开始 · `[x]` 已完成 · `[~]` 进行中 · `[?]` 需要业务决策  
> 优先级：`P0` 正确性/安全边界 · `P1` 业务集成 · `P2` 稳定性/性能 · `P3` 交付运维

## 当前基线

- 当前主分支：`main`
- 工作区已有：`comm-core`、`comm-config`、`comm-points`、`comm-opcua`、`comm-mqtt`、`comm-modbus`、`comm-simulation`、`comm-tui`。
- 已实现：OPC UA Server/Client、Browse/Read/Write、Subscription、重连、写入队列、认证与 ACL、Methods、Events、History、LDS/mDNS、运行时 NodeManagement 增量热更新、MQTT/Modbus 适配、Server/Client TUI。
- 最近一次本机回归基线（T0.1，2026-12-21，macOS 27.3 arm64 / rustc 1.100.1 / commit `8e95508` + 工作区 T0.1 lint/格式修复）：`cargo test --workspace` 为 **766 passed / 0 failed / 7 ignored**。这不是对之后每次提交的保证；开始新任务前应重新运行基线。
- 本清单不把已经落地的 FreshnessPolicy、CollectorSource 框架、MultiSource、MQTT/Modbus 适配、订阅统计、点位热更新再次列为待开发项。

## 0. 开工前：确认当前基线

- [x] **T0.1 重新运行格式、静态检查和全量测试**
    - 位置：整个 workspace。
    - 执行：
        ```bash
        cargo fmt --all --check
        cargo clippy --workspace --all-targets -- -D warnings
        cargo build --workspace --all-targets
        cargo test --workspace
        ```
    - 验收：
        - 四条命令全部成功。
        - 记录测试总数、passed/failed/ignored、运行平台、Rust 版本和 commit SHA。
        - 如果当前基线失败，先修复或单独记录已有失败，不要把失败归因于后续任务。
    - 基线记录（2026-12-21，已审核通过）：
        - 环境：macOS 27.3（arm64），rustc 1.100.1 / cargo 1.100.1，基线 commit `8e95508`，工作区另含本次 T0.1 修复（未提交）。
        - 初次基线失败：`cargo fmt --all --check` 报 `crates/comm-core/tests/point_store_test.rs` 两处格式差异；`cargo clippy --workspace --all-targets -- -D warnings` 报 7 处 lint（`comm-opcua/src/server/address_space.rs` 3 处：`type_complexity`、`too_many_arguments`、`collapsible_if`；`comm-opcua/src/server/values.rs` 1 处：`match_like_matches_macro`；`apps/opcua-server/tests/mapping.rs` 1 处：`len_zero`；`apps/opcua-server/tests/hot_reload.rs` 2 处：`needless_borrows_for_generic_args`、`no_effect_replace`）；`cargo build --workspace --all-targets` 通过；`cargo test --workspace` 两次分别失败于 `opcua-server --test hot_reload` 的 `inherited_event_type_hot_reloads_incrementally`（5s 事件等待超时）与 `opcua-server --test history` 的 `history_read_processed_honors_sloped_extrapolation`（30s 连接等待超时，`BadConnectionRejected`），两条用例单独重跑及所属测试目标整跑均通过（并发负载下的偶发失败，单独记录，未改动测试断言）。
        - 修复后复跑：`cargo fmt --all --check` 通过；`cargo clippy --workspace --all-targets -- -D warnings` 通过；`cargo build --workspace --all-targets` 通过；`cargo test --workspace` 通过：**766 passed / 0 failed / 7 ignored**（36 个测试二进制 + 8 个 doc-test 目标，耗时 4m27s）。

- [x] **T0.2 建立任务分支**
    - 执行：
        ```bash
        git switch main
        git pull --ff-only
        git switch -c feat/reliability-hardening
        ```
    - 验收：后续 P0 改动不直接堆在 `main` 上；每个任务独立提交，便于回滚和审查。
    - 执行记录（2026-12-21，已审核通过）：`git switch main` 时已在 `main`；`git pull --ff-only` 输出 `Already up to date.`；`git switch -c feat/reliability-hardening` 创建并切换到新分支成功，HEAD 为 `b2321ce`（已包含 T0.1 提交）。

---

## 1. P0 — 客户端写入队列跨服务端重启恢复

**现状与问题**

当前队列位于 `crates/comm-opcua/src/client/write_queue.rs`。`PreparedWrite` 保存的是已经解析的 `NodeId`。同一 Server 进程内断线重连可继续补发；如果 Server 重启后 NamespaceIndex 发生变化，原 NodeId 可能指向错误节点。当前文档已明确记录此限制。

**涉及代码**

- `crates/comm-opcua/src/client/write.rs`
- `crates/comm-opcua/src/client/write_queue.rs`
- `crates/comm-opcua/src/client/namespace.rs`
- `crates/comm-opcua/src/client/browse.rs`
- `apps/opcua-client-tui/src/`（队列由 TUI App 跨会话持有）
- `apps/opcua-server/tests/write_queue.rs`
- `apps/opcua-server/tests/reconnect.rs`

### T1.1 调整排队数据模型，保存稳定身份而非只保存 NodeId

- [x] 为 `QueuedWrite` 增加可重解析的目标身份：
    - Server 身份：至少记录 endpoint/ApplicationUri（以当前连接配置能稳定取得的字段为准）。
    - 节点身份：优先保存 `namespace_uri + identifier + identifier_type`；若来源是配置点位，再保存业务点位路径/配置 ID。
    - 保留原始 `PreparedWrite` 作为当前会话快速发送缓存，但不能把它作为跨 Server 重启后的唯一依据。
- [x] 为写入条目增加创建时间、入队原因和过期策略；不要无界持久化或无限期重放旧命令。
- [x] 队列条目必须明确区分 `Pending`、`Retryable`、`Rejected`、`Unknown`、`Expired`、`TargetChanged` 等结果语义；可以沿用现有枚举并扩展，不要求机械照搬名称。
- 验收：
    - 序列化/反序列化后仍能恢复稳定节点身份与写入值。
    - 不把超时或通信中断后的 `Unknown` 写入重新标记为可重试。
    - 切换到不同 Server 时旧队列不会被发送到新 Server。
- 实施记录（2026-12-21，已审核通过）：
    - 数据模型：`QueuedWrite` 新增 `ServerIdentity`（endpoint + 可选 Server ApplicationUri）、`WriteTarget`（`namespace_uri` + `identifier_type` + `identifier` + `point_path`）、`reason`、`created_at`、`state`；`write: PreparedWrite` 保留为当前会话快速发送缓存；新增 `WriteQueueState`（`Pending` / `Retryable` / `Rejected` / `Unknown` / `Expired` / `TargetChanged`）。
    - 过期与发送约束：`WriteQueue::with_max_age` 支持配置有效期（默认 `DEFAULT_WRITE_QUEUE_MAX_AGE = 300s`）；`flush_one` 增加 `&ServerIdentity` 参数，发送前丢弃终态、过期、目标 Server 变化（`TargetChanged`）的条目；`Unknown`/超时/拒绝直接 `Dropped`，终态条目不可 `mark_retryable`。TUI 入队时由 `NamespaceScope` 取 namespace URI、点位名作业务点位路径，会话持有 `ServerIdentity`（启用端点发现时取 `EndpointInfo.server_application_uri`）。
    - 序列化：`QueuedWrite::to_json/from_json` 恢复稳定身份、时间、状态、缓存 NodeId 与写入值（Boolean/Int32/UInt32/Int64/Double/String、Double/Int32/Boolean/String 数组、ExtensionObject 结构值）。
    - 修改文件：`crates/comm-opcua/src/client/write_queue.rs`、`crates/comm-opcua/src/client/mod.rs`、`crates/comm-tui/src/runtime.rs`、`apps/opcua-server/tests/write_queue.rs`、`docs/成熟度与演进路线.md`、`TODO.md`。
    - 验证：`cargo fmt --all --check`、`cargo check --workspace`、`cargo clippy --workspace --all-targets -- -D warnings` 全部通过；`cargo test -p comm-opcua --lib write_queue` 10 passed；`cargo test -p opcua-server --test write_queue` 3 passed；`cargo test -p comm-tui` 95 passed；`cargo test --workspace` 通过：**774 passed / 0 failed / 7 ignored**（36 个测试二进制 + 8 个 doc-test，耗时 4m49s）。

### T1.2 重连后重新解析 Namespace 与 NodeId

- [x] 在连接恢复流程中重新读取 NamespaceArray，按 NamespaceUri 获取当前 NamespaceIndex。
- [x] 用稳定节点身份重新构造 NodeId；对配置路径目标，使用现有 `TranslateBrowsePathsToNodeIds` 主路径，必要时回退 Browse。
- [x] 对重新解析出的节点执行一次属性/权限校验，确认目标仍存在、数据类型兼容、当前用户可写。
- [x] 无法唯一解析、目标被删除、数据类型改变或权限不足时，将该条目标记为不可自动发送并显示原因。
- 验收：
    - 测试 Server 重启后故意改变 Namespace 注册顺序，队列仍写入正确点位。
    - 删除目标点位或改变目标类型时，不会误写到其他节点。
    - 重连补发顺序保持 FIFO。
- 实施记录（2026-12-21，已审核通过）：
    - 命名空间重解析：`NamespaceScope` 新增 `index_of(uri)`；`flush_one` 接收每次建连/重连新建的 `NamespaceScope`，按 `WriteTarget.namespace_uri` 取当前索引并用稳定标识符重建 NodeId。
    - 配置路径校验：新增 `resolve_replay_target`；带 `point_path` 的条目先用 `TranslateBrowsePathsToNodeIds` 解析唯一目标，失败时回退 Browse（`browse.rs` 新增内部 `translate_path` / `browse_path`），并要求路径结果与稳定 NodeId 一致；TUI 入队时去掉多命名空间展示键的 `alias#` 前缀，解析时仍兼容旧条目的前缀。
    - 属性/权限校验：一次批量读取 `UserAccessLevel` / `DataType` / `ValueRank`，校验目标存在、当前用户可写、Variant 形态与 ValueRank/DataType 兼容（含自定义枚举与结构编码节点校验）。
    - 安全丢弃：无法唯一解析、目标删除、类型/ValueRank 变化或权限不足时以 `TargetChanged` 出队并在 `reason` 中给出原因；解析超时或连接类错误保留队首等待重试，不丢失 FIFO 顺序。
    - 修改文件：`crates/comm-opcua/src/client/namespace.rs`、`crates/comm-opcua/src/client/browse.rs`、`crates/comm-opcua/src/client/write_queue.rs`、`crates/comm-opcua/src/client/mod.rs`、`crates/comm-opcua/src/server/integration_test.rs`、`crates/comm-tui/src/runtime.rs`、`apps/opcua-server/tests/write_queue.rs`、`docs/成熟度与演进路线.md`、`TODO.md`。
    - 验证：`cargo test -p opcua-server --test write_queue` 7 passed（新增命名空间顺序调换 + FIFO、目标删除、类型改变、权限不足用例）；`cargo test -p comm-opcua --lib translate_and_browse_path_resolve_same_target` 1 passed；`cargo test -p comm-opcua --lib client::write_queue` 10 passed；全量 fmt/check/clippy/workspace 测试结果见审核报告。

### T1.3 明确队列持久化与命令安全策略

- [x] 先实现进程内跨会话恢复；持久化到磁盘作为单独决策，不要未经设计就把控制命令写入普通配置文件。
- [x] 对“非幂等写入”明确策略：默认不自动重放；仅在业务明确允许且可证明安全时启用。
- [x] 队列满、条目过期、Server 身份变化、目标重新解析失败均必须有可见日志/诊断信息。
- 验收：
    - 每种丢弃/阻塞原因均有可定位的日志或 TUI 状态。
    - 队列满时不会静默丢弃。
    - `Unknown` 结果绝不自动重放。
- 实施记录（2026-12-21，已审核通过）：
    - 进程内跨会话恢复：确认队列由 TUI `App` 跨会话持有、仅驻留进程内存；本期不实现磁盘持久化，也不把控制命令写入普通配置文件，该决策已同步到 `docs/成熟度与演进路线.md`。
    - 非幂等策略：`write_queue.rs` 新增 `ReplayPolicy`（`NonIdempotent` 默认 / `Idempotent`），随条目 JSON 序列化；旧 JSON 缺少字段时按非幂等处理。`WriteQueueState` 新增 `NonIdempotent`，`take_sendable` 对未声明幂等的条目直接丢弃并给出原因。TUI 整值写入显式声明 `Idempotent`，结构字段读-改-写写入保持 `NonIdempotent` 并在 `Retryable` 失败时直接记录“不入队补发”日志。
    - 可见日志/诊断：队列满日志补充容量；过期、Server 身份变化、目标重解析失败、拒绝、Unknown、连接阻塞沿用 `WriteQueueOutcome` 的 state + reason 日志；端点切换清空队列保留丢弃数量日志。
    - 修改文件：`crates/comm-opcua/src/client/write_queue.rs`、`crates/comm-opcua/src/client/mod.rs`、`crates/comm-tui/src/runtime.rs`、`apps/opcua-server/tests/write_queue.rs`、`docs/成熟度与演进路线.md`、`TODO.md`。
    - 验证：`cargo test -p comm-opcua --lib client::write_queue` 12 passed（新增默认非幂等丢弃、旧 JSON 默认非幂等用例）；`cargo test -p opcua-server --test write_queue` 8 passed（新增非幂等条目真实 Server 不补发用例）；fmt/check/clippy/workspace 全量结果见审核报告。

### T1.4 增加端到端回归测试

- [x] 扩展 `apps/opcua-server/tests/write_queue.rs`：
    - 同一 Server 断线重连补发。
    - Server 重启且 NamespaceIndex 改变后补发。
    - Server 重启且目标点位删除。
    - 目标数据类型改变。
    - 切换到不同 endpoint。
    - 写请求超时/中途断线，验证 `Unknown` 不重放。
    - 队列容量耗尽与过期。
- 执行：
    ```bash
    cargo test -p opcua-server --test write_queue -- --nocapture
    cargo test -p opcua-server --test reconnect -- --nocapture
    cargo test --workspace
    ```
- 完成标准：以上场景全部通过，并在测试中断言最终目标值，不能只断言队列长度或连接状态。
- 实施记录（2026-12-21，已审核通过）：
    - 场景覆盖：新增 `queued_write_is_replayed_after_same_server_reconnect`（同一 Server 断线后保持队列、重连补发并校验最终值 47.0）；将不同 Server 用例升级为真实双 endpoint 用例 `queued_write_for_other_endpoint_is_not_sent`（断言 `TargetChanged`、丢弃原因含新旧 endpoint、新 endpoint 点位保持 25.0）；新增 `write_timeout_is_unknown_and_not_replayed`（仅停顿 `WriteRequest` 的 TCP 代理触发真实写超时，断言 `Unknown`、队空且仅观察到 1 次 `WriteRequest`，目标值保持 25.0）；新增 `queue_capacity_exhaustion_and_expiration_preserve_target_value`（容量 1 时溢出条目被拒绝、队首写入生效为 51.0，过期条目以 `Expired` 丢弃且目标值保持 51.0）。命名空间重排 FIFO、目标删除、数据类型改变、权限不足继续由既有真实 Server 用例覆盖并断言最终值。
    - 修改文件：`apps/opcua-server/tests/write_queue.rs`、`docs/成熟度与演进路线.md`、`TODO.md`。
    - 验证：`cargo test -p opcua-server --test write_queue -- --nocapture` 11 passed（9.06s）；`cargo test -p opcua-server --test reconnect -- --nocapture` 22 passed（74.91s）；`cargo test --workspace` 786 passed / 0 failed / 7 ignored；`cargo fmt --all --check`、`cargo check --workspace`、`cargo clippy --workspace --all-targets -- -D warnings` 均通过。

---

## 2. P0 — Browse 权限信息泄露边界

**现状与问题**

`crates/comm-opcua/src/client/browse.rs` 的客户端浏览逻辑会检查 `UserAccessLevel`，但这不等于服务端对 Browse 引用进行了权限裁剪。当前能力文档明确指出：受限子节点可能仍通过父节点 Browse 暴露 NodeId/BrowseName。直接 Browse、属性读取和 `TranslateBrowsePaths` 的权限控制已有部分保护，但父节点枚举仍需验证。

**涉及代码**

- `crates/comm-opcua/src/server/address_space.rs`
- `crates/comm-opcua/src/server/node_registry.rs`
- `crates/comm-opcua/src/server/builder.rs`
- `crates/comm-opcua/src/client/browse.rs`
- `apps/opcua-server/tests/`（新增独立 ACL/Browse 集成测试）

### T2.1 固化安全行为测试矩阵

- [x] 创建至少两个用户/角色：允许访问、拒绝访问。
- [x] 建立一个父对象，下面包含公开点位和受限点位。
- [x] 分别验证：
    - Browse 父对象；
    - 直接 Browse 受限节点；
    - Read 受限节点属性和值；
    - TranslateBrowsePaths 查询受限节点；
    - 订阅受限节点；
    - 通过 TUI 节点树浏览。
- 验收：
    - 测试明确区分“节点不可读”和“节点身份不可见”。
    - 记录每个服务实际返回的 StatusCode 与引用内容。
    - 不以客户端过滤结果作为服务端安全验证结论。
- 实施记录（2026-12-21，已审核通过）：
    - 新增 `apps/opcua-server/tests/auth.rs`（2 个真实安全 Server 集成用例）：
      - `acl_service_matrix_distinguishes_unreadable_from_hidden_identity`：使用 `operator`/`viewer` 两角色与公开 `Temperature`/受限 `Pressure` 点位，通过原始 open62541 调用断言并打印父对象 Browse 引用、直接 Browse、6 项属性/值读取、TranslateBrowsePaths、订阅通知的实际 StatusCode。实测 viewer 直接 Browse 为 `BadUserAccessDenied`、属性/值均为 `BadUserAccessDenied`（无 Value）、路径查询受限点位为 `BadNoMatch`（targets 空）、受限订阅首个数据通知为 `BadUserAccessDenied` 且无 Value；父对象 Browse 仍返回受限 `Pressure` 的 NodeId/BrowseName（基线限制，已在注释中标记 T2.2 处理）。
      - `tui_tree_browse_records_restricted_child_behavior`：通过 `browse_tree_scoped` + `comm_tui::tree::flatten` 验证 TUI 节点树数据路径。operator 正常列出 `Process`、`Process.Temperature`、`Process.Pressure`；viewer 当前因父对象暴露 `Pressure` 后读取其 DataType 被拒而整树失败（`DataType 属性没有返回值`），已固化当前基线。
    - 文档：`docs/安全配置与多实例.md` 新增“ACL / Browse 安全行为测试矩阵（T2.1）”表与结论边界，明确“节点不可读”和“节点身份不可见”的区分，并注明服务端结论只取原始服务调用而非客户端过滤。
    - 修改文件：`apps/opcua-server/tests/auth.rs`（新增）、`docs/安全配置与多实例.md`、`TODO.md`。
    - 验证：`cargo test -p opcua-server --test auth -- --nocapture` 2 passed（16.23s）；fmt/check/clippy/workspace 全量结果见审核报告。

### T2.2 选择并实现服务端裁剪方案

- [x] 先确认当前 open62541 版本/绑定是否有可用的 Browse 回调或服务层拦截点。
- [x] 若没有合适的底层钩子，评估在 `comm-opcua` 上层代理 Browse 的可行性；必须覆盖 BrowseNext/ContinuationPoint，不能只裁剪第一页。
- [x] 若无法在当前架构中可靠裁剪，明确记录风险，并将“节点存在性/NodeId 可见性”作为已知安全限制；不要宣称 ACL 已完全隐藏节点。
- [x] 不要为解决单一限制贸然替换整个 open62541 栈；先做最小 PoC 并测量兼容性。
- 验收：
    - 未授权用户通过父对象 Browse 和 BrowseNext 均无法获得受限节点的 NodeId/BrowseName（如果方案目标是隐藏节点）。
    - 授权用户仍能正常浏览、读取、订阅。
    - UaExpert/asyncua 互操作测试行为一致。
- 实施记录（2026-12-21，已审核通过）：
    - 方案：不替换 open62541 栈，也不在客户端做二次裁剪。新增 `crates/comm-opcua/src/server/service_hook.rs` 统一封装 open62541 内部服务描述表 `getServiceDescription` 替换入口（`lds_server.rs` 复用）；新增 `crates/comm-opcua/src/server/browse_acl.rs` 包装 `Browse` / `BrowseNext` 服务回调，在原响应生成后按会话 `allowBrowseNode` 逐条过滤 `UA_BrowseResult.references`（清理被过滤项并紧缩数组），保留分页与 `ContinuationPoint`，因此第一页与续点后续页均裁剪；仅对启用角色授权且带会话上下文的请求生效，安装失败直接拒绝启用授权。
    - 测试：`apps/opcua-server/tests/auth.rs` 更新为裁剪后基线（`acl_service_matrix_denies_access_and_hides_restricted_identity`、`tui_tree_browse_hides_restricted_child`）：viewer 父对象 Browse 仅返回 `Temperature`；新增每页 1 条引用的 Browse/BrowseNext 分页用例，operator（2 页、1 次续点）仍见两节点，viewer（2 页、1 次续点）每页均无 `Pressure`；TUI viewer 树成功且不出现 `Process.Pressure`；直接 Browse、属性读取、TranslateBrowsePaths 与订阅拒绝断言保持通过。
    - 外部互操作：临时 Python 虚拟环境中的 `asyncua 2.2.0` 连接真实安全 Server 验证通过：viewer 普通 Browse 与每页 1 条 BrowseNext（2 页、1 次续点）均只返回 `Temperature`，读取 `Pressure` 返回 `BadUserAccessDenied`；operator 普通 Browse 与 BrowseNext 均返回 `Pressure`、`Temperature`，读取 `Pressure` 为 1.2。`UaExpert` 当前环境未安装，未执行手工点选验证。
    - 文档与注释：`docs/安全配置与多实例.md` 更新矩阵/结论边界/旧限制说明；`docs/成熟度与演进路线.md` 第 4 条更新为已完成服务端裁剪；`authorization.rs` 同步 `allow_browse_node` 注释。
    - 已知技术约束：依赖 open62541-sys 0.6.5 内部服务描述表、`UA_Session` 前缀布局与 DefaultBinary 服务 ID（Browse=527、BrowseNext=533），升级协议栈库需回归 `auth` 分页用例。
    - 修改文件：新增 `crates/comm-opcua/src/server/browse_acl.rs`、`crates/comm-opcua/src/server/service_hook.rs`；修改 `crates/comm-opcua/src/server/mod.rs`、`crates/comm-opcua/src/server/lds_server.rs`、`crates/comm-opcua/src/authorization.rs`、`apps/opcua-server/tests/auth.rs`、`docs/安全配置与多实例.md`、`docs/成熟度与演进路线.md`、`TODO.md`。
    - 验证：`cargo fmt --all --check`、`cargo check --workspace`、`cargo clippy --workspace --all-targets -- -D warnings` 通过；`cargo test -p opcua-server --test auth -- --nocapture` 2 passed（19.85s）；`cargo test --workspace` 788 passed / 0 failed / 7 ignored。完整报告见本轮审核报告。

### T2.3 回归验证

- 执行：
    ```bash
    cargo test -p opcua-server --test auth -- --nocapture
    cargo test -p opcua-server --test interop -- --ignored --nocapture
    cargo test --workspace
    ```
- 完成标准：安全测试矩阵通过；文档准确描述“拒绝读取”与“隐藏节点”之间的差别。
- 实施记录（2026-12-21，已审核通过）：
    - 回归执行：未修改代码、测试或配置，仅按 T2.3 要求执行回归命令并核对文档。
    - `cargo test -p opcua-server --test auth -- --nocapture`：2 passed / 0 failed / 0 ignored（35.64s）；viewer 父对象 Browse 与每页 1 条 BrowseNext 均仅返回 `Temperature`，直接 Browse、6 项属性读取、TranslateBrowsePaths 与订阅通知均按矩阵拒绝；operator 浏览、读取与订阅正常，TUI viewer 树仅含 `Process.Temperature`。
    - `ASYNCUA_PYTHON=/tmp/opcua_interop_venv/bin/python cargo test -p opcua-server --test interop -- --ignored --nocapture`（临时 venv 为 asyncua 2.2.0）：2 passed / 0 failed / 0 ignored（2.08s）；`our_client_against_asyncua_server` 与 `asyncua_client_against_our_server` 通过，输出 `BROWSE_OK`、`READ 25.0`、`WRITE_OK 30.5`、`SUBSCRIBE_OK`、`CLIENT_OK`。
    - `cargo test --workspace`：首次出现 `history_read_processed_average` 的 `server 在 30s 内未变为可连接`（并发启动环境超时；未修改测试或断言）；单独运行 `cargo test -p opcua-server --test history` 为 19 passed / 0 failed（12.00s），随后再次执行 `cargo test --workspace` 为 788 passed / 0 failed / 7 ignored（EXIT 0）。
    - 文档核对：`docs/安全配置与多实例.md` 的矩阵与结论边界已明确区分“节点不可读”（直接 Browse、属性/值读取、路径解析与订阅通知均被拒）与“节点身份不可见”（父对象引用枚举及 BrowseNext 续页均由服务端裁剪）；`docs/成熟度与演进路线.md` 第 4 条已同步服务端裁剪与内部布局依赖。未发现残留“父对象 Browse 仍泄露受限节点”的当前结论；UaExpert 未安装，手工验证仍未执行（已在 T2.2 记录）。
    - 修改文件：`TODO.md`（仅追加 T2.3 实施记录）。

---

## 3. P1 — 将真实 DTSP 数据源接入 CollectorSource

**现状与问题**

数据源抽象已经存在于 `comm-core::source`，`comm-simulation` 已有 `SimulationSource`、`StaticSource`、`CollectorSource`、`MultiSource`。`comm-modbus` 和 `comm-mqtt` 也已具备协议适配能力。当前缺少的是 DTSP 真实运行时数据源适配，而不是再造一套 Source trait。

**涉及代码**

- `crates/comm-core/src/source.rs`
- `crates/comm-simulation/src/lib.rs`
- `crates/comm-points/src/points.rs`
- `crates/comm-points/src/validator.rs`
- `crates/comm-modbus/src/`
- `crates/comm-mqtt/src/`
- `apps/opcua-server/src/main.rs`
- 建议新增：`crates/comm-dtsp-source/`（仅在 DTSP 依赖边界明确后创建）

### T3.1 定义 DTSP 点位映射契约

- [x] 先列出 DTSP 数据模型到 `PointValue` 的映射表：
    - DTSP 点位唯一 ID；
    - OPC UA 点位 ID/路径；
    - 数据类型；
    - 读写权限；
    - 采样周期；
    - 质量码映射；
    - 源时间戳来源；
    - 写入回调/命令下发入口。
- [x] 明确哪些值由 DTSP 仿真核心提供、哪些值允许 OPC UA Client 写回。
- [x] 明确单位、枚举、数组、结构体字段的映射规则。
- 验收：提供一份可评审的映射表和至少 10 个代表性点位样例；没有映射规则前不开始批量接入。
- 实施记录（2026-12-21，已审核通过）：
    - 新增契约文档 `docs/DTSP-点位映射契约.md`：定义 DTSP 数据模型到 `PointValue`/`PointConfig` 的 8 项映射字段、15 个代表性点位映射表（覆盖 Boolean/Int32/Int64/Double/String/Enum/DoubleArray/Int32Array/`struct` 语法糖展开字段/自定义 `structure`）；明确 DTSP 仿真核心为唯一权威来源，`telemetry`/`status` 只读、`setpoint`/`command` 在 `read_write` 且 DTSP 提供写入口时允许 UA 写回（经 `WriteBackQueue` → `apply_write`），写回成功仅表示通信层受理，最终值以 DTSP 下一次权威发布为准。
    - 明确单位（仅 `engineering_unit`/`engineering_unit_id` 元数据，v1 无隐式 scale/offset）、枚举（Int32 码、未知码为 `Bad`、不做 ordinal 假设）、一维数组（固定非空长度，不截断/补零）、`struct` 展开子点位与自定义 `structure` 整值字段规则；明确 Good/Uncertain/Bad 三态映射与源时间戳 `publish_with_time` → `PointUpdateSink` → `PointStore.timestamp` → UA `SourceTimestamp`，无样本时间才回退本地接收时间。
    - 新增可执行校验样例 `docs/dtsp_points_sample.toml`（仅使用当前已有 `points.toml` 字段，15 个展开点位 + `SetValveOpening` Method）；`cargo run -q -p comm-points --example check_points -- docs/dtsp_points_sample.toml` 通过（Object 2 / Variable 15）。
    - 记录 T3.2 前置差距：当前 `CollectorHandle` 仅缓存 `(PointValue, Option<SystemTime>)`、无法表达 `Bad`/`Uncertain`，T3.2 需在不破坏 `publish`/`publish_with_time` 签名的前提下扩展完整样本（质量+时间+值）原子合并；另注明 `[points.dtsp]` 映射配置与 DTSP 真实 ID/质量码/写回调/采样周期均待审核与 DTSP 侧确认，本任务未修改任何 Rust 代码。
    - 修改文件：`TODO.md`、`docs/README.md`（文档索引）、新增 `docs/DTSP-点位映射契约.md`、新增 `docs/dtsp_points_sample.toml`。

### T3.2 实现适配器，不侵入 OPC UA 协议层

- [x] 适配器实现 `PointValueSource`，使用 `CollectorHandle::publish` / `publish_with_time` 推送值。
- [x] 通过 `PointUpdateSink` 写入共享 PointStore；不要让 DTSP 适配器直接操作 `UA_Server`。
- [x] 通过现有 `WriteBackQueue` 或明确的 DTSP 命令接口接收 OPC UA 写入，不在采集回调线程里同步等待长计算。
- [x] 点位配置 generation 变化时重建/刷新映射；删除点位后停止继续发布。
- [x] 采集失败时发布 Bad 质量；恢复后恢复真实质量，不用旧值伪装成新值。
- 验收：
    - 采集线程不被 OPC UA 网络操作阻塞。
    - 高频同点位更新可以合并，内存不会随生产速率无限增长。
    - 热重载后新增、删除、类型变更点位均有明确行为。
    - 每个点位保持单一权威来源；本项目不实现同点位多源仲裁。
- 实施记录（2026-12-21，已审核通过）：
    - 新增独立 Crate `crates/comm-dtsp-source`（仅依赖 `comm-core`/`comm-points`，不修改 `comm-opcua` 协议实现）：`mapping.rs` 按 `PointsConfig` 构建 `dtsp_id ↔ point_id` 映射并校验标量/枚举/数组长度与有限性/Structure 字段顺序、类型和枚举码；`source.rs` 提供 `DtspSource`（实现 `PointValueSource`）、跨线程 `DtspHandle::{publish, publish_with_time, publish_with_quality, publish_bad, stats}`、`DtspWriteHandler::apply_write` 写回边界与统计快照。
    - `comm-core::source` 完整样本合并：`CollectorHandle::publish_sample(point_id, value, quality, source_time)` 以 `PointValueUpdate` 原子合并 `(值, 质量, 源时间)`，保留 `publish`/`publish_with_time` 为 `Good` 包装；`CollectorSource::{drain_pending, discard_pending}` 支持适配器按 generation 取走或丢弃缓存，`run` 直接转发完整样本。
    - `comm-points` 新增 `[points.dtsp] id`（`PointConfig` 与 `StructFieldConfig`，`expand_structs` 复制字段映射）；启动校验拒绝空/NUL/重复 `dtsp.id`，并拒绝 `dtsp` 映射的 `telemetry`/`status` 点位为 `read_write`。`docs/dtsp_points_sample.toml` 为 15 个映射补全 `dtsp` 配置，`check_points` 通过（Object 2 / Variable 15）。
    - 上行：采集回调线程仅做短临界区入队合并，转发循环按节拍经 `PointUpdateSink` 写入共享 `PointStore`，不直接操作 `UA_Server`；非法类型/未知枚举/数组长度或 NaN 校验失败发布 Bad 且不覆盖最近有效值，`publish_bad` 保留最近有效值/源时间并等待新合法样本恢复，内存上限与点位数成正比。
    - 下行：`DtspSource::run` 以 scoped 独立写回线程消费 `WriteBackQueue`，按映射校验 `read_write` 与类型后调用 `DtspWriteHandler`，慢回调不阻塞样本转发；只读/未知/类型不符/旧代次请求丢弃并计数，回调拒绝发布 Bad。
    - 热重载：generation 变化时在映射写锁内 `discard_pending`、重建映射并从 `PointStore` 重置最近有效值缓存；写回线程丢弃旧代次队列后再处理新映射，覆盖新增/删除/类型变更点位行为。
    - 测试：`comm-dtsp-source` 8 个单测、`comm-core` 新增 2 个单测、`comm-points` 新增 2 个单测全部通过；`cargo fmt --all --check`、`cargo check --workspace`、`cargo clippy --workspace --all-targets -- -D warnings` 通过；`cargo test --workspace` 为 39 个测试目标、800 passed / 0 failed / 7 ignored（EXIT 0）。
    - 文档：新增 `docs/DTSP数据源适配器.md`，更新 `docs/DTSP-点位映射契约.md`（状态、2.1/5.4/9 落点）、`docs/README.md`、`docs/点位配置说明.md`、`docs/成熟度与演进路线.md`；真实 DTSP 后端对接与 T3.3 假生产者/OPC UA Client 端到端测试尚未开始。

### T3.3 建立 DTSP 适配器集成测试

- [x] 用 fake DTSP producer 测试正常更新、Bad 质量、源时间戳、断开恢复、写回。
- [x] 增加真实 OPC UA Client 端到端测试：读值、订阅通知、客户端 Write 触发 DTSP 回调。
- [x] 测试热更新时旧映射不再写入新点位。
- 执行：
    ```bash
    cargo test -p opcua-server --test source -- --nocapture
    cargo test -p comm-core
    cargo test --workspace
    ```
- 完成标准：不依赖真实 DTSP 环境也能通过 fake producer 测试；真实 DTSP 环境另做手工验收记录。
- 实施记录（2026-12-21，已审核通过）：
    - 新增 `apps/opcua-server/tests/source.rs` 中 3 个真实进程端到端用例：测试进程以自身为宿主启动子进程（`dtsp_fake_server_process`，`#[ignore]` 入口）运行真实 OPC UA Server + `DtspSource` 适配器，fake DTSP producer 通过外部命令文件调用 `DtspHandle::publish_with_time` / `publish_bad`，写回调通过日志文件与可选 gate 观察/控制。
    - `dtsp_fake_producer_updates_bad_quality_and_recovers`：覆盖正常更新、Read 返回的 Good/Bad 质量与精确 DTSP 源时间戳、真实 `SubscriptionSession` 通知（值/质量/源时间）、断开时保留最近有效值与源时间且质量降为 Bad、新合法样本恢复 Good 与新源时间。
    - `dtsp_client_write_triggers_dtsp_writeback_callback`：真实 OPC UA Client `write_typed_value` 写可写设定值点位，断言 `PointStore` 即时更新、`WriteBackQueue` 经独立写回线程触发 `DtspWriteHandler::apply_write` 且收到 `line1.valve.opening` 与 73.5、DTSP 再次发布权威值 74.25 后 Read 值与源时间戳更新。
    - `dtsp_hot_reload_drops_stale_writeback_and_stops_old_mapping`：用 gate 阻塞首次写回调并保留旧 generation 待写回请求，热重载把 `ValveOpening` 映射从 `line1.valve.old` 改为 `line1.valve.new` 后验证旧代次请求 77 被丢弃且不写往新映射、旧 DTSP ID 样本计入 `dropped_unknown` 且点位保持 77、新 DTSP ID 样本 42 更新点位、后续客户端写入 88 路由到新 DTSP ID。
    - 辅助接线：根 `Cargo.toml` `[workspace.dependencies]` 增加 `comm-dtsp-source`，`apps/opcua-server/Cargo.toml` 的 `[dev-dependencies]` 引用；未修改生产 `opcua-server` 二进制或协议层代码。
    - 文档：更新 `docs/DTSP数据源适配器.md`（T3.3 测试清单与真实 DTSP 手工验收未执行清单）、`docs/DTSP-点位映射契约.md`、`docs/README.md`、`docs/成熟度与演进路线.md`。
    - 验证：`cargo test -p opcua-server --test source -- --nocapture` 5 passed / 0 failed / 1 ignored；DTSP 用例重复运行 5 轮稳定通过；`cargo test -p comm-core`、fmt/check/clippy/workspace 结果见审核报告。真实 DTSP 环境手工验收未执行（本环境无真实 DTSP 后端），未伪造通过记录。

---

## 4. P1 — FreshnessPolicy 的工业时间语义

**现状与问题**

`crates/comm-core/src/point/freshness.rs` 已实现陈旧质量判定；`PointValueUpdate.source_time` 已用于 OPC UA SourceTimestamp。但文档指出，陈旧判定仍主要基于本地接收时间，没有按点位阈值与设备时钟偏差校准。不能简单用设备时间直接替代本地单调时钟，否则设备时钟漂移/回拨会造成错误判定。

### T4.1 明确时间字段语义

- [x] 区分并记录：
    - `source_time`：设备实际采样时刻；
    - `received_at`：本进程收到样本时刻（建议单调时钟用于 elapsed 判定，同时保留 wall-clock 用于展示）；
    - OPC UA SourceTimestamp / ServerTimestamp。
- [x] 明确设备时间在未来、时间回拨、无时间戳、重复时间戳、时钟漂移时的策略。
- 验收：文档给出时间语义和状态转换表；不把设备时钟偏差误判为链路断开。
- 实施记录（2026-12-21，已审核通过）：
    - 新增 `docs/时间语义与陈旧判定.md`：定义 `source_time`、`received_at_mono`（本进程 `Instant`，用于 elapsed/陈旧判定）、`received_at_wall`（本机墙钟，用于展示/审计与缺失回退）、`PointState.timestamp`（当前有效源时间字段）、OPC UA SourceTimestamp/ServerTimestamp 以及 Client TUI `LiveValue.updated_at` 的时钟域、产生方、用途和禁止用途。
    - 明确异常时间策略：无时间戳回退本地接收时间；设备时间超前不判陈旧/不断链；时间回拨/重复按新到达样本刷新本地计时；时钟漂移不自动改变质量或链路状态；无新样本超过阈值仅将 `Good → Uncertain` 且保留值；链路断开只由心跳/会话/传输失败触发 `Bad`，陈旧不把 `Bad` 恢复为 `Uncertain`，恢复必须依赖新合法样本；断线后旧缓存样本到达保留旧 SourceTimestamp、按本地到达重新计时且不误判断开。
    - 给出完整质量/新鲜度/链路状态转换表、OPC UA 字段映射表、当前实现落点（服务端尚未保存独立 `received_at_mono`/`received_at_wall`，T4.2 按本文补；当前 `FreshnessPolicy` 仅在 Client TUI 展示侧使用，服务端读值直接透传 `PointState.quality`）及 T4.2/T4.3 约束。
    - 同步 `docs/README.md` 索引与 `docs/成熟度与演进路线.md` 数据质量现状/缺口说明；本任务为文档定义，无生产代码修改。
    - 验证：既有 `comm-core` 单元测试 `future_timestamp_is_not_stale` 与质量降级测试覆盖文档中未来时间不判陈旧、`Good→Uncertain`、`Bad` 不被陈旧改回等核心规则；执行 `cargo test -p comm-core`、`cargo test --workspace` 与 fmt/check/clippy 均通过（详见审核报告）。

### T4.2 增加按点位/数据源配置的陈旧阈值

- [x] 在 `comm-points` 配置模型中设计可选 `stale_after_ms`，优先级建议：点位配置 > 数据源配置 > 全局 `reliability.stale_after_ms` > 默认值。
- [x] 校验 0 值、过大值与配置热更新行为。
- [x] 保持现有默认值与旧配置兼容。
- 验收：
    - 不配置时行为与当前版本一致。
    - 不同点位可以使用不同阈值。
    - 修改阈值热更新后无需重启 Server。
- 实施记录（2026-12-22，已审核通过）：
    - 配置模型：`comm-points` 的 `PointConfig.stale_after_ms`（点位级）与既有内嵌数据源块 `SimulationConfig` / `ModbusAddressConfig` / `DtspPointConfig` 的 `stale_after_ms`（数据源级）；`StructFieldConfig.stale_after_ms` 随结构展开复制到子点位。未新增顶层数据源配置段；`DEFAULT_STALE_AFTER_MS = 10_000`，`MAX_STALE_AFTER_MS = 7 * 24 * 60 * 60 * 1000`（7 天）。
    - 优先级：`PointConfig::resolve_stale_after_ms(global)` 按“点位配置 > 数据源块 > 全局 `reliability.stale_after_ms` > 默认 10s”解析；多个数据源块同时存在时 `PointConfig::source_stale_after_ms()` 按 `dtsp > modbus > simulation` 取第一个。
    - 校验：`comm-points::validator::validate_stale_after_ms` 对点位、结构展开点与三个数据源块统一校验 `1..=604800000` ms，0 值与超大值在启动校验及热重载时拒绝并带字段名上下文；旧配置不写该字段可直接解析。
    - 接收时间：`PointState` 新增 `received_at_mono: Instant` 与 `received_at_wall: SystemTime`；`PointStore::register` / `update_with_quality_at` 每次收到样本刷新本地计时，`PointState.timestamp` 继续保留有效源时间语义，`replace_value` 不刷新接收时间。
    - 服务端接入：`comm-opcua::data_source` 新增共享 `FreshnessTableSlot`、`policy_for_point`、`build_freshness_table`、`refresh_freshness_table` 与 `reported_quality`；`PointDataSource::read` 以 `now_mono - received_at_mono` 按逐点策略判定并通过 `DataFreshness::degrade` 只把 `Good → Uncertain`（`Bad` 不变），保留值且不改写 SourceTimestamp。Server 在 `configure_server` 通过 `ReliabilitySettings::from_config` 取得本连接全局 `reliability.stale_after_ms`（缺省 10s）。
    - 热更新：`NodeLayout` 持有 `global_freshness` 与共享 `freshness` 槽；`hot_update::try_apply_points_reload` 在增量 delta 应用成功后刷新所有在线 `LiveServer` 的策略表，不重建节点、不重置已有点位 `received_at_*`，会话与订阅保持；非法阈值使整次配置变更被拒绝并保留旧阈值；新增点位在增量窗口内按 `policy_for_point` 回退策略判定。
    - 测试：`comm-points::validator` 新增 3 个单测（优先级、0/超大校验、结构字段展开）；`comm-opcua::data_source` 新增 1 个单测（单调接收时间与仅降级 Good）；`comm-core::store::memory` 既有测试增加 `received_at_*` 断言；新增 `apps/opcua-server/tests/stale_threshold.rs` 2 个进程级端到端测试，覆盖不同点位/数据源/全局阈值、值保留、SourceTimestamp 不变、外部写入恢复 Good、阈值热更新（含订阅 Uncertain 事件）不停机、非法 0 值被拒且旧阈值生效、放宽阈值恢复 Good。
    - 文档：同步 `docs/时间语义与陈旧判定.md`、`docs/点位配置说明.md`（新增 3.4 节）、`docs/成熟度与演进路线.md`、`docs/OPC-UA-工程架构与通信流程设计.md`、`docs/README.md`。
    - 验证：`cargo fmt --all --check` 通过；`cargo check --workspace` 通过；`cargo clippy --workspace --all-targets -- -D warnings` 通过；`cargo test --workspace` EXIT 0（809 passed / 0 failed / 8 ignored，日志 `/tmp/opcua_t42_workspace.log`）；定向复跑 `cargo test -p comm-core`（lib 25 passed、integration 10 passed、doc 1 ignored）、`cargo test -p opcua-server --test stale_threshold`（2 passed）、`cargo test -p opcua-server --test source`（5 passed / 1 ignored）。未执行真实 DTSP 环境手工联调。
    - 说明：未配置点位/数据源阈值时，旧配置无需新增字段即可运行，默认值仍为 10s；服务端 Read/Subscription 按 T4.1 文档接入陈旧降级（将原先直接透传 `PointState.quality` 的行为替换为按全局/逐点阈值的质量视图）。Client TUI 仍以客户端自身全局 `reliability.stale_after_ms` 展示陈旧状态，不读取服务端逐点阈值；T4.3 时间边界测试尚未开始。

### T4.3 增加时间边界测试

- [x] 覆盖：采样周期接近阈值、发布间隔大于采样周期、设备时间落后/超前、时钟回拨、断线后旧缓存样本到达、Bad 恢复 Good。
- 执行：
    ```bash
    cargo test -p comm-core
    cargo test -p opcua-server --test source -- --nocapture
    cargo test --workspace
    ```
- 完成标准：质量转换与时间戳行为有自动化测试，不依赖人工观察 TUI。
- 实施记录（2026-12-22，已审核通过）：
    - 新增/扩展测试（未修改生产代码）：
        - `comm-core::point::freshness` 新增 `sampling_period_near_threshold_and_device_clock_skew_preserve_quality_boundary`：elapsed 等于阈值仍 Fresh、超过 1ms 才盘 Uncertain；源时间超前 1h 不判陈旧，旧 Bad 不因时间流逝恢复。
        - `comm-core::source` 新增 `forward_interval_longer_than_sampling_period_keeps_latest_complete_sample`：采样周期 5ms、转发/发布间隔 30ms 时只转发最后一份完整样本，保留最后源时间并在落库时记录本地单调接收时间，覆盖“发布间隔大于采样周期”。
        - `comm-opcua::data_source` 新增 `source_clock_skew_and_near_threshold_use_local_monotonic_receive_time`：源时间落后/超前 1h 不影响本地单调陈旧判定；elapsed=999/1000ms 为 Fresh、1001ms+ 为 Uncertain；Bad 经过长时间仍为 Bad；回拨/缓存 Good 样本到达即按本地接收重新计时。
        - `apps/opcua-server/tests/source.rs` 新增 3 个进程级用例：
            - `simulation_sampling_interval_near_threshold_stays_good`：模拟源 200ms 更新、点位阈值 450ms，持续读取保持 Good 且值实际递增。
            - `dtsp_source_clock_skew_rollback_bad_and_cached_sample_boundaries`：真实 DTSP 适配器进程，依次覆盖设备源时间落后/超前本机 1h、未来源时间在本地超时后变 Uncertain、时钟回拨按新到达接受、断线 Bad 超过阈值仍为 Bad、断线后旧缓存 Good 样本立即恢复并保留旧 SourceTimestamp、超时再变 Uncertain、新 Good 样本恢复 Good；每个阶段都断言 SourceTimestamp 与质量。
            - `dtsp_subscription_publish_interval_larger_than_sampling_keeps_good_then_reports_stale`：真实订阅发布间隔 600ms > 采样间隔 50ms、点位阈值 800ms，450ms 周期样本保持 Good 并保留 SourceTimestamp；停止更新后同一订阅收到 Uncertain，值/源时间保留。
    - 文档：同步 `docs/时间语义与陈旧判定.md`（新增第 7 节自动化测试映射）、`docs/成熟度与演进路线.md`、`docs/README.md`；`TODO.md` 增加本记录（复选框待审核通过后再勾选）。
    - 验证：`cargo fmt --all --check` 通过；`cargo check --workspace` 通过；`cargo clippy --workspace --all-targets -- -D warnings` 通过；`cargo test -p comm-core`（lib 27 passed、integration 10 passed、doc 0 passed / 1 ignored）；`cargo test -p opcua-server --test source -- --nocapture`（8 passed / 1 ignored，约 3.88s）；`cargo test --workspace` EXIT 0（48 个结果行：815 passed / 0 failed / 8 ignored，日志 `/tmp/opcua_t43_workspace.log`）。未执行真实 DTSP 环境手工联调。

---

## 5. P1 — 补齐类型系统的明确边界（按 DTSP 需求裁剪）

**现状与问题**

当前已有标量、枚举、一维数组、结构体、自定义 Structure DataType、ObjectType/VariableType 等能力。仍有结构嵌套、结构数组、Optional/Union、结构历史记录等限制。此项不应为了规范覆盖率一次性全部实现。

### T5.1 先确定 DTSP 必须支持的类型集合

- [x] 从 DTSP 实际模型收集类型样本，按“必须支持/暂不支持”分类。
- [x] 至少确认：嵌套结构、结构数组、可选字段、联合类型、结构体历史、类型成员嵌套对象/方法是否真实需要。
- [x] 输出类型兼容矩阵：配置解析、UA DataType、读、写、订阅、History、MQTT/Modbus 映射、TUI 展示。
- 验收：没有真实业务样本支撑的类型能力先标记为延期，不进入开发。
- 实施记录（2026-12-22，已审核通过）：
    - 前置确认：仓库内无真实 DTSP 数据模型，项目云资源/交付物列表为空；经用户确认按选项 2，以现有 15 个映射契约样例（`docs/dtsp_points_sample.toml` + `docs/DTSP-点位映射契约.md`）作为唯一可核实基线。
    - 输出文档：新增 `docs/类型兼容矩阵.md`，逐项列出 15 个 DTSP 映射/展开字段、10 类点值类型在配置解析、UA DataType/ValueRank、读写/订阅、History、MQTT、Modbus、客户端/TUI 的真实能力，并记录类型成员与结构点的附加边界。
    - 分类结论：按样例基线“必须支持”集合为标量 boolean/int32/int64/double/string、enum、一维 double_array/int32_array、`struct` 展开语法糖、标量+枚举字段的 `structure`；现有实现已覆盖，不新增生产代码。
    - 无真实样本支撑的六类能力（嵌套结构、结构数组、可选字段、联合类型、结构体历史、类型成员嵌套对象/方法）统一标记“暂不支持 / 延期（待真实样本确认）”，不进入 T5.2；另记录多维数组、StringArray/BooleanArray/Int64Array、ByteString/DateTime/UUID/XmlElement、通用 ExtensionObject 等不在本轮范围。
    - 文档：`docs/README.md` 增加矩阵入口；本记录保持复选框 `[ ]`，待审核通过后再勾选。
    - 验证：仅文档变更，无生产代码改动；`git diff --check` 通过；未重复运行 cargo 测试（T4.3 全量结果仍为 815 passed / 0 failed / 8 ignored）。

### T5.2 优先补齐被确认的类型切片

- [ ] 每次只实现一种类型能力，禁止同时改动全部编码/历史/桥接链路。
- [ ] 若实现结构体数组/嵌套结构，先完成 `comm-points` 类型模型与验证，再接入 `comm-opcua` DataType 编码。
- [ ] 结构点历史若进入范围，明确存储格式、Schema 版本、查询/更新语义与旧数据兼容策略。
- 验收：
    - 每种新增类型有配置解析、非法配置、UA 编码/解码、读写、订阅、热更新测试。
    - 支持范围写入 README 的项目能力介绍之外的独立能力文档；README 继续保持简洁项目介绍。

---

## 6. P2 — 工业级长时间运行与并发验证

**现状**

已有 `apps/opcua-server/tests/stress.rs`，包括 1k/10k 点位完整链路和 ignored soak；已有 `scripts/monitor-process.sh`；CI 当前覆盖 Ubuntu 与 macOS，不覆盖 Windows。

### T6.1 建立可重复的 1 小时 Soak 基线

- [ ] 在专用机器运行：
    ```bash
    STRESS_SOAK_SECS=3600 cargo test -p opcua-server --test stress soak -- --ignored --nocapture
    ```
- [ ] 同时采集 Server 进程资源：
    ```bash
    ./scripts/monitor-process.sh "$(pgrep -n opcua-server)" 1 3600 > soak-1h.csv
    ```
- [ ] 若测试会启动/停止子进程，先确认 `pgrep` 取到的是被测 Server PID；必要时用测试日志打印 PID 后再监控。
- 验收：
    - 记录 CPU 平均/峰值、RSS 平均/峰值、测试期间错误数、重连次数。
    - 无持续增长的 RSS 趋势、无残留任务/线程、无重复订阅。
    - 1 小时结束后 Server 与 Client 可正常退出。

### T6.2 增加 24 小时运行计划（非每次 PR 必跑）

- [ ] 将 24h soak 作为手动/夜间任务，不阻塞普通 CI。
- [ ] 场景至少包括：稳定订阅、批量读取、低频写入、周期性断网恢复、Server 重启、点位增量热更新。
- [ ] 保存 CSV、日志、commit SHA、机器规格与配置文件副本。
- 验收：形成可比较的历史报告；发现资源增长时必须定位到任务/订阅/缓存，而不是只记录“内存变大”。

### T6.3 扩展多客户端与故障组合场景

- [ ] 逐步增加 1/5/20 个客户端并发读写订阅。
- [ ] 组合验证：单客户端断开、Server 重启、证书轮换、热更新、慢消费者、客户端退出。
- [ ] 检查写入顺序、订阅恢复、会话清理、监控项释放和资源曲线。
- 验收：每个场景有明确通过条件与结果记录；性能数字与纯 PointStore Criterion 基准分开统计。

### T6.4 完善性能指标

- [ ] 在现有 stress 测试输出中统一统计：
    - 启动到可连接时间；
    - Browse/点位发现时间；
    - 单点/批量 Read、Write 延迟；
    - Subscription 首次通知延迟与变更通知延迟；
    - 多客户端吞吐与错误率。
- [ ] 统一输出 CSV 或 JSON，方便跨 commit 对比。
- 验收：至少有 1k/10k 点位基线；性能退化能关联到 commit 和运行环境。

---

## 7. P2 — Client TUI 订阅管理视图

**现状**

订阅统计与通知计数已落地；当前缺少面向用户的 Subscription/MonitoredItem 管理视图。

- [ ] 展示当前 Session 下的 Subscription 列表：Subscription ID、Publishing Interval、Lifetime/KeepAlive（若 API 可取得）、监控项数量、通知数、最后通知时间。
- [ ] 展示 MonitoredItem：NodeId/业务路径、Sampling Interval、Queue Size、监控状态、最近 StatusCode。
- [ ] 支持单个 MonitoredItem 暂停/恢复或移除；如果底层绑定不支持，明确显示不可操作，不做假按钮。
- [ ] 支持按点位路径过滤和查看订阅失败原因。
- 涉及位置：
    - `crates/comm-opcua/src/client/subscription.rs`
    - `crates/comm-opcua/src/client/diagnostics.rs`
    - `apps/opcua-client-tui/src/`
- 验收：
    - 新建/移除监控项后，服务端与客户端计数一致。
    - 切换 Server、断线重连、退出 TUI 后不残留监控项。
    - pty 冒烟测试覆盖主要按键与视图切换。
- 执行：
    ```bash
    cargo test -p comm-opcua
    cargo test --workspace
    ```

---

## 8. P3 — 安全能力观察项（有客户/项目需求再启动）

以下项目不是当前主线阻塞项。没有互操作或客户需求时，不排期。

### T8.1 外部 GDS 集成（优先于自建 GDS Server）

- [ ] 选定一个外部 GDS 实现，验证注册、证书申请、签发、信任列表分发与撤销流程。
- [ ] 定义与当前本地 CA/CSR 审批流程的边界，避免维护两套证书权威。
- 验收：完成至少一套端到端证书生命周期演练。

### T8.2 ECC 安全策略与 X509 User Token

- [ ] 先确认 open62541 版本、绑定与目标设备的策略兼容性。
- [ ] 增加安全策略协商和拒绝降级测试。
- [ ] 增加 X509 User Token 的身份映射、证书信任与 ACL 测试。
- 验收：至少与一个独立 OPC UA Server/Client 完成互操作；不能只以本项目自连成功作为验收。

### T8.3 TransferSubscriptions

- [ ] 评估当前会话重建/会话重激活策略是否已满足 DTSP 需求。
- [ ] 只有在跨 Session 转移确有需求时，才实现并测试 TransferSubscriptions。
- 验收：定义 Session 失效、SecureChannel 续期、Server 重启三种不同故障下的预期语义。

---

## 9. P3 — 部署、可观测性与平台交付

### T9.1 外部可观测性

- [ ] 将现有诊断指标整理为稳定的指标命名与标签规范。
- [ ] 增加 Prometheus exporter（可独立 crate 或独立 HTTP 监听，不要把 HTTP 服务塞进协议热路径）。
- [ ] 指标至少覆盖：连接/Session 数、订阅/MonitoredItem 数、通知数、Bad 通知数、PointStore 点位数、写回队列长度、采集异常数、热更新成功/失败数。
- [ ] 日志统一包含 timestamp、level、component、connection/server identity、correlation id（可取得时）。
- 验收：可用 Prometheus 抓取；指标不会因 NodeId/点位 ID 无限增长而造成高基数。

### T9.2 进程生命周期与配置恢复

- [ ] 定义 Server 优雅关闭顺序：停止接入新操作 → 停止采集源 → 结束订阅/Session → flush 历史/审计/配置 → 释放 UA Server。
- [ ] 定义异常退出后的恢复策略与外部进程守护方式；不要在应用内部实现复杂进程管理器。
- [ ] 为关键配置、证书、信任列表、历史数据库定义备份/恢复说明。
- 验收：SIGINT/SIGTERM 后无数据文件损坏；重启后配置与证书状态可恢复；未完成写入的语义明确。

### T9.3 Windows 支持评估与验证

- [ ] 单独处理 `scripts/gen-dev-certs.sh` 的 Windows 路径（PowerShell 或 Git Bash）。
- [ ] 验证 open62541 bundled CMake、bindgen、LLVM/Clang 与 MSVC 工具链。
- [ ] 增加 Windows GitHub Actions runner，只有在本地与 CI 都稳定后再启用必需检查。
- 验收：Windows 能完成 `cargo build --workspace --all-targets` 和 `cargo test --workspace`；不以“能编译某一个 crate”作为支持完成。

---

## 10. 暂不纳入本轮计划

以下事项明确延期，除非 DTSP 或目标客户提出需求：

- [ ] PubSub（当前 Client/Server DA + 常用服务子集不依赖它）。
- [ ] Server Redundancy（需要明确冗余拓扑、状态同步与切换语义后再做）。
- [ ] 自建完整 GDS Server。
- [ ] OPC UA 全量信息模型/全部服务集覆盖。
- [ ] Methods 长任务/异步作业框架（当前短动作同步调用已满足基础命令下发）。
- [ ] 同一点位多源冗余仲裁（当前约束是每个点位一个权威来源）。
- [ ] 为 TUI 做大规模重构；TUI 以验证通信行为和日常运维为目标，不作为通信核心架构中心。

---

## 推荐执行顺序

| 顺序 | 任务                             | 交付物                 | 阻塞关系             |
| ---- | -------------------------------- | ---------------------- | -------------------- |
| 1    | T0 基线确认                      | 新的测试基线记录       | 无                   |
| 2    | T1 写入队列稳定身份与重映射      | 代码 + Server 重启测试 | 无                   |
| 3    | T2 Browse ACL 泄露验证/裁剪决策  | 安全测试矩阵 + 结论    | 无                   |
| 4    | T4 时间语义与点位陈旧阈值        | 配置 + 单元/集成测试   | 可与 T1/T2 并行      |
| 5    | T3 DTSP 数据源映射与适配         | 映射表 + Adapter + E2E | 需要 DTSP 接口信息   |
| 6    | T6 Soak/多客户端验证             | CSV + 稳定性报告       | T1/T3 完成后更有价值 |
| 7    | T7 TUI 订阅管理                  | 交互视图 + pty 测试    | 不阻塞核心通信       |
| 8    | T9 运维与平台交付                | 部署/监控/Windows 文档 | 进入交付阶段再做     |
| 9    | T8 GDS/ECC/TransferSubscriptions | 互操作报告             | 需求触发             |

## 每个任务的完成规则

一个任务只有同时满足以下条件，才允许从 `[ ]` 改为 `[x]`：

1. **代码完成**：实现位于正确 crate，协议层与业务层边界没有被破坏。
2. **自动化验证**：至少有针对新增行为的单元测试或真实 Server/Client 集成测试。
3. **回归通过**：相关测试通过；最终合并前执行 `cargo fmt --all --check`、`cargo clippy --workspace --all-targets -- -D warnings`、`cargo test --workspace`。
4. **失败语义明确**：超时、断线、权限拒绝、目标不存在、配置错误均有可解释结果，不允许静默吞错。
5. **文档同步**：更新对应专题文档和验收结果；不要把详细架构/路线图塞回 README。
6. **可回滚**：每个独立能力尽量单独提交，不把无关重构混入功能提交。

## 变更记录

| 日期       | 变更 | 说明                                                         |
| ---------- | ---- | ------------------------------------------------------------ |
| 2026-12-21 | 初版 | 根据 `main` 当前文档与代码目录整理；未声称已在本地执行测试。 |

## P1：建立 OPC UA 协议栈隔离边界

**目标：** 检查并消除 `comm-opcua` 对 `open62541` 具体类型和 API 的不必要直接依赖，将协议栈实现细节限制在 Adapter 层，为未来评估或替换 `async-opcua` 等协议栈提供架构基础。

### 1. 现状审计

- [ ] 全面检查 `comm-opcua` 中所有公开模块、公开结构体、公开枚举和公开 Trait。
- [ ] 搜索是否直接暴露 `open62541` 类型，例如 Client、Server、Session、NodeId、Variant、DataValue、StatusCode、Subscription、MonitoredItem 等。
- [ ] 检查函数参数、返回值、错误类型、配置结构、回调接口是否包含 `open62541` 类型。
- [ ] 检查 `open62541` 类型是否通过 `pub use`、类型别名、泛型参数或嵌套结构间接泄漏。
- [ ] 区分协议栈内部实现依赖与业务层 API 依赖，避免为了隔离而进行无意义的封装。

### 2. 明确协议栈边界

- [ ] 明确 `comm-core` 与 `comm-opcua` 之间的类型边界。
- [ ] 确定哪些类型属于项目自身的稳定领域模型，例如 NodeId、节点描述、数据值、状态码、订阅事件、读写结果等。
- [ ] 对确实需要跨越协议栈边界的类型，建立项目自己的类型定义或转换接口。
- [ ] 将 open62541 特有的类型转换、错误映射、生命周期管理和 API 调用限制在协议栈适配层。
- [ ] 避免将 open62541 的内部对象、指针、句柄和生命周期语义传递给上层业务模块。

### 3. 梳理 Adapter / Facade 接口

- [ ] 评估现有代码是否需要独立的 `UaStackAdapter` 或类似抽象。
- [ ] 定义必要的协议栈操作接口，覆盖连接、断开、节点浏览、读写、订阅、取消订阅等核心能力。
- [ ] 确保接口使用项目自己的类型，而不是直接使用 open62541 类型。
- [ ] 将现有 open62541 实现整理为内部适配器，例如 `Open62541Adapter`。
- [ ] 保持现有业务 API 和调用流程稳定，避免为抽象而引入过多 Trait、Box 或动态分发。
- [ ] 只有在确实存在多个实现或明确扩展需求时，再引入完整的多协议栈抽象。

### 4. 回归验证

- [ ] 确认现有 OPC UA Server / Client 功能不受影响。
- [ ] 回归 Browse、Read、Write、Subscription、Reconnect、Security、Methods、Events、History 等已有功能。
- [ ] 检查现有集成测试和性能基准，确保边界调整没有引入明显性能退化。
- [ ] 确认上层业务模块不再直接引用 open62541 类型。
- [ ] 执行 `cargo check --workspace` 和完整测试套件。

### 5. 文档与架构约束

- [ ] 在架构文档中明确 OPC UA 协议栈依赖边界。
- [ ] 说明哪些模块允许依赖 `open62541`，哪些模块禁止直接依赖。
- [ ] 记录协议栈类型转换、错误映射和资源生命周期管理原则。
- [ ] 增加代码审查约束，避免后续新增功能重新引入协议栈类型泄漏。

### 完成标准

- `comm-opcua` 的对外业务接口不暴露 open62541 专有类型。
- open62541 特有 API 和数据类型被限制在内部适配层。
- 上层业务模块只依赖项目自身定义的稳定类型和接口。
- 现有 OPC UA 功能、集成测试和性能基线保持正常。
- 不要求本阶段实现 `async-opcua` 适配器，也不要求支持双协议栈运行。

**范围约束：** 本任务只建立协议栈隔离边界，不迁移协议栈、不重写现有通信实现、不提前引入复杂插件系统。
