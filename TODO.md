# OPC UA Lab — TODO

> 本清单以 `main` 分支当前代码与 `docs/opcua_能力补全计划.md`、`docs/成熟度与演进路线.md`、`docs/CI-与性能基准.md` 为基准整理。
>
> **目标不是补齐 OPC UA 全部规范，而是把当前 OPC UA DA + 常用服务子集做成可长期运行、可集成 DTSP 的通信组件。**
>
> 状态标记：`[ ]` 未开始 · `[x]` 已完成 · `[~]` 进行中 · `[?]` 需要业务/外部环境确认  
> 优先级：`P0` 正确性/安全边界 · `P1` 业务集成 · `P2` 稳定性/性能 · `P3` 交付运维

## 当前基线

- 当前主分支：`main`；任务分支：`feat/reliability-hardening`（两者当前均指向 `094c200`）
- 工作区模块：`comm-core`、`comm-config`、`comm-points`、`comm-dtsp-source`、`comm-opcua`、`comm-mqtt`、`comm-modbus`、`comm-simulation`、`comm-tui`。
- 已落地能力：OPC UA Server/Client、Browse/Read/Write、Subscription、重连与写入队列、认证与 ACL（含服务端 Browse/BrowseNext 裁剪）、Methods、Events、History、LDS/mDNS、运行时 NodeManagement 增量热更新、DTSP 适配器、按点位/数据源 FreshnessPolicy 陈旧判定、MQTT/Modbus 适配、Server/Client TUI。
- 最近全量验证（2026-12-22，分支 `main`，HEAD `094c200`，工作区干净）：`cargo fmt --all -- --check`、`cargo check --workspace --all-targets` 通过；`cargo test --workspace` 为 **832 passed / 0 failed / 8 ignored**（日志 `/tmp/opcua_t53_workspace.log`）。
- 前次基线（2026-12-22，`c17894b` + 工作区 T7 收尾/T1 身份严格匹配修订）：`cargo fmt --all --check`、`cargo check --workspace`、`cargo clippy --workspace --all-targets -- -D warnings` 全部通过；`cargo test --workspace` 为 **832 passed / 0 failed / 8 ignored**（日志 `/tmp/opcua_t1_identity_workspace.log`）。
- 历史基线（2026-12-21）：commit `8e95508` + 工作区未提交的 T0.1 格式/Clippy 修复为 **766 passed / 0 failed / 7 ignored**；该修复已提交为 `b2321ce`。后续 T1–T7 任务均在 `feat/reliability-hardening` 独立提交，不能把 766 当作最新 HEAD 的结果。

## 外部依赖与待确认项（`[?]`）

- [?] **真实 DTSP 后端手工验收（关联 T3.3 / T4.2 / T4.3）**：当前仅通过 fake DTSP producer 完成进程级端到端验证；待真实 DTSP 环境就绪后执行联调并补充验收记录。
- [?] **UaExpert 手工互操作验证（关联 T2.2）**：当前已通过 `asyncua 2.2.0` 验证 Browse/BrowseNext ACL 裁剪；本机未安装 UaExpert，需在可用环境补测。
- [?] **DTSP 真实类型样本确认（关联 T5.1 / T5.2）**：仓库内无真实 DTSP 数据模型，当前以 15 个契约样例为基线；嵌套结构、结构数组、可选字段、联合类型、结构体历史、类型成员嵌套对象/方法均标记延期，待真实业务样本确认后再决定是否进入 T5.2。
- [?] **Client TUI 逐点阈值同步（关联 T4.2）**：当前服务端 Read/Subscription 已启用逐点/数据源阈值，Client TUI 仍按客户端自身全局 `reliability.stale_after_ms` 展示陈旧状态；需确认是否需要让客户端感知服务端逐点阈值。

---

## 0. 开工前：确认当前基线

- [x] **T0.1 重新运行格式、静态检查和全量测试**
    - 执行：`cargo fmt --all --check`、`cargo clippy --workspace --all-targets -- -D warnings`、`cargo build --workspace --all-targets`、`cargo test --workspace`。
    - 结论（2026-12-21，commit `8e95508` + 工作区修复）：修复 2 处格式差异与 7 处 clippy lint 后通过，历史基线 **766 passed / 0 failed / 7 ignored**（macOS 27.3 arm64 / rustc 1.100.1）；该修复已提交为 `b2321ce`。并发负载下 `hot_reload`（5s 事件等待）与 `history`（30s 连接等待）曾偶发超时，单跑均通过。
- [x] **T0.2 建立任务分支**
    - 结论（2026-12-21）：已从 `main` 切出 `feat/reliability-hardening`（HEAD `b2321ce`），后续任务独立提交。

---

## 1. P0 — 客户端写入队列跨服务端重启恢复

> 涉及：`comm-opcua/src/client/{write,write_queue,namespace,browse}.rs`、`comm-tui/src/runtime.rs`、`apps/opcua-server/tests/{write_queue,reconnect}.rs`。  
> 策略：仅驻留进程内存，不做磁盘持久化；默认非幂等不自动重放；`Unknown` 绝不自动重放。

- [x] **T1.1 调整排队数据模型，保存稳定身份而非只保存 NodeId**
    - 结论（2026-12-21，2026-12-22 加固）：`QueuedWrite` 新增 `ServerIdentity`、`WriteTarget`（`namespace_uri` + `identifier_type` + `identifier` + `point_path`）、`reason`、`created_at`、`state`（`Pending`/`Retryable`/`Rejected`/`Unknown`/`Expired`/`TargetChanged`），默认有效期 300s，保留 `PreparedWrite` 作为当前会话快速缓存；支持 JSON 序列化/反序列化。`ServerIdentity::matches` 采用多因素严格判定：endpoint、ApplicationUri、安全连接下服务端证书（双方已知时）必须全部一致；任一项不一致或一侧缺失均不确认原 Server，旧条目按 `TargetChanged` 丢弃且禁止自动发送。`Unknown` 语义明确为“请求可能已到达服务端但客户端未获得确定结果”，保持不可自动重放。
    - 验证：`comm-opcua --lib client::write_queue` 12 passed；`cargo test --workspace` **774 passed / 0 failed / 7 ignored**（后续身份加固在 2026-12-22 全量基线 **832 passed / 0 failed / 8 ignored** 中回归）。
- [x] **T1.2 重连后重新解析 Namespace 与 NodeId**
    - 结论（2026-12-21）：新增 `NamespaceScope::index_of` 与 `resolve_replay_target`（优先 `TranslateBrowsePathsToNodeIds`，必要时回退 Browse）；批量校验 `UserAccessLevel`/`DataType`/`ValueRank`，失败以 `TargetChanged` 安全丢弃并保持 FIFO。
    - 验证：`opcua-server --test write_queue` 7 passed。
- [x] **T1.3 明确队列持久化与命令安全策略**
    - 结论（2026-12-21）：明确本期仅进程内跨会话恢复（已同步 `docs/成熟度与演进路线.md`）；新增 `ReplayPolicy`（默认 `NonIdempotent`，旧 JSON 缺省同样按非幂等处理）；TUI 整值写入声明 `Idempotent`，结构字段读-改-写保持 `NonIdempotent`；补充队列满/过期/身份变化/重解析失败日志。
    - 验证：`comm-opcua --lib client::write_queue` 12 passed；`opcua-server --test write_queue` 8 passed。
- [x] **T1.4 增加端到端回归测试**
    - 结论（2026-12-21）：补齐同 Server 重连补发、真实双 endpoint 切换不误发、TCP 代理制造 `WriteRequest` 超时验证 `Unknown` 不重放、队列容量耗尽与过期测试，均断言最终目标值。
    - 验证：`write_queue` 11 passed、`reconnect` 22 passed、`cargo test --workspace` **786 passed / 0 failed / 7 ignored**。

---

## 2. P0 — Browse 权限信息泄露边界

> 涉及：`comm-opcua/src/server/{service_hook,browse_acl,mod,lds_server}.rs`、`comm-opcua/src/authorization.rs`、`apps/opcua-server/tests/auth.rs`。  
> 已知技术约束：依赖 `open62541-sys 0.6.5` 内部服务描述表、`UA_Session` 前缀布局与 DefaultBinary 服务 ID（Browse=527、BrowseNext=533），升级协议栈时必须回归 `auth` 分页用例。

- [x] **T2.1 固化安全行为测试矩阵**
    - 结论（2026-12-21）：新增 `apps/opcua-server/tests/auth.rs` 与 `docs/安全配置与多实例.md` 测试矩阵，严格区分“节点不可读”与“节点身份不可见”。
- [x] **T2.2 选择并实现服务端裁剪方案**
    - 结论（2026-12-21）：通过 `service_hook.rs` + `browse_acl.rs` 在服务端包装 `Browse`/`BrowseNext` 回调，按会话 `allowBrowseNode` 逐条过滤引用并保持续点分页；`asyncua 2.2.0` 互操作验证通过（viewer 普通 Browse 与每页 1 条 BrowseNext 均仅见 `Temperature`）。UaExpert 未安装（见 `[?]`）。
    - 边界约束：该裁剪是服务端响应层实现，才是实际安全边界；Client/TUI 或上层代理过滤只能保护经过该代理的访问路径，不得描述为 Server 端 ACL 防护，也不能阻止外部 OPC UA Client 直接连接 Server。若内部 hook 因升级不可用，必须保留并记录 NodeId/BrowseName 可见性限制，不得宣称 ACL 已完全隐藏节点，也不得为单一限制替换整个 open62541 协议栈。
    - 验证：`auth` 2 passed、`cargo test --workspace` **788 passed / 0 failed / 7 ignored**。
- [x] **T2.3 回归验证**
    - 结论（2026-12-21）：`auth`（2 passed）、`interop --ignored`（2 passed，`asyncua 2.2.0`）、`history`（19 passed）、`cargo test --workspace`（**788 passed / 0 failed / 7 ignored**）均通过；文档已准确区分“拒绝读取”与“隐藏节点”。

---

## 3. P1 — 将真实 DTSP 数据源接入 CollectorSource

> 涉及：`crates/comm-dtsp-source/`、`crates/comm-core/src/source.rs`、`crates/comm-points/`、`apps/opcua-server/tests/source.rs`。

- [x] **T3.1 定义 DTSP 点位映射契约**
    - 结论（2026-12-21）：新增 `docs/DTSP-点位映射契约.md`（8 项映射字段、15 个代表性点位、单位/枚举/数组/结构/质量码/源时间戳/写回规则）及可执行校验样例 `docs/dtsp_points_sample.toml`（`check_points` 通过）。
- [x] **T3.2 实现适配器，不侵入 OPC UA 协议层**
    - 结论（2026-12-21）：新增独立 Crate `comm-dtsp-source`；`CollectorHandle::publish_sample` 支持完整样本原子合并；`comm-points` 新增 `[points.dtsp] id` 及校验；独立写回线程消费 `WriteBackQueue`，慢回调不阻塞采样转发；热更新 generation 变化时丢弃旧代次样本与写回。详见 `docs/DTSP数据源适配器.md`。
    - 验证：`cargo test --workspace` **800 passed / 0 failed / 7 ignored**。
- [x] **T3.3 建立 DTSP 适配器集成测试**
    - 结论（2026-12-21）：`apps/opcua-server/tests/source.rs` 新增 3 个真实进程端到端用例（正常更新/Bad/恢复、Client Write 触发 DTSP 写回、热更新丢弃旧映射与旧写回），重复运行 5 轮稳定通过。真实 DTSP 环境手工验收待执行（见 `[?]`）。

---

## 4. P1 — FreshnessPolicy 的工业时间语义

> 涉及：`comm-core/src/point/freshness.rs`、`comm-points/src/validator.rs`、`comm-opcua/src/data_source.rs`、`apps/opcua-server/tests/{stale_threshold,source}.rs`。

- [x] **T4.1 明确时间字段语义**
    - 结论（2026-12-21）：新增 `docs/时间语义与陈旧判定.md`，定义 `source_time`、`received_at_mono`、`received_at_wall`、OPC UA SourceTimestamp/ServerTimestamp 及未来时间/回拨/重复/漂移/断线重连状态转换表。
- [x] **T4.2 增加按点位/数据源配置的陈旧阈值**
    - 结论（2026-12-22）：`PointConfig` 与 `simulation`/`modbus`/`dtsp` 数据源块支持 `stale_after_ms`（校验 `1..=604800000` ms，默认 10s），优先级：点位 > 数据源（`dtsp > modbus > simulation`）> 全局 `reliability.stale_after_ms` > 默认值；`PointState` 增加 `received_at_mono`/`received_at_wall`，服务端 Read/Subscription 接入逐点陈旧降级（仅 `Good -> Uncertain`），支持热更新不停机。
    - 验证：`stale_threshold` 2 passed、`cargo test --workspace` **809 passed / 0 failed / 8 ignored**。
- [x] **T4.3 增加时间边界测试**
    - 结论（2026-12-22）：覆盖采样周期接近阈值、发布间隔大于采样周期、设备时间落后/超前 1h、时钟回拨、断线后旧缓存样本到达、Bad 恢复 Good；详见 `docs/时间语义与陈旧判定.md` 第 7 节。
    - 验证：`comm-core`（lib 27 + integration 10 passed）、`source`（8 passed / 1 ignored）、`cargo test --workspace` **815 passed / 0 failed / 8 ignored**。

---

## 5. P1 — 补齐类型系统的明确边界（按 DTSP 需求裁剪）

- [x] **T5.1 先确定 DTSP 必须支持的类型集合**
    - 结论（2026-12-22）：输出 `docs/类型兼容矩阵.md`。基于 15 个契约样例，“必须支持”的标量/枚举/一维数组/`struct` 展开/`structure` 均已覆盖；嵌套结构、结构数组、可选字段、联合类型、结构体历史、类型成员嵌套对象/方法因无真实样本支撑，统一延期（见 `[?]`）。
- [ ] **T5.2 优先补齐被确认的类型切片**（前置条件：真实 DTSP 样本确认需要新增类型）
    - 每次只实现一种类型能力，禁止同时改动全部编码/历史/桥接链路。
    - 若实现结构体数组/嵌套结构，先完成 `comm-points` 类型模型与验证，再接入 `comm-opcua` DataType 编码。
    - 结构点历史若进入范围，明确存储格式、Schema 版本、查询/更新语义与旧数据兼容策略。
    - 验收：新增类型具备配置解析、非法配置、UA 编解码、读写、订阅、热更新测试，并同步更新独立能力文档。
- [x] **T5.3 审计 open62541 类型与公开 API 边界（轻量，P1）**
    - 检查 `comm-opcua` 公开 API 是否向上层暴露 `NodeId`、`Variant`、`DataValue`、`StatusCode` 等协议栈类型，以及 Server/Client/Subscription 内部对象或句柄是否泄漏。
    - 区分内部实现依赖与业务接口依赖，输出审计报告；只有发现实际类型泄漏或耦合问题才建立后续 Adapter 改造任务，本任务不修改代码。
    - 结论（2026-12-22，HEAD `094c200`，工作区干净）：输出 `docs/open62541-type-api-boundary-audit.md`。
    - 协议核心（`comm-core` / `comm-config` / `comm-points` / 数据源 / MQTT / Modbus）、Server 公共入口与 Session 对象（`SubscriptionSession` / `EventSession` / `LdsServer`）边界干净；无句柄泄漏与异常生命周期约束。
    - 真实问题：`comm-tui` 直接依赖 `open62541` 并在公开状态/命令/函数中暴露 `ua::NodeId`、`ua::Variant`、`ua::NodeClass`、`AsyncClient`；`comm-opcua::client` 以裸 `AsyncClient`/`Client`、`NodeId`/`Variant`/`DataValue`/`StatusCode` 为公共接口；`MethodCallError::{Rejected, Protocol}` 将 `ua::StatusCode`/`open62541::Error` 泄漏到 TUI；`authorization`、`data_source`、`security` 4 个 helper、`reliability::wait_for_reconnection` 等仅内部使用的接口被标为 `pub`。全部问题已记录，本次未修改 Rust/Cargo 代码。
    - 验证：`cargo fmt --all -- --check` 通过，`cargo check --workspace --all-targets` 通过，`cargo test --workspace` **832 passed / 0 failed / 8 ignored**（日志 `/tmp/opcua_t53_workspace.log`）。
    - 后续：改造 A（收窄内部可见性，低风险）与改造 B（最小客户端封装并移除 `comm-tui` 直接依赖，涉及公共 API）见报告第 8 节；已登记 T5.4，范围待确认后再实施，不引入通用 trait Adapter 或双协议栈。
- [ ] **T5.4 收敛 open62541 类型边界（待确认后实施，P1）**
    - 前置：用户确认 `docs/open62541-type-api-boundary-audit.md` 第 8 节的最小化方案与范围。
    - 改造 A（可独立执行）：`authorization` / `data_source` 降为 `pub(crate)`；`security` 的 `to_ua` / `load_certificate` / `server_trust_list` / `certificate_verification`、`reliability::wait_for_reconnection`、`PointMetadata::format_variant` 降为 `pub(crate)`；无行为变化。
    - 改造 B（涉及公共 API，需单独确认）：在 `comm-opcua` 增加最小 `ClientHandle` 与自有 `NodeRef`、协议无关 `NodeClass` 与归一化 `MethodCallError`，收敛 `QueuedWrite` 会话缓存字段后，移除 `comm-tui` 的 `open62541` 直接依赖；不改 `client/history.rs` 与 server 内部。
    - 不在本项内：通用 Adapter trait、双协议栈、async-opcua 实际切换、`client/history.rs` 重写。

---

## 6. P2 — 工业级长时间运行与并发验证

> 现状：已有 `apps/opcua-server/tests/stress.rs`（1k/10k 与 ignored soak）与 `scripts/monitor-process.sh`。

- [ ] **T6.0 收口集成测试并发偶发超时**
    - 背景：T0.1 与 T2.3 中 `hot_reload`（5s 事件等待）和 `history`（30s 连接等待）在全量并发跑测时曾偶发超时，单跑均通过。
    - 动作：排查测试端口争用、进程启动竞态或共享资源瓶颈；必要时增加受控重试/显式端口同步或隔离配置，避免后续 soak 与 CI 噪音。
    - 验收：连续多轮 `cargo test --workspace` 零偶发超时。
- [ ] **T6.1 建立可重复的 1 小时 Soak 基线**
    - 执行：
        ```bash
        STRESS_SOAK_SECS=3600 cargo test -p opcua-server --test stress soak -- --ignored --nocapture
        ./scripts/monitor-process.sh "$(pgrep -n opcua-server)" 1 3600 > soak-1h.csv
        ```
    - 若测试会启停子进程，先确认 `pgrep` 命中被测 Server PID（必要时从测试日志打印 PID）。
    - 验收：记录 CPU 平均/峰值、RSS 平均/峰值、错误数、重连次数；无持续 RSS 增长、无残留任务/重复订阅；结束后正常退出。
- [ ] **T6.2 增加 24 小时运行计划（非每次 PR 必跑）**
    - 作为手动/夜间任务运行，覆盖稳定订阅、批量读取、低频写入、周期断网恢复、Server 重启、增量热更新。
    - 验收：留存 CSV、日志、commit SHA、机器规格与配置副本；发现资源增长需定位到具体任务/订阅/缓存。
- [ ] **T6.3 扩展多客户端与故障组合场景**
    - 逐步验证 1/5/20 个客户端并发读写订阅，组合单客户端断开、Server 重启、证书轮换、热更新、慢消费者与客户端退出。
    - 验收：检查写入顺序、订阅恢复、会话/监控项清理与资源曲线；与纯 PointStore Criterion 基准分开统计。
- [ ] **T6.4 完善性能指标输出**
    - 统一输出 CSV/JSON：启动到可连接时间、Browse 发现时间、单点/批量 Read/Write 延迟、订阅首次/变更通知延迟、多客户端吞吐与错误率。
    - 验收：至少留存 1k/10k 点位基线，支持跨 commit 对比。

---

## 7. P2 — Client TUI 订阅管理视图

> 涉及：`crates/comm-opcua/src/client/{subscription,diagnostics}.rs`、`apps/opcua-client-tui/src/`。

- [x] **T7.1 展示 Session 下 Subscription 与 MonitoredItem 详情**
    - Subscription：ID、Publishing Interval、Lifetime/KeepAlive（若 API 可得）、监控项数量、通知数、最后通知时间。
    - MonitoredItem：NodeId/业务路径、Sampling Interval、Queue Size、监控状态、最近 StatusCode。
    - 结论（2026-12-22）：`comm-opcua::client::diagnostics` 新增纯数据、可序列化（`Serialize`）、可跨线程传递的 `SubscriptionDiagnosticsSnapshot`（含 `session_generation`、Server 身份摘要、采集时间、`capabilities`、`totals`、`session_errors`、`subscriptions`）及 Subscription/MonitoredItem/动作可用性/错误类型；`SubscriptionSession` 采集协商参数、生命周期、通知计数与最近通知时间/错误，旧统计结构改名 `SubscriptionStatsSnapshot`。Client TUI 按 `s` 打开订阅管理面板展示全部字段。
    - 验证：`comm-opcua --lib` 278 passed；`comm-tui --lib` 103 passed。
- [x] **T7.2 监控项操作与过滤诊断**
    - 支持单个 MonitoredItem 暂停/恢复或移除；底层不支持的操作明确标示不可操作，不做假按钮。
    - 支持按点位路径过滤和查看订阅失败原因。
    - 结论（2026-12-22）：vendored `open62541` 新增 `SetMonitoringMode` 请求/响应封装与 `AsyncSubscription::set_monitoring_mode`；`SubscriptionSession` 支持 `set_item_paused`、`remove_item`、`diagnostics` 与 `shutdown -> SubscriptionCleanupReport::is_clean()`（标记 `Closing/Closed`，确认监控项和活跃句柄归零）。TUI 面板支持路径过滤、仅失败项、按 `(session_generation, subscription_id, monitored_item_id)` 保持选中、世代变化清理提示；`SubscriptionCommand::{PauseItem,ResumeItem,RemoveItem}` 运行时先校验会话世代，不匹配丢弃并记日志；切换 Server/断线重连/退出 TUI 均走统一清理收尾。
    - 验证：`opcua-server --test subscription` 8 passed（含新增 `subscription_management_pause_resume_remove_diagnostics_and_cleanup`，覆盖暂停/恢复/移除、诊断计数与服务端/客户端连接清理），`cargo test --workspace` **832 passed / 0 failed / 8 ignored**。
- 验收：
    - 新建/移除监控项后，服务端与客户端计数一致。
    - 切换 Server、断线重连、退出 TUI 后不残留监控项或悬挂订阅。

---

## 8. P3 — 交付与运维加固

- [ ] **T8.1 补齐 CI 平台覆盖与构建产物校验**
    - 评估增加 Windows CI 构建与核心单测（当前 CI 仅覆盖 Ubuntu 与 macOS）。
    - 确认交叉编译/发布包在目标环境（含老版本 GLIBC 场景）的可运行性与启动冒烟测试。
- [ ] **T8.2 完善升级与回滚指引**
    - 记录 `open62541-sys` 升级回归清单（重点回归 `auth`、`write_queue`、`reconnect` 与 `browse_acl` 内部布局依赖）。
    - 补充配置变更校验与异常回滚操作说明。
