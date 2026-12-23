# OPC UA Lab — TODO

> 本清单以 `main` 分支当前代码与 `docs/opcua_能力补全计划.md`、`docs/成熟度与演进路线.md`、`docs/CI-与性能基准.md` 为基准整理。
>
> **目标不是补齐 OPC UA 全部规范，而是把当前 OPC UA DA + 常用服务子集做成可长期运行、可集成 DTSP 的通信组件。**
>
> 状态标记：`[ ]` 未开始 · `[x]` 已完成 · `[~]` 进行中 · `[?]` 需要业务/外部环境确认  
> 优先级：`P0` 正确性/安全边界 · `P1` 业务集成 · `P2` 稳定性/性能 · `P3` 交付运维

## 当前基线（async-opcua 迁移，2026-12-23，已提交至 `feat/reliability-hardening`，未 push）

- 已从 open62541（vendored FFI + open62541-sys）迁移到 `async-opcua = { version = "=0.20.1", features = ["all"] }`（lib 名 `opcua`）+ Tokio；`crates/open62541` 与旧 FFI 源码/旧 26 个集成测试已移除（基线提交 `bed9077` 可在 Git 历史查看）。
- 验证：`cargo check --workspace --offline`、`cargo test --workspace --offline`（**500 passed / 0 failed / 2 ignored**）、`cargo clippy --workspace --offline --all-targets -- -D warnings`（0 warning）、`cargo fmt --all -- --check` 通过；`x86_64-pc-windows-gnu` 交叉 `cargo check --workspace --all-targets` 通过；迁移后 `examples/interop_server.rs` / `interop_client.rs` 与 Python asyncua 3.0.1 双向互操作通过。
- 新增端到端测试：`crates/comm-opcua/tests/{async_server_client,multi_client_concurrent,multi_instance_shared_store,security_username,reconnect_recovery}.rs`；启动配置关闭不支持的内嵌 LDS，TUI 增加内嵌 LDS 预检与子进程退出最近日志，以及互操作与性能冒烟示例 `crates/comm-opcua/examples/{interop_server,interop_client,perf_smoke}.rs`；核心架构见 `docs/migration/05-new-architecture.md`，能力边界/未实现清单见 `docs/migration/08-final-migration-report.md`。
- 尚未完成/需后续跟进：旧 26 个集成测试覆盖的复杂故障注入/压力/正式性能/24h soak/CTT 未重跑（基础重连恢复、多客户端并发、多角色读写订阅授权、匿名安全端点开关与 debug/release 性能冒烟已覆盖）；事件订阅、结构体字段写入、服务端 Method/历史/热更新、内嵌 LDS、mDNS、CRL/OCSP、服务端 CA 链校验与服务端证书热轮换在当前版本明确未实现或受限；Linux 目标、Windows 真机/MSVC、CI/Docker 未实测。
- 下方历史基线记录保留用于追溯（其中测试数/open62541 引用为迁移前状态）。

## 当前基线

- 当前分支：`feat/reliability-hardening`（Server TUI F2 组 View / F3 单 View 数据页已提交为 `234c0e7`，当前分支已包含该改动，工作区干净；`main` 仍为 `d4aa2dc`，本地均未 push）
- 工作区模块：`comm-core`、`comm-config`、`comm-points`、`comm-dtsp-source`、`comm-opcua`、`comm-mqtt`、`comm-modbus`、`comm-simulation`、`comm-tui`。
- 当前基线验证（Server TUI F2 组 View / F3 单 View 数据页，2026-12-23，已提交为 `234c0e7`）：`cargo fmt --all -- --check`、`cargo check --workspace --all-targets`、`cargo clippy --workspace --all-targets -- -D warnings` 通过；`cargo test --workspace` 为 **862 passed / 0 failed / 11 ignored**（日志 `/tmp/opcua_server_views_workspace_test.log`）；其中 `comm-tui` 109 passed、`comm-points` 新增 `edit::tests::replace_views_adds_updates_deletes_and_validates` 1 个测试。Server TUI 改为 F1/F2/F3 三页：F2 用 Objects 节点树勾选对象/点位组成服务端 View 草稿，`s` 经 `comm_points::replace_views` 增量写回 `points.toml` 的 `[[views]]`（保留注释、`.bak`、原子替换、写前写后校验）并触发热重载；F3 只显示当前选中的单个 View 并在页内用 `[` / `]` 切换、按当前 View 重建节点树与订阅范围，失败回滚；无服务端 View 时回退 `All points (no View)` 全量树与全量订阅；Client TUI Watch View 不变。文档已同步 `docs/TUI-使用与测试.md`、`docs/服务端操作说明.md`、`docs/opcua_能力补全计划.md` 6.3。未在真实运行环境做 F2/F3 端到端手工验收（UaExpert/Windows 24h 等外部待确认项仍保持 `[?]`）。
- 前次已提交基线（DER CSR LibreSSL 兼容修复，2026-12-23，已提交为 `f757168`）：`cargo fmt --all -- --check`、`cargo check --workspace --all-targets`、`cargo clippy --workspace --all-targets -- -D warnings` 通过；默认 PATH（macOS `/usr/bin/openssl` LibreSSL 3.3.6）直接执行 `cargo test --workspace` 为 **855 passed / 0 failed / 11 ignored**（日志 `/tmp/opcua_libressl_der_workspace_test.log`）；按 CI `test` job 的 macOS 系统 OpenSSL 步骤执行 `PATH="/usr/bin:/bin:/usr/sbin:/sbin:$HOME/.cargo/bin" cargo test -p comm-opcua security::` 为 **51 passed / 0 failed**；新增 `security::ca::tests::sign_csr_accepts_der_request`，`security::approval::tests::rejects_ambiguous_uri_and_accepts_der_and_continues_batch` 在默认 PATH 下通过。
- 前次基线（T6.0 遗留事件洪泛压测治理，2026-12-23，已提交为 `eebd9d0`；提交前工作区验证于 `9e28389` + 改动）：`cargo fmt --all -- --check`、`cargo check --workspace --all-targets`、`cargo clippy --workspace --all-targets -- -D warnings` 通过；`PATH=/opt/homebrew/bin:$PATH cargo test --workspace` 连续两轮 **854 passed / 0 failed / 11 ignored**（日志 `/tmp/opcua_t60_residual_workspace_test.log`、`/tmp/opcua_t60_residual_workspace_test_round2.log`；当时默认 PATH 缺少 Homebrew，macOS LibreSSL 3.3.6 无法校验 DER CSR，随后已在当前修复中解决）；`event_burst_thousand_per_second_keeps_delivery_and_server_responsive` 单独 20 进程并发 20/20 均 `received=2000/2000, background=0`。
- 前次基线（T5.4-B 后续低层签名收敛，2026-12-23，已提交为 `9e28389`）：`cargo fmt --all -- --check`、`cargo check --workspace --all-targets`、`cargo clippy --workspace --all-targets -- -D warnings` 通过；`cargo test --workspace` 为 **854 passed / 0 failed / 11 ignored**（日志 `/tmp/opcua_t54c_workspace_test.log`）；`cargo tree -p comm-tui --depth 1 --edges normal` 不含 `open62541`，`crates/comm-tui/src` 与 `comm-tui/Cargo.toml` 中无 `open62541` / `ua::` 引用。
- 前次基线（T5.4 改造 B，2026-12-23，已提交为 `22dc398`；提交前工作区验证于 `1671f14` + T5.4-B 改动）：`cargo fmt --all -- --check`、`cargo check --workspace --all-targets`、`cargo clippy --workspace --all-targets -- -D warnings` 通过；`cargo test --workspace` 为 **854 passed / 0 failed / 11 ignored**（日志 `/tmp/opcua_t54b_workspace_test.log`，较改造 A 增加 2 个 `NodeRef` 单元测试）。`cargo tree -p comm-tui --depth 1 --edges normal` 不含 `open62541`，`crates/comm-tui/src` 与 `comm-tui/Cargo.toml` 中已无 `open62541` / `ua::` 引用。
- 前次基线（T5.4 改造 A，2026-12-23，已提交为 `1671f14`；提交前工作区验证于 `8a756bb` + T5.4-A 改动）：`cargo fmt --all -- --check`、`cargo check --workspace --all-targets`、`cargo clippy --workspace --all-targets -- -D warnings` 通过；`cargo test --workspace` 为 **852 passed / 0 failed / 11 ignored**（日志 `/tmp/opcua_t54a_workspace_test.log`）。本次仅收窄 8 处内部接口可见性（`authorization` / `data_source` 模块及 6 个 helper），无运行时行为变化。
- 前次基线（T8.2，2026-12-23，已提交为 `8a756bb`；提交前工作区验证于 `2e14e61` + T8.2 改动）：本次仅文档写入，未改 Rust 代码、依赖或行为，未重跑全量测试；最新代码测试基线为 T8.1 的 852 passed / 0 failed / 11 ignored（`/tmp/opcua_t81_workspace_test.log`）。文档中校验命令实际执行通过：`check_config`（`server_8840.toml`、`server-no-security.toml`、`client.toml`）、`check_points`（`points.toml`、`points-no-security.toml`）与 `opcua-server -- --profile no_security --check-security`。
- 前次基线（T8.1，2026-12-23，已提交为 `2e14e61`；提交前工作区验证于 `e79035a` + T8.1 改动）：`cargo fmt --all -- --check`、`cargo check --workspace --all-targets`、`cargo clippy --workspace --all-targets -- -D warnings` 通过；`cargo test --workspace` 为 **852 passed / 0 failed / 11 ignored**（日志 `/tmp/opcua_t81_workspace_test.log`）；交叉目标 `x86_64-pc-windows-gnu` 的 `cargo check --workspace --all-targets`、`cargo clippy --workspace --all-targets -- -D warnings`（均带 mingw 头文件参数）通过，7 个核心 crate 的 `cargo test --no-run` 交叉链接通过（未在 Windows 上运行，非 MSVC）；`cargo build --release -p opcua-server -p opcua-server-tui -p opcua-client-tui` 成功，`./scripts/release_smoke.sh target/release` 在 macOS arm64 release 上 PASS（TCP 可连接、日志无 panic、SIGTERM exit 0、两个 TUI 参数解析入口正常）；CI 新增 `windows`（windows-latest）与 `release`（ubuntu-22.04 / glibc 2.35）job，**尚未在 GitHub Actions 实跑**；详见 `docs/T8.1-CI平台与发布包验证.md`。
- 前次基线（T6.4，2026-12-23，已提交为 `e79035a`；提交前工作区验证于 `839066b` + 未提交 T6.4 改动）：`cargo fmt --all -- --check`、`cargo check --workspace --all-targets`、`cargo clippy --workspace --all-targets -- -D warnings` 通过；`cargo test --workspace` 为 **852 passed / 0 failed / 11 ignored**（日志 `/tmp/opcua_t64_workspace_test.log`）；`performance_baseline`（1k/10k 点位、5 客户端）17.50s 通过、0 错误，JSON/CSV 证据归档 `docs/T6.4-性能指标与基线/`；`scripts/compare_perf.py` 自对比通过。
- 已落地能力：OPC UA Server/Client、Browse/Read/Write、Subscription、重连与写入队列、认证与 ACL（含服务端 Browse/BrowseNext 裁剪）、Methods、Events、History、LDS/mDNS、运行时 NodeManagement 增量热更新、DTSP 适配器、按点位/数据源 FreshnessPolicy 陈旧判定、MQTT/Modbus 适配、Server/Client TUI；Server TUI F1/F2/F3（F2 组服务端 View 写回 `points.toml`，F3 单 View 数据页与订阅范围切换）。
- 前次基线（T6.3，2026-12-23，提交 `839066b`；提交前工作区验证于 `d1b04d2` + 未提交 T6.3 改动）：`cargo fmt --all -- --check`、`cargo check --workspace --all-targets` 通过；`cargo test --workspace` 为 **851 passed / 0 failed / 10 ignored**（日志 `/tmp/opcua_t63_workspace_test.log`）；新增 `apps/opcua-server/tests/multi_client.rs`：默认 1/5 客户端测试 **2 passed / 0 failed / 1 ignored**；ignored 完整故障组合在 macOS 本机 5 客户端（64.51s）与 20 客户端（68.93s）均通过，`order_violations=0`、清理后会话数=1、无残留进程，证据归档 `docs/T6.3-多客户端与故障组合/`；短时运行不等同于 24h 稳定性或 1k/10k 性能基线。
- 前次基线（T6.2，2026-12-22，提交 `d1b04d2`；提交前工作区验证于 `61b5105` + 未提交 T6.2 改动）：`cargo fmt --all -- --check`、`cargo check --workspace --all-targets` 通过；`cargo test --workspace` 为 **849 passed / 0 failed / 9 ignored**（日志 `/tmp/opcua_t62_workspace_test.log`，新增 `soak_24h_mixed` 为 ignored）；macOS 30s 短时冒烟通过（三类故障各 1 次，详见 T6.2 结论与 `docs/T6.2-Windows-24小时Soak运行计划.md`）；Windows 24 小时正式运行与 PowerShell 脚本 Windows 实跑待执行。
- 前次基线（T6.1，2026-12-22，commit `61b5105`）：`cargo test --workspace` 为 **849 passed / 0 failed / 8 ignored**（日志 `/tmp/opcua_t61_workspace_test.log`）；1 小时 Soak 通过（`[1000 点 / 3600s] 完成 3555 轮读写`，报告见 `docs/T6.1-1小时Soak基线.md`）。
- 前次全量验证（T6.0 阶段，2026-12-22，分支 `feat/reliability-hardening`，T6.0 提交）：`cargo fmt --all -- --check`、`cargo check --workspace --all-targets` 通过；父提交 `f31fc80` + T6.0 测试夹具改动时 `cargo test --workspace` 连续两轮 **834 passed / 0 failed / 8 ignored**（日志 `/tmp/opcua_t60_round1.log`、`/tmp/opcua_t60_round2.log`），`events` 单独连续 10 轮每轮 14 passed；并行会话提交 `ce21a4c` 收敛后 `cargo test -p opcua-server` 为 **184 passed / 0 failed / 5 ignored**（日志 `/tmp/opcua_t60_server_clean.log`）。注：收敛后尝试全量 `cargo test --workspace`（`/tmp/opcua_t60_round4_clean.log`）时，`comm-opcua --lib` 既有压测 `event_burst_thousand_per_second_keeps_delivery_and_server_responsive` 偶发失败（received=1767/2000 < 90%），单跑复测 1816/2000 通过；该失败在本次未改动的 `comm-opcua` 集成测试中，非 T6.0 测试夹具引入，需后续单独治理后再补干净全量轮。
- 前次基线（T5.3，2026-12-22，`main`，HEAD `094c200`，工作区干净）：`cargo test --workspace` 为 **832 passed / 0 failed / 8 ignored**（日志 `/tmp/opcua_t53_workspace.log`）。
- 更早基线（2026-12-22，`c17894b` + 工作区 T7 收尾/T1 身份严格匹配修订）：`cargo fmt --all --check`、`cargo check --workspace`、`cargo clippy --workspace --all-targets -- -D warnings` 全部通过；`cargo test --workspace` 为 **832 passed / 0 failed / 8 ignored**（日志 `/tmp/opcua_t1_identity_workspace.log`）。
- 历史基线（2026-12-21）：commit `8e95508` + 工作区未提交的 T0.1 格式/Clippy 修复为 **766 passed / 0 failed / 7 ignored**；该修复已提交为 `b2321ce`。后续 T1–T7 任务均在 `feat/reliability-hardening` 独立提交，不能把 766 当作最新 HEAD 的结果。

## 外部依赖与待确认项（`[?]`）

- [?] **真实 DTSP 后端手工验收（关联 T3.3 / T4.2 / T4.3）**：当前仅通过 fake DTSP producer 完成进程级端到端验证；待真实 DTSP 环境就绪后执行联调并补充验收记录。
- [?] **UaExpert 手工互操作验证（关联 T2.2）**：当前已通过 `asyncua 2.2.0` 验证 Browse/BrowseNext ACL 裁剪；本机未安装 UaExpert，需在可用环境补测。
- [?] **DTSP 真实类型样本确认（关联 T5.1 / T5.2）**：仓库内无真实 DTSP 数据模型，当前以 15 个契约样例为基线；嵌套结构、结构数组、可选字段、联合类型、结构体历史、类型成员嵌套对象/方法均标记延期，待真实业务样本确认后再决定是否进入 T5.2。
- [?] **Client TUI 逐点阈值同步（关联 T4.2）**：当前服务端 Read/Subscription 已启用逐点/数据源阈值，Client TUI 仍按客户端自身全局 `reliability.stale_after_ms` 展示陈旧状态；需确认是否需要让客户端感知服务端逐点阈值。
- [?] **Windows 24 小时 Soak 实测（关联 T6.2）**：测试场景、Windows 运行脚本与运行计划已落地；正式 24 小时运行及 PowerShell 脚本冒烟按约定只在 Windows 机器执行，完成后需回填 `summary.txt`/CSV 指标、commit SHA、机器规格、配置副本与证据目录；在此之前不视为 24 小时稳定性已通过。
- [?] **GitHub Actions Windows 与旧 GLIBC 发布包实跑（关联 T8.1）**：`windows`（windows-latest / MSVC）与 `release`（ubuntu-22.04 / glibc 2.35）job、`scripts/release_smoke.sh` 已落地，本机完成 Windows GNU 目标交叉编译检查与 macOS release 冒烟；两项 CI job 尚未在 GitHub 托管 runner 实跑，首次 push 后需确认结果；在此之前不视为 Windows MSVC CI 与 Linux 旧 GLIBC 发布包验证已通过。Windows 全量集成测试、证书 bash 脚本与 Windows 发布冒烟仍未覆盖；更老 GLIBC（< 2.35）未验证。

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
- [x] **T5.4 收敛 open62541 类型边界（已完成改造 A+B 及低层签名收敛，P1）**
    - 前置：用户确认 `docs/open62541-type-api-boundary-audit.md` 第 8 节的最小化方案与范围。
    - 改造 A（可独立执行）：`authorization` / `data_source` 降为 `pub(crate)`；`security` 的 `to_ua` / `load_certificate` / `server_trust_list` / `certificate_verification`、`reliability::wait_for_reconnection`、`PointMetadata::format_variant` 降为 `pub(crate)`；无行为变化。
    - 改造 B（涉及公共 API，需单独确认）：在 `comm-opcua` 增加最小 `ClientHandle` 与自有 `NodeRef`、协议无关 `NodeClass` 与归一化 `MethodCallError`，收敛 `QueuedWrite` 会话缓存字段后，移除 `comm-tui` 的 `open62541` 直接依赖；不改 `client/history.rs` 与 server 内部。
    - 不在本项内：通用 Adapter trait、双协议栈、async-opcua 实际切换、`client/history.rs` 重写。
    - 进展（2026-12-23，HEAD `8a756bb` + 未提交改动，已提交为 `1671f14`）：**改造 A 已完成**——`comm-opcua/src/lib.rs` 的 `authorization`、`data_source` 改为 `pub(crate)`；`security.rs` 的 `to_ua` / `load_certificate` / `server_trust_list` / `certificate_verification`、`reliability.rs` 的 `wait_for_reconnection`、`client/attributes.rs` 的 `format_variant` 改为 `pub(crate)`；`format_variant` 仅 `#[cfg(test)]` 集成测试使用，额外加 `#[cfg(test)]` 消除非测试构建 `dead_code` 警告。全工作区无外部调用者。验证：`cargo fmt --all -- --check`、`cargo check --workspace --all-targets`、`cargo clippy --workspace --all-targets -- -D warnings` 通过；`cargo test --workspace` **852 passed / 0 failed / 11 ignored**（`/tmp/opcua_t54a_workspace_test.log`）。
    - 进展（2026-12-23，基于 `1671f14` + T5.4-B 改动，已提交）：**改造 B 已完成**——`comm-opcua::client` 新增 `ClientHandle`（封装心跳探测与断开，`connect_checked` / `connect_with_discovery` 返回它）与 `NodeRef`（包装 `ua::NodeId`，提供文本解析/格式化、`as_string_id()`、`namespace_index()` 等）；`BrowseNode` 改为自有 `NodeClass` / `NodeRef`、`data_type: Option<NodeRef>` 并提供 `is_method()` / `is_variable()`；`StructSchema.encoding_id`、`MethodArgument.data_type` 改为 `NodeRef`；`MethodCallError::{Rejected, Protocol}` 归一化为 `status_code: u32` + `status_name: String` + `MethodCallFailure` / `message: String`，新增 `MethodValues` / `MethodOutputs` 包装方法参数与返回值，`PendingCall.values` 不再暴露 `ua::Variant`；`QueuedWrite.write` 改为私有；`unavailable_updates` / `points_for_subscription` 改为泛型以兼容自有节点类型；移除 `comm-tui` 的 `open62541` 直接依赖（无 dev-dependency，TUI 源码与测试均已迁移）；`client/history.rs`、server 内部模块与 `comm-opcua` 内部协议实现未改动。验证：`cargo fmt --all -- --check`、`cargo check --workspace --all-targets`、`cargo clippy --workspace --all-targets -- -D warnings` 通过；`cargo test --workspace` **854 passed / 0 failed / 11 ignored**（`/tmp/opcua_t54b_workspace_test.log`）；`cargo tree -p comm-tui --depth 1 --edges normal` 不含 `open62541`，`grep -rn -E "open62541|\bua::" crates/comm-tui/src crates/comm-tui/Cargo.toml` 无输出。低层客户端函数签名仍保留 `&AsyncClient` / UA 类型，TUI 通过 `ClientHandle`/`NodeRef` 的 `Deref` 过渡调用，未在本任务内继续扩大公共 API 改动。详见 `docs/open62541-type-api-boundary-audit.md` 第 8 节改造 B 实施记录。
    - 进展（2026-12-23，基于 `22dc398`，已提交）：**低层 `comm-opcua::client` 签名收敛已完成**——将 connection / attributes / browse / read / write / structure / call / diagnostics / events / subscription / write_queue（及 `run.rs`、`managed.rs` 内部调用）的 `&AsyncClient` 入参统一迁移为 `&ClientHandle`；`NodeId` 入参/返回值迁移为 `NodeRef`（单点参数接受 `impl Into<NodeRef>`，批量接口接受 `From<&Node>` 泛型以兼容协议级测试）；`browse_objects*` 返回 `HashMap<String, NodeRef>`，`BatchReadItem.node_id` / `BatchWriteItem.node_id` / `read_data_type` / `WriteTarget::to_node_id` / `resolve_replay_target` 改为 `NodeRef`；`PreparedWrite` 的 `node_id` / `value` 字段私有化，提供 `node_id()` 访问器；`ClientHandle::from_async` 仅保留给自定义 `ClientBuilder` 的协议级测试（`channel_renewal`）。TUI 不再需要把 `NodeRef` 转回 UA 类型；`comm-tui` 依赖边界保持不变。保留的协议级出口：`connect_sync` / `client/history.rs` / `transfer_subscriptions` 仍使用同步 `open62541::Client`，`call_method` 参数、`write_values`/`resolve_replay_target` 的写入值、`Batch*Item.status`、`write_failure_kind` 与 `event_filter_with_min_severity` 仍保留 UA 值/状态/filter 类型（属于协议适配层原始值边界，不新增包装层）。验证：`cargo fmt --all -- --check`、`cargo check --workspace --all-targets`、`cargo clippy --workspace --all-targets -- -D warnings` 通过；`cargo test --workspace` **854 passed / 0 failed / 11 ignored**（`/tmp/opcua_t54c_workspace_test.log`）。

---

## 6. P2 — 工业级长时间运行与并发验证

> 现状：已有 `apps/opcua-server/tests/stress.rs`（1k/10k 与 ignored soak）与 `scripts/monitor-process.sh`。

- [x] **T6.0 收口集成测试并发偶发超时**
    - 背景：T0.1 与 T2.3 中 `hot_reload`（5s 事件等待）和 `history`（30s 连接等待）在全量并发跑测时曾偶发超时，单跑均通过。
    - 动作：排查测试端口争用、进程启动竞态或共享资源瓶颈；必要时增加受控重试/显式端口同步或隔离配置，避免后续 soak 与 CI 噪音。
    - 验收：连续多轮 `cargo test --workspace` 零偶发超时。
    - 结论（2026-12-22，T6.0 提交基于 `ce21a4c`）：确认根因在测试夹具而非生产代码。① `free_port` 旧实现用 `TcpListener::bind(":0")` 探测空闲端口后再释放，多线程测试并发 `Command::spawn` 时，macOS 上 socket 创建到 `FD_CLOEXEC` 的窗口会让临时监听 socket 被兄弟 `opcua-server` 子进程继承；现场 `lsof` 捕获两个 `opcua-server` 进程同时持有同一 `127.0.0.1:28802` 监听 inode，被分配该端口的 Server 预检报 `Address already in use (os error 48)` 退出，测试端只能空等 30s/60s，表现为 `hot_reload` 5s 事件等待超时、`history` 连接超时/`BadConnectionRejected`。② 端口仅做进程内去重且取自 OS 临时端口段，并发 `cargo test` 进程与系统出站连接会争用。③ `hot_reload` 29 处事件/订阅等待仅 5s、`history` 连接等待 30s，并行跑测调度抖动下失败判定余量不足。
    - 修复（仅 `apps/opcua-server/tests/` 10 个文件，不改生产代码、依赖或公共 API；其中 `auth.rs` 超时常量适配已随并行提交 `ce21a4c` 一并入库，本提交补齐其余 9 个测试文件与 TODO）：`common::free_port` 改为 20000–29999 固定候选段 + 进程内 HashSet + 临时目录跨进程 PID claim（`$TMPDIR/opcua-lab-test-ports/<port>.claim`，Unix 用 `kill(pid,0)` 判活并清理陈旧声明，空内容 60s 宽限）+ 回环 `TcpStream::connect_timeout` 探测，不再在测试进程创建临时监听 socket；新增 `bind_ephemeral` 与 `spawn_lock`，让 `fault.rs`/`write_queue.rs` 的辅助监听与 `spawn_server_with_args` 的 `Command::spawn` 互斥；`reconnect.rs` 删除重复端口分配器并复用 `common::free_port`；`wait_connectable_with` 预算改为 `CONNECT_TIMEOUT=60s` 并记录探测次数；新增 `NOTIFICATION_TIMEOUT=15s`，替换 `hot_reload` 29 处 5s 等待与 10s 日志等待，以及 `events`/`auth`/`grouping`/`stale_threshold`/`subscription` 的通知等待；`spawn_server_with_args` 将服务端 stdout/stderr 落盘至临时目录 `server.log`（原为 `Stdio::null`），`TempConfig::drop` 支持 `OPCUA_TEST_KEEP_CONFIG=1` 保留排障。
    - 验证：`cargo fmt --all -- --check` exit 0；`cargo check --workspace --all-targets` 通过；父提交 `f31fc80` + 测试夹具改动时 `cargo test --workspace` 连续两轮 **834 passed / 0 failed / 8 ignored**（`/tmp/opcua_t60_round1.log`：`history` 19 passed/~14s、`hot_reload` 40 passed/11.77s；`/tmp/opcua_t60_round2.log`：`history` 19 passed/14.79s、`hot_reload` 40 passed/11.75s）；`events` 连续 10 轮每轮 14 passed；并行会话提交 `ce21a4c` 收敛后 `cargo test -p opcua-server` **184 passed / 0 failed / 5 ignored**（`/tmp/opcua_t60_server_clean.log`，`hot_reload` 40 passed/11.75s、`history` 19 passed/21.80s、`events` 14 passed/7.58s）；同期全量 `cargo test --workspace` 在未改动的 `comm-opcua --lib` 既有压测 `event_burst_thousand_per_second_keeps_delivery_and_server_responsive` 上偶发失败（1767/2000 < 90%，单跑复测 1816/2000 通过，`/tmp/opcua_t60_round4_clean.log`），非 T6.0 夹具回归，后续单独治理。
    - 备注：未修改生产 Server 逻辑、未删/忽略任何测试、未改变业务断言；仅调整测试端口同步、启动互斥、观测日志与失败判定预算。
    - 遗留事件洪泛压测治理（2026-12-23，已提交为 `eebd9d0`）：确认根因是 open62541 默认 `UA_ServerConfig.queueSizeLimits.max = 100`，客户端请求的 400 队列被服务端协商压到 100；在 1000 条/秒、100ms 发布周期下每周期正好约 100 条，任何调度抖动都会溢出并产生 EventOverflow。修复：vendored `ServerBuilder` 新增 `max_monitored_item_queue_size`，`comm-opcua` 的 `build_server` 将上限放宽到 1000；压测洪泛前断言标准节点 `Server_ServerCapabilities_MaxMonitoredItemsQueueSize == 1000`，保留 `queue_size = 400`。验证：单跑及 20 进程并发 20/20 均收到 2000/2000、background=0；`cargo fmt --all -- --check`、`cargo check --workspace --all-targets`、`cargo clippy --workspace --all-targets -- -D warnings` 通过；`cargo test --workspace` 连续两轮 **854 passed / 0 failed / 11 ignored**（`PATH=/opt/homebrew/bin:$PATH`，日志 `/tmp/opcua_t60_residual_workspace_test.log`、`/tmp/opcua_t60_residual_workspace_test_round2.log`）。未删/忽略测试，事件业务语义不变。
- [x] **T6.1 建立可重复的 1 小时 Soak 基线**
    - 执行：
        ```bash
        STRESS_SOAK_SECS=3600 cargo test -p opcua-server --test stress soak -- --ignored --nocapture
        ./scripts/monitor-process.sh "$(pgrep -n opcua-server)" 1 3600 > soak-1h.csv
        ```
    - 若测试会启停子进程，先确认 `pgrep` 命中被测 Server PID（必要时从测试日志打印 PID）。
    - 验收：记录 CPU 平均/峰值、RSS 平均/峰值、错误数、重连次数；无持续 RSS 增长、无残留任务/重复订阅；结束后正常退出。
    - 结论（2026-12-22，HEAD `7f97a7a` + 未提交 `apps/opcua-server/tests/stress.rs` 改动）：通过。Soak 运行 **3602.28s**，完成 **3555 轮**（每轮 1000 点批量读 + 1 点写 + 回读），**0 错误、0 失败、exit 0**；平均 CPU **1.89%**、峰值 **3.03%**（单核基准），平均 RSS **17,489 KB**、峰值 **66,896 KB**（启动瞬态），20 分钟后稳定在约 **14,509–14,588 KB**，无持续 RSS 增长；Server `WriteAudit` 3555/3555 accepted，日志无 warning/error/拒绝；结束时无残留 `opcua-server`/测试/监控进程。重连为 0（本用例未注入断线）；本用例不创建 Subscription，订阅残留清理由订阅测试与 T6.3 覆盖，不等同于工业级稳定性验收。
    - 测试配置修复：T4.2 默认 10s 陈旧阈值会使未持续写入的 999 个静态点在 10s 后按设计降为 `Uncertain`，旧断言将其判为读失败；`stress.rs` 为 Soak 临时配置追加 `[connections.opcua.reliability] stale_after_ms = 604800000`（7 天上限），未改生产代码/断言、未删/忽略测试。
    - 执行环境与证据：本机 macOS 空闲会休眠，首次未防护运行在 1467.02s 因宿主休眠失败（`BadServerNotConnected`，CSV 出现 61s/498s 缺口），有效运行使用 `caffeinate -dimsu -t 3720` 防休眠；本机 `ps -o rss,%cpu` 对后台进程返回 0，改用同 schema 的 `libproc` 采样（`monitor-process-libproc.py`）。证据归档 `docs/T6.1-1小时Soak基线/`（`soak-1h.csv` 3580 样本、`soak-1h.log`、`server.log`、`metadata.txt`、配置副本、`stress.rs.patch`、`attempt1-host-sleep/`），完整报告见 `docs/T6.1-1小时Soak基线.md`。
    - 验证：`cargo fmt --all -- --check`、`cargo check --workspace --all-targets` 通过；`cargo test --workspace` **849 passed / 0 failed / 8 ignored**（T6.0 阶段偶发的 `event_burst_thousand_per_second_keeps_delivery_and_server_responsive` 本轮未复现，该既有偶发问题仍需单独治理）。
- [x] **T6.2 增加 24 小时运行计划（非每次 PR 必跑）**
    - 作为手动/夜间任务运行，覆盖稳定订阅、批量读取、低频写入、周期断网恢复、Server 重启、增量热更新。
    - 验收：留存 CSV、日志、commit SHA、机器规格与配置副本；发现资源增长需定位到具体任务/订阅/缓存。
    - 结论（2026-12-22，HEAD `61b5105` + 未提交 T6.2 改动，随后提交为 `d1b04d2`）：已落地完整运行计划与可执行场景，**正式 24 小时运行按约定只在 Windows 机器执行，尚未执行，不视为 24 小时稳定性已通过**。交付：① `apps/opcua-server/tests/soak_24h.rs`（`soak_24h_mixed`，`#[ignore]`，默认 `SOAK24_SECS=86400` / `SOAK24_POINTS=1000` / 3h 故障轮转）：真实 `opcua-server` + 临时配置与端口 + 可冻结 TCP 代理；全点位 `ManagedConnection` 订阅 + 独立工作连接，每 5s 全点位批量读（任一非 Good 失败）、每 30s 低频写+订阅通知+回读校验、每 600s `progress`；故障按 `network`（冻结 15s→恢复）/`reload`（原子增删 `HotSpare`→验证增量热重载日志、连接/断线/恢复计数不变、点位可发现、订阅持续通知）/`restart`（kill→1s→同配置同端口重启→重连并验证写入通知）轮转，24h 内保证 3 次网络、2 次热更新、2 次重启；写出 `events.log`/`server.pid`/`config_dir.txt`/`points_initial.toml`；临时配置 `stale_after_ms=604800000` 避免静态点按默认 10s 陈旧阈值降级。② `scripts/run_soak_24h.ps1`（纯 ASCII、PowerShell 5.1、Windows-only）：`-ConfigurePower` 关闭 AC 待机/休眠/显示器/磁盘超时；采集 commit/分支/工作区/OS/CPU/内存/Rust/电源元数据；`Start-Process` 启动 `cargo test`，1Hz 采样 `server.pid` 对应进程 CPU 差值（单核 100% 口径）与 `WorkingSet64/1024` 写 `soak-24h.csv`；看门狗 `DurationSeconds + WatchdogSlackSeconds`（默认 +2h）终止本次进程树；`finally` 归档配置与 `server.log` 并输出 `summary.txt`，仅 exit 0 + `phase=complete` + 未触发看门狗才判 PASS；产物目录 `.gitignore` 忽略 `/artifacts/`。③ `docs/T6.2-Windows-24小时Soak运行计划.md`：场景设计、Windows 前置条件、短时冒烟与正式命令、Task Scheduler 示例、产物清单、验收标准、资源增长定位与限制说明。
    - 验证（macOS 本机短时冒烟 + 静态检查）：30s 冒烟（`SOAK24_FAULT_INTERVAL_SECS=8`、`SOAK24_NETWORK_FAULT_SECS=4`、读写/进度间隔 2s/2s/5s）在 36.53s 内退出码 0，`events.log` 记录 `phase=complete elapsed_s=32 reads=10 read_points=10000 writes=13 good_updates=2013 bad_updates=2000 connected=3 disconnected=1 recovering=2 worker_reconnects=2 network_faults=1 reload_faults=1 restart_faults=1 spare_present=true`；`server.log` 出现增量应用日志且 error/warn/panic/拒绝/失败 为 0，无残留 `opcua-server`/`soak_24h` 进程。`cargo fmt --all -- --check`、`cargo check --workspace --all-targets` 通过；`cargo test --workspace` **849 passed / 0 failed / 9 ignored**（日志 `/tmp/opcua_t62_workspace_test.log`）。PowerShell 脚本已逐行静态审查（修正 `Select-String -Quiet` 布尔判定、嵌套引号与时间戳强转等兼容点），但本机无 PowerShell/Windows，未实际执行，不能声称通过 Windows 验证。
    - 待执行（外部环境，已在 `[?]` 跟踪）：Windows 上先跑 §3.1 短时冒烟，再执行 `.\scripts\run_soak_24h.ps1 -ConfigurePower` 完成 24 小时运行并归档回填；24h 实测完成前不将本项视为工业级长期稳定验收通过。
- [x] **T6.3 扩展多客户端与故障组合场景**
    - 逐步验证 1/5/20 个客户端并发读写订阅，组合单客户端断开、Server 重启、证书轮换、热更新、慢消费者与客户端退出。
    - 验收：检查写入顺序、订阅恢复、会话/监控项清理与资源曲线；与纯 PointStore Criterion 基准分开统计。
    - 结论（2026-12-23，HEAD `d1b04d2` + 未提交 T6.3 改动，随后提交为 `839066b`）：已落地 `apps/opcua-server/tests/multi_client.rs` 与报告 `docs/T6.3-多客户端与故障组合验证.md`，**仅测试文件、文档与证据，未修改生产代码或依赖**。设计：每个客户端 = 全点位 `ManagedConnection` 订阅 + 独立批量读/单点写工作连接 + 共享订阅统计（按写入者序号检查通知单调不回退；链路断开发出的 Bad 补齐不计为失败）；管理连接读 `server_session_count`、写 `Ping` 触发托管连接优雅退出、验证热更新点位与最终值回读。默认非 ignored 测试覆盖 1/5 客户端无安全通道并发读写订阅、顺序校验、优雅断开与会话数回到 1、最后写入值回读一致。ignored 完整故障组合（默认 20 客户端，支持 `MC_CLIENTS=5/20` 等参数，Basic256Sha256/SignAndEncrypt + 测试证书）依次注入：单客户端正常断开（会话数立即清理）、慢消费者（仅托管订阅经可冻结代理，4s 后独立线程自动解冻；其余客户端写入推进且零重连）、热更新增删 `HotSpare`（日志确认增量应用、零重连、可发现/可写可读/可移除）、服务端证书轮换（覆盖 `pki/server.der|key`、等待 `[CertReload]` 重启、全部托管/工作连接重连并恢复会话与订阅）、客户端异常退出（直接丢弃连接不发送 CloseSession，仅断言 Server/其余客户端正常，不假设残留会话立即清理）、Server 重启（强杀→感知中断→1s→同配置同端口重启→恢复会话/订阅/顺序）；收尾稳态与优雅清理回落到 1 个会话。资源曲线由测试内 1Hz 采样 Server 进程 CPU（单核 100% 口径）与 RSS（macOS libproc / Linux /proc）写入 `resources.csv`。
    - 验证：`cargo fmt --all -- --check`、`cargo check --workspace --all-targets` 通过；`cargo test --workspace` **851 passed / 0 failed / 10 ignored**（`/tmp/opcua_t63_workspace_test.log`；新增默认 1/5 客户端测试通过、`multi_client_fault_combo` 为 ignored）。macOS 本机 ignored 完整故障组合：5 客户端默认稳态 5s 通过（64.51s，`writes_ok=419 reads_ok=121 read_points=2420 sub_good=1502 sub_bad=168 order_violations=0`，CPU avg/peak 7.41%/49.51%，RSS avg/peak 50,491.8/60,368 KB，证据 `docs/T6.3-多客户端与故障组合/clients5/`）；20 客户端默认参数通过（68.93s，`writes_ok=1767 reads_ok=554 read_points=11080 sub_good=27016 sub_bad=798 order_violations=0`，CPU avg/peak 17.96%/99.77%，RSS avg/peak 33,358.8/61,920 KB，证据 `docs/T6.3-多客户端与故障组合/clients20/`）；两次均 `result=PASS`、清理后会话数=1、无残留 `opcua-server`/测试进程。异常退出阶段观测到旧会话残留（5 客户端时 `Some(9)` vs 预期 7；20 客户端时 `Some(39)` vs 预期 37），由后续 Server 重启清空；热更新与慢消费者隔离阶段验证零重连。
    - 限制：仅约 65–70s 短时运行，未执行 24h 连续运行（T6.2 Windows）或 1k/10k 点位性能基线/延迟分布/吞吐量统计（T6.4，且需与纯 PointStore Criterion 基准分开）；测试内采样任务与客户端共享 LocalSet，证书轮换阻塞式安全建连期间约 10s 采样缺口，不代表 Server 停止响应；默认测试为无安全 1/5 客户端，完整安全故障组合要求至少 4 个角色未单独跑单客户端；未在 Windows 执行。
- [x] **T6.4 完善性能指标输出**
    - 统一输出 CSV/JSON：启动到可连接时间、Browse 发现时间、单点/批量 Read/Write 延迟、订阅首次/变更通知延迟、多客户端吞吐与错误率。
    - 验收：至少留存 1k/10k 点位基线，支持跨 commit 对比。
    - 结论（2026-12-23，HEAD `839066b` + 未提交 T6.4 改动）：通过。新增 `apps/opcua-server/tests/performance.rs`（`performance_smoke_outputs_json_and_csv` 默认运行校验 schema；`performance_baseline` 为 `#[ignore]` 手动采集 1k/10k + 多客户端负载），统一写出 `performance.json` / `performance.csv`；新增 `scripts/compare_perf.py` 按 `(points, clients)` 输出跨 commit 指标差值与缺失场景提示；`.github/workflows/bench.yml` 新增 `performance_baseline` 步骤上传 `performance-<os>` artifact，`docs/CI-与性能基准.md` 同步说明。仅新增测试/脚本/文档、`opcua-server` dev-dependencies（`serde`、`serde_json`），未修改生产代码、公共 API 或协议栈行为；与纯 `PointStore` Criterion 基准分开统计。
    - 基线（macOS M3 8 核 / 16 GiB / macOS 27.3 arm64 / debug / loopback / security=None，`PERF_POINTS=1000,10000`、`PERF_CLIENTS=5`、`PERF_LOAD_MS=3000`，17.50s，两场景 0 错误）：1k / 10k 点位启动到可连接 1432.934 / 1324.155 ms；Browse 发现 258.551 / 2452.931 ms；单点读 avg 0.044 / 0.063 ms、单点写 avg 0.043 / 0.081 ms；批量读 avg 2.448 / 30.516 ms（408,427 / 327,694 点/s）；批量写 avg 6.715 / 89.976 ms（148,911 / 111,140 点/s）；订阅首次收齐 106.920 / 621.015 ms、变更通知 avg 100.314 / 99.881 ms（发布间隔 100ms）；5 客户端读/写各 5,404.02 / 5,003.36 ops/s，错误率 0。证据归档 `docs/T6.4-性能指标与基线/`（`performance.json`、`performance.csv`、`run.log`），完整报告见 `docs/T6.4-性能指标与基线.md`。
    - 验证：`cargo fmt --all -- --check`、`cargo check --workspace --all-targets`、`cargo clippy --workspace --all-targets -- -D warnings` 通过；`cargo test --workspace` **852 passed / 0 failed / 11 ignored**（日志 `/tmp/opcua_t64_workspace_test.log`，新增 smoke 通过、`performance_baseline` 为 ignored）；`scripts/compare_perf.py` 自对比 2 场景匹配、delta +0.0%。限制：单轮采样、启动为单样本且 `wait_connectable` 探测粒度 300ms；仅 macOS 本机 debug loopback 5 客户端，未含故障注入与 CPU/RSS 曲线；Windows 24h 与外部待确认项仍保持未完成。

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

- [x] **T8.1 补齐 CI 平台覆盖与构建产物校验**
    - 评估增加 Windows CI 构建与核心单测（当前 CI 仅覆盖 Ubuntu 与 macOS）。
    - 确认交叉编译/发布包在目标环境（含老版本 GLIBC 场景）的可运行性与启动冒烟测试。
    - 结论（2026-12-23，提交前 HEAD `e79035a` + T8.1 改动；已提交为 `2e14e61`）：代码、脚本与 CI 配置已落地，**托管 runner 实跑仍为外部待确认**（见 `[?]`）。① 修复 3 个 Windows 编译问题：`crates/comm-opcua/examples/signal_check.rs` 的 `libc` 仅 Unix 使用（非 Unix 占位 main）、`crates/comm-tui/src/process.rs` 测试模块改 `cfg(all(test, unix))`、`apps/opcua-server-tui/src/main.rs` 的 `Instant` 移入 Unix 函数。② `.github/workflows/ci.yml` 新增 `windows` job（`LIBCLANG_PATH` + `cargo build --workspace --all-targets` + 7 个核心 crate 单测）与 `release` job（ubuntu-22.04 / glibc 2.35 release 构建 + 冒烟），并修正原有 macOS 证书步骤的 YAML 块标量写法；Ruby Psych 解析 4 个 job 通过。③ 新增 `scripts/release_smoke.sh`（Unix，需 bash + python3）：临时配置 + 动态端口启动 release `opcua-server --source static`，检查 TCP 可连接、无 panic、SIGTERM 10 秒内 exit 0，并用非法参数确认两个 TUI 参数解析入口。④ 本机验证：`cargo fmt --all -- --check`、`cargo check --workspace --all-targets`、`cargo clippy --workspace --all-targets -- -D warnings` 通过；`cargo test --workspace` **852 passed / 0 failed / 11 ignored**（`/tmp/opcua_t81_workspace_test.log`）；`x86_64-pc-windows-gnu` 交叉 `check` / `clippy -D warnings` / 7 个核心 crate `cargo test --no-run` 通过（GNU 目标、未运行，非 MSVC）；release 构建 4m46s 成功，macOS arm64 冒烟 PASS。⑤ 未验证：GitHub Actions `windows`/`release` 实跑、Windows MSVC 本机测试、Windows 完整集成测试与发布冒烟、glibc 2.35 之前的老发行版；报告见 `docs/T8.1-CI平台与发布包验证.md`。
- [x] **T8.2 完善升级与回滚指引**
    - 记录 `open62541-sys` 升级回归清单（重点回归 `auth`、`write_queue`、`reconnect` 与 `browse_acl` 内部布局依赖）。
    - 补充配置变更校验与异常回滚操作说明。
    - 结论（2026-12-23，提交前 HEAD `2e14e61` + T8.2 改动；已提交为 `8a756bb`）：新增 `docs/T8.2-升级与回滚指引.md`，并在 `docs/README.md`、`README.md`、`docs/服务端操作说明.md`、`docs/安全配置与多实例.md` 增加入口/交叉链接。① 升级清单记录当前 `open62541 = "=0.12.1"` / `open62541-sys = "=0.6.5"` pin、vendored fork（`crates/open62541`，workspace exclude）及补丁范围，逐项列出 `service_hook.rs` 的 `#[repr(C)] ServiceDescription` 与 `getServiceDescription`、`browse_acl.rs` 的 `RawSessionPrefix`/`BrowseResponsePrefix`/`UA_Server_getConfig.accessControl.allowBrowseNode`、`lds_server.rs` 的 FindServers 钩子、`authorization.rs` 的 `AccessControl::apply` 回调/PKI 字段、`write_queue` 二进制帧探测与 `reconnect` 回归、fork 事件回调 `UA_KeyValueMap` 与自定义类型补丁；给出升级步骤、定向测试命令（`auth` 3、`write_queue` 11、`reconnect` 22 等）与失败回退门槛。② 配置回滚指引覆盖 `active.toml`、入口 `server_8840/8841/no-security`、`server_common.toml`、`points.toml`、`client.toml`、`config/pki`、`client_project.toml` 的校验方式、生效范围、备份来源与回滚步骤；明确 `.bak`（固定名会被覆盖）与 `.bak.<时间戳>` 备份差异、`server_common.toml`/`active.toml` 不热监听需重启、整代重建失败时进程存活但服务等待下一次文件变化、证书/私钥必须成对恢复。③ 本次仅文档改动，未改 Rust 代码、依赖或行为，未重跑全量测试；实际执行文档中的校验命令 `check_config`（3 份配置）、`check_points`（2 份点位）、`opcua-server -- --profile no_security --check-security` 均通过。④ 未改变外部待确认项（UaExpert Browse/BrowseNext 手工验证、真实 DTSP 等）。

---

## 9. P1 — Point 点位领域模型完善与跨模块实施（T9）

> 涉及：`crates/comm-points/`、`crates/comm-core/`、`crates/comm-opcua/`、`crates/comm-dtsp-source/`、`crates/comm-mqtt/`、`crates/comm-modbus/`、`crates/comm-simulation/`、`crates/comm-tui/`、`config/`、`docs/`。
> 设计文档：`docs/Point-领域模型设计.md`；配置说明：`docs/点位配置说明.md`；类型矩阵：`docs/类型兼容矩阵.md`；DTSP 契约：`docs/DTSP-点位映射契约.md`。

- [x] **T9.0 代码审计与设计确认**
    - 审计 `comm-points` / `comm-core` / 各通信适配器 / `comm-tui` / `config` / `docs` / `TODO.md` 的现有实现；确认依赖方向为 `comm-points ← comm-core ← 适配器`，为避免循环依赖将协议无关领域原语落在 `comm-points::domain` 并由 `comm-core` 重导出（已在设计文档记录为合理调整）。
    - 输出 `docs/Point-领域模型设计.md`，明确 IoType/DataType 职责、AccessLevel/UserAccessLevel、EngineeringUnit、EngineeringRange/WriteLimits 与旧 `limits` 迁移规则。
- [x] **T9.1 IoType 与 DataType 完善**
    - 保留 `PointIoType` / `PointDataType` / `PointValue`；新增 `PointIoType::accepts_data_type` 兼容矩阵（AI/AO 允许 Double/Int32/Int64/DoubleArray/Int32Array；DI/DO 允许 Boolean/Int32/Int64/Int32Array/Enum；String/Struct/Structure 与任意 IoType 不兼容），校验统一在 `comm-points/src/validator.rs` 执行并提示允许类型；扩展方式为单点维护矩阵。
    - 验证：`comm-points` 单测 90 passed（含 AI+Double、AO+Double、DI+Boolean、DO+Boolean、AI+Int32、非法组合、数组/枚举/结构兼容性与结构字段校验）。
- [x] **T9.2 AccessLevel 权限模型完善**
    - 新增领域类型 `AccessLevel` / `UserAccessLevel`（`AccessLevel ∩ read_roles/write_roles`）；`PointMetadata.writable` 移除，改用 `access: AccessLevel`；OPC UA 正确映射 `AccessLevel` 与 `UserAccessLevel` 属性（`bits()` 0x01/0x02）；所有已登记点位（含无角色限制点位）统一登记 `NodePolicy`；`authorization.rs` 统一 `read_allowed` / `write_allowed` / History 权限。
    - `PointStore::write_external` 统一执行 `AccessLevel.can_write()` + 数值标量 `WriteLimits`；MQTT 下行经同一入口；DTSP 写回 `MappedPoint::writable` 来自 `access_level()` 且 `validate_write` 复核范围；Modbus 无独立外部写入入口、Simulation 仅内部 `update()`，无需改动（已记录原因）。
    - 验证：`apps/opcua-server/tests/auth.rs` 新增角色权限集成测试（AccessLevel/UserAccessLevel bits、已授权用户边界值写入、越界拒绝且值不变、只读点位拒绝、未授权用户拒绝）；`comm-mqtt` 新增只读点位与越界拒绝测试；`comm-dtsp-source` 新增越界写回丢弃测试。
- [x] **T9.3 EngineeringUnit 完善**
    - 新增 `EngineeringUnit { display_name, code, namespace_uri }` 与 `ENGINEERING_UNIT_NAMESPACE_URI`；`code > 0` 自动带 UNECE CEFACT 命名空间；保留 `engineering_unit` / `engineering_unit_id` 配置兼容；OPC UA `EUInformation` 映射（`namespaceUri` / `unitId` / `displayName` / `description`），无编码时 `namespaceUri` 为空；明确不做自动单位换算。
    - 验证：`comm-points` 单位测试（名称/编码/命名空间、无编码空命名空间）与 `comm-opcua` `engineering_range_and_write_limits_are_mapped_separately` 中 `°C/4408652`、`m³/h/4738` EUInformation 断言通过。
- [x] **T9.4 EngineeringRange 与 WriteLimits 分离**
    - 新增 `EngineeringRange { low, high }`（仅映射 `AnalogItemType` 的 `EURange`，不参与写入）与 `WriteLimits { min, max }`（仅数值标量外部写入校验，含边界，越界 `OutOfRange` / UA `BadOutOfRange`）；旧 `limits` 等值映射为两者、加载时输出 stderr 弃用警告、禁止与任一字段同层混用、TUI 编辑新字段时就地迁移；`effective_write_limits` 保留 `write_limits > 旧 limits > simulation.min/max` 回退，`effective_engineering_range` 不回退 simulation。
    - 更新 `config/points.toml`、`config/points-no-security.toml`、`docs/dtsp_points_sample.toml` 为 `[points.engineering_range]` low/high + `[points.write_limits]` min/max；热更新将工程属性/单位编码变化识别为增量元数据更新。
    - 验证：`check_points` 三个示例配置均通过；`comm-opcua` 集成测试覆盖 EURange 仅来自工程量程、无 EURange 的仅 write_limits 点位、150 允许 / 150.1 与 200 与 -0.1 拒绝、仅量程时 999 允许、Int32 100 允许 / 101 与 -1 拒绝；`hot_update` 新增工程属性和单位编码变更分类测试。
- [x] **T9.5 跨模块统一接入**
    - `comm-points`：`domain.rs`、配置字段/访问方法、校验与加载警告、TUI 字段编辑与迁移。
    - `comm-core`：`PointMetadata` 重构并重导出领域类型、`PointStore::write_external` 新语义；协议无关。
    - `comm-opcua`：AccessLevel/UserAccessLevel、EUInformation/EURange、热更新、元数据映射与集成测试。
    - `comm-dtsp-source`：写回 `validate_write` 复核类型与 `WriteLimits`，`writable` 来自 `AccessLevel`。
    - `comm-mqtt`：下行写回本就走 `PointStore::write_external`，无旁路；测试夹具适配并补权限/写入限制测试。
    - `comm-modbus`：无独立外部写入入口，仅机械适配 `tests/e2e.rs` 的 `PointMetadata` 字面量。
    - `comm-simulation`：仅生成 Double 仿真值并经内部 `update()` 写入，非外部写入入口，无需修改。
    - `comm-tui`：Point page 展示 IoType、DataType、单位与 `Ranges` 分区（Engineering range / Write limits），支持编辑、旧 `limits` 兼容展示与解析测试。
- [x] **T9.6 测试和回归**
    - 全量验证（2026-12-22，分支 `reliability-hardening`）：`cargo fmt --all -- --check` 通过；`cargo check --workspace --all-targets` 通过；`cargo clippy --workspace --all-targets -- -D warnings` 通过；`cargo test --workspace` **849 passed / 0 failed / 8 ignored**（48 个测试套件，日志 `/tmp/opcua_t9_workspace.log`）。
    - 覆盖：类型合法/非法组合与数组/枚举/结构兼容；AccessLevel/UserAccessLevel 与角色权限、不同入口权限一致；单位与 EUInformation、EURange 映射；EngineeringRange/WriteLimits 上下限、边界值、越界、量程与写入限制不同；OPC UA Browse/Read/Write/Subscription、MQTT 发布/订阅、Modbus 映射、DTSP 读写、PointStore 更新、仿真更新、配置加载与热更新回归。
    - 配置示例加载：`config/points.toml`、`config/points-no-security.toml`、`docs/dtsp_points_sample.toml` 经 `cargo run -q -p comm-points --example check_points -- <path>` 全部“点位配置检查通过”。
