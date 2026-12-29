# OPC UA Lab — TODO

> 本清单以 `feat/reliability-hardening` 当前代码与 `docs/成熟度与演进路线.md`、`docs/migration/08-final-migration-report.md`、`docs/DTSP对接收敛目标.md` 为基准整理。
>
> **目标不是补齐 OPC UA 全部规范，而是把当前 OPC UA DA + 常用服务子集做成可长期运行、可集成 DTSP 的通信组件。**
>
> 状态标记：`[ ]` 未开始 · `[x]` 已完成 · `[~]` 进行中 · `[?]` 需要业务/外部环境确认  
> 优先级：`P0` 正确性/安全边界 · `P1` 业务集成 · `P2` 稳定性/性能 · `P3` 交付运维

## 当前基线（2026-12-26，T14/T15 增量完成并提交）

- 分支：`feat/reliability-hardening`；已提交基线 HEAD `528e5e6 feat: add structure method args and history capability checks`（含 Server TUI `Sessions 0` 会话计数修复与回归、T14 事件历史能力核对与拒绝回归、T15 Methods 结构体输入/输出参数扩展、`stale_threshold` 偶发用例确定性修复及文档同步）；已提交 `5b9794f`（T15 Methods 写入接入共享 `WriteBackQueue` + fake DTSP 端到端回归）；已提交 `60dfd17`（T17 多订阅端事件洪泛回归）；当前工作区为 T17 SQLite 历史强杀断电恢复回归（`sqlite_history_recovers_after_abrupt_kill`）与文档同步（待审核/提交）；`config/points.toml` 为用户本地未提交改动，不纳入本轮提交。
- 协议栈：`async-opcua = { version = "=0.20.1", features = ["all"] }`（lib 名 `opcua`）+ Tokio；`open62541`/`open62541-sys`/`crates/open62541` 已移除，无 vendored fork。
- Workspace 成员：`crates/{comm-config,comm-points,comm-core,comm-simulation,comm-opcua,comm-mqtt,comm-modbus,comm-tui}`、`apps/{opcua-server,opcua-client,opcua-client-tui,opcua-server-tui,opcua-lds}`；`crates/comm-dtsp-source` 已删除。
- 验证（含 Server TUI 会话计数修复、T14/T15 增量与 `stale_threshold` 修复）：`cargo fmt --all -- --check`、`cargo clippy --workspace --all-targets --offline -- -D warnings` 通过；`PATH=/opt/homebrew/bin:$PATH cargo test --workspace --offline` 为 **704 passed / 0 failed / 7 ignored**（macOS 本机 debug 构建；日志 `/tmp/opcua_t17_sqlite_recovery_workspace.log`）。本轮新增/补充：`crates/comm-opcua/tests/methods.rs::methods_support_structure_input_output_and_reject_invalid`（结构体方法输入/输出编解码与失败不落库）、`comm-points` 结构方法配置校验 2 个单测、`comm-opcua/tests/events.rs` InView/RelatedTo 明确返回 `BadHistoryOperationUnsupported` 回归、`apps/opcua-server/tests/dtsp.rs::dtsp_method_write_is_forwarded_to_write_back`（方法写入进入 DTSP 写回队列）、`comm-opcua/tests/events.rs::event_flood_is_delivered_to_multiple_subscribers`（2 订阅端同时接收 2000/2000 条、EventId 不重复）、`apps/opcua-server/tests/history_recovery.rs::sqlite_history_recovers_after_abrupt_kill`（真实 Server 子进程强杀后 SQLite integrity ok、重启恢复行数与顺序一致）；`comm-opcua/tests/stale_threshold.rs::stale_notification_respects_long_publish_interval_and_is_not_repeated` 改为先以明确源时间戳写入再建订阅、Good 用 Read 校验并只等待 Uncertain，连续 5 轮通过。此前会话计数基线为 698 passed / 0 failed / 7 ignored（日志 `/tmp/opcua_session_count_workspace.log`，含 `server_diagnostics::session_count_diagnostic_tracks_connected_clients`）。按时间顺序的既有验证：`stress::stress_1000_points` 默认通过；`stress::stress_10000_points --ignored` 通过（45.37s）；`STRESS_SOAK_SECS=30 stress::soak_read_write --ignored` 通过（30 轮，30.58s）；`soak_24h::soak_24h_mixed --ignored` 仅做 55s macOS 冒烟通过（测试 62.22s，network/reload/restart=1/1/1）；`STRESS_SOAK_SECS=3600 stress::soak_read_write --ignored` 正式 1h Soak 通过（测试 3603.36s，3540 轮，0 错误；CPU 平均 6.58%/峰值 13.93%，RSS 20 分钟后均值 29,572 KB，无持续增长；证据 `docs/T17-迁移后1小时Soak基线/`，报告 `docs/T17-迁移后1小时Soak基线.md`）；`EVENT_FLOOD_SECS=3600 EVENT_FLOOD_HISTORY_SQLITE=... EVENT_FLOOD_HISTORY_CAPACITY=100000 event_flood_1000_per_second_keeps_delivery_and_server_responsive` 正式 1h 事件洪泛通过（有效 3652.79s/洪泛 3630.29s，3.6M/3.6M 事件送达、EventId 无重复，probe 34,891 次 0 错误/最大 478.71ms，事件 100k/100k、样本 7.2M/7.2M、integrity ok、队列满 0、持久化 991.7 events/s；宿主机休眠 11 段缺口合计 5799s 已如实记录；证据 `docs/T17-迁移后1小时事件洪泛基线/`，报告 `docs/T17-迁移后1小时事件洪泛基线.md`）。此前故障增量首次全量出现一次既有 `stale_notification_respects_long_publish_interval_and_is_not_repeated` 5s 超时与一次源时间戳竞态失败，均已记录于 `docs/T17-迁移后故障与稳定性验证.md`，本轮确定性修复后不再依赖初始通知/显式更新次序。集成测试集中在 `crates/comm-opcua/tests/`、`crates/comm-points/tests/dtsp_mapping.rs`、`crates/comm-simulation/tests/dtsp.rs`、`apps/opcua-server/tests/{dtsp,security_rotation,stale_threshold}.rs`（`dtsp.rs` 5 个端到端测试通过 + 1 个子进程 helper ignored；`stale_threshold.rs` 1 个进程级热更新/非法阈值拒绝测试通过；`crates/comm-opcua/tests/stale_threshold.rs` 3 个通过；T16 新增 `crates/comm-opcua/tests/subscription_adjust.rs` 2 个端到端测试与 `client::subscription::tests` 3 个单测）；T17 新增 `crates/comm-opcua/tests/subscription_large.rs`（7000 点位大订阅 1 个测试，2.28s）并恢复 `apps/opcua-server/tests/performance.rs`（冒烟 1 个通过；`performance_baseline` 1 个 ignored，产物 `docs/T17-迁移后性能基线/`）；T17 故障/事件突发新增 `crates/comm-opcua/tests/slow_consumer.rs`（1.72s）、`network_recovery.rs` 长分区+抖动用例（13.52s）、`events.rs::event_burst_1000_events_are_delivered_without_loss`（3.22s）与 `events.rs::event_flood_1000_per_second_keeps_delivery_and_server_responsive`（默认 5s，5.6s 左右）；T17 恢复 `apps/opcua-server/tests/stress.rs`（默认 `stress_1000_points` 1 个通过，`stress_10000_points`/`soak_read_write` 2 个 ignored）；恢复 `apps/opcua-server/tests/soak_24h.rs`（`soak_24h_mixed` 1 个 ignored）并抽取 `tests/common/mod.rs` 公共夹具；T11 新增 2 个服务端 Browse ACL 单元测试，T12 监听状态机测试扩展为 `HotReloadPlan` 组合分类，T13 新增 2 个信任/PKI 单元测试、1 个 Server TUI 安全页单元测试与 1 个安全轮换/恢复端到端验收测试，T19 新增服务端新鲜度模块单测、生命周期 watcher 分类测试与上述端到端测试。
- 已落地能力：async-opcua Client/Server、多实例共享 `PointStore`、用户名认证/角色授权、绝对与百分比订阅死区、`modify_intervals`、`modify_deadband`/`modify_item_deadband`（运行期改/清 DataChangeFilter 与失败回滚）、重连恢复（managed 重建连接/订阅）、写入队列、独立标准 LDS `opcua-lds` + mDNS + 局域网扫描、Methods、Events、History（Raw/Modified/AtTime/processed 37 聚合/事件历史/SQLite）、LDS 查询与注册、Server/Client TUI（含 F1/F2/F3 与订阅管理）；类型体系已支持标量/数组/枚举/ObjectType/VariableType/结构（嵌套结构、结构数组、可选字段、整值与字段读写、结构历史）；`[history]` 段、点位历史字段、点位/数据源陈旧阈值与纯 DTSP 映射可自动热更新（支持组合应用）。
- 当前真实缺口：DTSP 收敛仅剩 T10.4 真实 DTSP SDK/环境手工验收（`--source dtsp` 已接线，当前外部边界使用拒绝写入的占位写回调；fake 端到端测试已恢复）；服务端 Read/Subscription 逐点/数据源陈旧降级与阈值热更新已恢复（T19），Client TUI 已按服务端逐点 `StaleAfterMs` 属性联动展示陈旧、缺失时回退客户端全局阈值（T18 已完成）；`points.toml` 非历史配置、入口配置与证书/安全材料的运行期自动重载未迁回（T12 已按选项②先修正 TUI/文档承诺，完整增量热更新仍属缺口）；服务端证书热轮换/CRL/OCSP/服务端 CA 链完整校验受 async-opcua 0.20.1 限制（T13 已对齐重启边界、信任提升写入叶子+CA 与验收矩阵）；类型 Union、类型成员嵌套/可选成员、事件历史 InView/RelatedTo 仍缺（T14 已核对 async-opcua 0.20.1 无 capabilities 公开写入入口，保持明确报错与上游跟踪）；Methods 已支持结构体输入/输出，仍缺多维数组/长任务；订阅运行期切 Percent 死区受 async-opcua 0.20.1 `ModifyMonitoredItems` 不刷新 EURange 限制（非 Percent 创建后切换会被服务端拒绝并回滚，T16 已文档化）；迁移后的本地性能/故障/事件压力、正式 1h Soak/资源曲线与 1h 事件洪泛/SQLite 磁盘吞吐基线已验证（`docs/T17-迁移后1小时Soak基线.md`、`docs/T17-迁移后1小时事件洪泛基线.md`），Windows 24h/CTT 未验证（24h 只在 Windows 执行）。
- 迁移前 852/501 等基线、旧 1k/10k 性能与 Soak/多客户端证据属于 open62541 时代，仅作历史参考，不能替代 async-opcua 正式验证。

## 当前剩余任务清单（2026-12-24 重排）

### P0 — 正确性、安全边界与业务接入

- [~] **T10 DTSP 对接收敛到 `comm-points` + `comm-simulation`（T10.1–T10.3 已完成，T10.4 待真实环境）**
    - 目标与职责边界见 `docs/DTSP对接收敛目标.md`：`comm-points` 负责配置/映射契约与类型规格，`comm-simulation` 负责值获取/写回/生命周期；旧 `comm-dtsp-source` 已退役。
    - [x] T10.1 `comm-points`：提供只读 DTSP 映射规格/索引构建（`dtsp_id ↔ point_id`、类型、可写性、`WriteLimits`），明确嵌套结构/结构数组/可选字段在 DTSP 映射中“支持或配置校验阶段显式拒绝”，补映射与边界单测，保持 `check_points` 样例通过。
        - 结论（2026-12-24）：新增 `crates/comm-points/src/dtsp.rs` 并在 crate 根导出 `DtspMapping` / `DtspPointSpec` / `DtspValueSpec` / `DtspFieldValueSpec` / `DtspStructureSpec` / `DtspEnumSpec` / `DtspMappingError`；`DtspMapping::from_points(&PointsConfig)` 汇总所有带 `dtsp` 的点位，提供配置顺序迭代、`dtsp_id ↔ point_id` 双向索引、`access` / `writable` / `effective_write_limits()` 与递归类型规格。v1 决策：顶层标量/枚举/固定非空长度数值数组/Structure；Structure 字段支持标量、枚举、一维数值数组、嵌套结构、一维结构数组（`value_rank = 1`）与可选字段；`Union` 不在配置模型内明确拒绝。`expand_structs()` 现在显式拒绝 `data_type = "struct"` 点位携带点位级 `dtsp`（映射只能写在字段上），避免展开时静默丢失。`check_points` 示例同时构建并打印 DTSP 映射数量。验证：`comm-points` 95 个单测 + `tests/dtsp_mapping.rs` 12 个测试通过；`docs/dtsp_points_sample.toml`（15 映射）与 `config/points-no-security.toml`（0 映射）`check_points` 通过；fmt/clippy 通过。
    - [x] T10.2 `comm-simulation`：迁入 `DtspSource` / `DtspHandle` / `DtspWriteHandler` / 独立写回线程 / generation 热重载 / 统计快照；迁移现有单测并通过；保持零 `comm-opcua` 依赖。
        - 结论（2026-12-24）：新增 `crates/comm-simulation/src/dtsp.rs`，由 `comm_simulation` 根导出 `DtspSource` / `DtspHandle` / `DtspWriteHandler` / `DtspWriteError` / `DtspStatsSnapshot`；运行时通过 `DtspMapping::from_points(&PointsConfig)` 构建当前 generation 映射，不再复用旧 `comm-dtsp-source/src/mapping.rs`。样本校验支持顶层标量/枚举/固定长度非空数值数组/Structure，以及结构字段标量/枚举/一维数值数组（非空、无固定长度）/嵌套 Structure/一维 Structure 数组/optional 字段（缺省或显式 Null）；写回继续校验 `writable`、类型与 `write_limits`。映射构建失败切换空映射并在下一 generation 恢复。新增 `crates/comm-simulation/tests/dtsp.rs`：迁移旧过渡实现 9 个测试（旧文档误记为 8）+ 2 个新测试（嵌套/可选/字段数组、映射构建失败恢复），共 11 个通过；`comm-simulation` 直接依赖仍只有 `comm-core`、`comm-points`（dev 依赖 `toml`），无 `comm-opcua`。
    - [x] T10.3 `apps/opcua-server`：恢复 `--source dtsp` 与 TUI 透传、`build_source` 接线；移除 `apps/opcua-server/Cargo.toml` 的 `comm-dtsp-source` dev-dependency；在新的测试位置恢复 fake DTSP 端到端测试（Read/Subscription 质量与源时间戳、Bad/恢复、Client Write 写回、generation 热重载丢弃旧请求）；删除 `crates/comm-dtsp-source` 并清 `Cargo.lock`。
        - 结论（2026-12-24）：`apps/opcua-server` 新增 `SourceKind::Dtsp` / `--source dtsp` 与 `src/dtsp.rs` 应用接线边界（校验 `DtspMapping` 非空后构造 `DtspSource`；当前仓库无真实 DTSP SDK，占位 `DtspWriteHandler` 明确拒绝写入并在启动日志说明）；`opcua-server-tui` 帮助文案/提示包含 `dtsp` 并补参数透传单测；`comm-opcua` 服务端恢复写回链路（`NodeManager` 写入成功后推 `PointWriteRequest` 到 `WriteBackQueue`，`run_server_with_source` 将队列注入 Server）并新增纯 DTSP 映射变更热更新（`points.toml` 仅改 `dtsp.id`/增删映射时刷新共享 `points_config` 并递增 generation，其他点位结构变更仍需重启，归 T12）；`apps/opcua-server/tests/dtsp.rs` 以真实 `run_server_with_source` + `DtspSource` + fake producer/写回调子进程 + async-opcua Client 覆盖 Read/Subscription 质量与精确源时间戳、断开恢复、Client Write 写回与 DTSP 反馈、generation 热重载丢弃旧请求/旧映射失效，另有真实二进制端到端启动冒烟（4 通过 + 1 ignored helper）；`comm-dtsp-source` 目录、`Cargo.toml` workspace/dev-dependency、`Cargo.lock`、CI 与活动文档引用已清理；`server::lifecycle` 新增 2 个 DTSP 映射热更新分类单测。全量验证：661 passed / 0 failed / 3 ignored（去除旧 crate 9 个单测 + 新增 8 个），fmt/clippy 通过。说明：迁移前 2 个服务端陈旧/时间边界 fake 用例未恢复，因 async-opcua 服务端逐点陈旧降级尚未迁回（新增 T19 跟踪）。
    - T10.4 真实 DTSP 环境手工验收（外部阻塞，见 `[?]`）。

- [x] **T11 恢复服务端 Browse/BrowseNext 按会话角色裁剪**
    - 结论（2026-12-25）：新增 `crates/comm-opcua/src/server/browse_acl.rs`，通过公开 `NodeManagerBuilder`/`NodeManager` 扩展点包装 `InMemoryNodeManager<LabNodeManagerImpl>`：`browse` 复用同一 `AddressSpace`，先以 `effective_user_access_level(token, CURRENT_READ, node_id)` 校验被浏览节点（拒绝时返回 `BadUserAccessDenied`），再逐条过滤目标引用，并用自定义 continuation point 队列输出过滤后的 `ReferenceDescription`，保证 BrowseNext 每页不泄露受限节点；同时恢复 `TranslateBrowsePathsToNodeIds` 的逐跳角色过滤（受限路径返回 `BadNoMatch`）。生命周期从包装层取出内部 `LabNodeManager` 继续填充地址空间与热更新属性。新增 2 个 `server::browse_acl::tests` 安全端点测试：viewer/operator/writer/admin 多角色每页 1 条分页、受限节点直接 Browse/Read Value/BrowseName 拒绝、允许节点正常访问、TranslateBrowsePaths 拒绝受限路径，以及无角色限制（`security.users` 为空）时不裁剪。`cargo fmt --all -- --check`、`cargo clippy --workspace --all-targets --offline -- -D warnings`、全量 `cargo test --workspace --offline`（663 passed / 0 failed / 3 ignored）通过；已同步 `docs/安全配置与多实例.md` 与迁移报告。

- [x] **T12 恢复配置热更新或先修正 UI/文档承诺**
    - 结论（2026-12-25，选择选项②先完成 UI/文档一致性修正）：核实 async-opcua 0.20.1 的 `InMemoryNodeManager` 仅在 `InMemoryNodeManagerImpl` 基础上转发 NodeManagement 调用，当前 `LabNodeManagerImpl` 未实现节点增删、类型重挂等地址空间增量变更能力；完整 `points.toml` 增量热更新需另行在协议层设计与实现，本轮按 TODO 允许的选项②落地，不再对外承诺未具备的“约 1 秒热重载”。
    - T12 完成时点的自动热更新边界（T19 已扩展为包含点位/数据源陈旧阈值，见 T19）：① `points.toml` 的 `[history]` 段与点位 `history` / `sample_interval_ms` / `deadband`（`RunningServer::reload_history`，保留历史窗口、会话与订阅；成功日志 `[History] 已从 <路径> 自动热更新历史配置`）；② 纯 DTSP 映射变更（增删 `[points.dtsp]` 或修改 `dtsp.id`，且 `stale_after_ms` 不变；刷新共享配置快照并递增 `generation`；成功日志 `[DTSP] 已从 <路径> 自动热更新 DTSP 映射配置（generation=N）`）。`points.toml` 解析/校验失败时保留已应用旧配置并限频日志，文件恢复后重新分类处理；包含非历史字段变更的候选仅记录“请重启服务端应用完整配置”，不改变已应用配置。
    - 当前仍需重启 Server 的变更：对象/点位增删改、类型定义（枚举/结构/ObjectType/VariableType/EventType）、`access`/`read_roles`/`write_roles`、模拟参数、engineering range/unit/limits、Methods、Events、Views、入口配置 `server_*.toml`/`active.toml`/`server_common.toml`、服务端证书/私钥/信任目录/CRL 等安全材料。
    - UI/文档修正：Server TUI F2 View 写回提示“请重启服务端使 View 生效”；Point page 历史字段提示“历史配置约 1 秒内自动热更新”，其它字段提示“请重启服务端使该变更生效”；安全页写盘提示改为“需重启 Server 后生效”；CLI `--trust` 日志同步改为需重启提示；同步 `docs/服务端操作说明.md`、`docs/T8.2-升级与回滚指引.md`、`docs/TUI-使用与测试.md`、`docs/点位配置说明.md`、`docs/安全配置与多实例.md`、`docs/成熟度与演进路线.md` 与 `docs/opcua_能力补全计划.md`。
    - 测试：将 `run_server_with_source` 的轮询判定收敛为 `PointsFileWatcher`/`PointsWatchOutcome`，新增 `server::lifecycle::history_reload_watch_tests::{points_watcher_retains_applied_config_on_parse_failure_and_recovers, points_watcher_routes_dtsp_mapping_and_restart_changes}` 覆盖解析失败保留旧配置、重复错误去重、恢复后历史变更识别、纯 DTSP 映射与需重启变更分类；现有 `crates/comm-opcua/tests/history.rs` 与 `events.rs` 的 `reload_history` 测试继续覆盖实际历史窗口替换/合并与事件历史；`comm-tui` 测试断言 View 与点位写回提示。验证：fmt/clippy 通过，全量 `665 passed / 0 failed / 3 ignored`。

- [x] **T13 安全运行时材料轮换与能力边界对齐**
    - 结论（2026-12-25，采用“写盘 + 重启 Server”边界并对齐运营工具）：核实 async-opcua 0.20.1 服务端无证书运行时热替换/校验器公开注入点，未实现受控自动重启或整代重建；保留安全页/脚本写盘后明确“需重启 Server 生效”的边界，重启期间现有客户端会话与订阅中断，由客户端重连恢复并重新向 LDS 注册。
    - 发现并修复服务端信任提升的实际断链：async-opcua 服务端 `CertificateStore` 仅按叶子证书规范指纹文件匹配，仅把签发 CA 放入 `trust_list` 不会放行 CA 签发的客户端；且原 rejected 文件按策略保留后会被 `PkiLayout` 带入临时 rejected 目录，在 async-opcua “rejected 优先”规则下导致已提升证书重启后仍被拒。
        - 新增 `security::trust_server_certificate`：服务端提升始终写叶子证书，找到签发 CA 时额外写 CA（便于审计）；CLI `--trust` 与 Server TUI 安全页 `t` 统一改用它。
        - `PkiLayout::prepare` 导入 rejected 目录时跳过已进入临时 trusted 集合的同一张证书；原 rejected 文件仍保留作审计，TUI rejected 列表隐藏已提升项；`gen-dev-certs.sh` 同时把 `client.der` 放入 `trust-server/`；`--init-ca` 输出提醒“仅放 CA 不放行”。
        - 脚本与提示对齐：`scripts/rotate-server-cert.sh` 去掉“约 1 秒自动重建 UA_Server”旧文案，改为“写入后需重启 Server；重启期间会话/订阅中断，客户端自动重连”；`--trust`/安全页/R/导入写盘提示统一需重启。
    - 验收测试：`apps/opcua-server/tests/security_rotation.rs::trust_promotion_rotation_and_restore_stay_checkable_and_connectable` 覆盖 `--trust`（写入 issuer + leaf、rejected 原文件保留）→ `--check-security` 通过 → 安全客户端读点位 → 本地 CA 轮换服务端叶子 → 重启后客户端凭 CA 信任重连 → 从备份恢复旧证书/私钥与信任目录 → `--check-security` 通过并再次重连；新增 `security::tests::prepare_pki_layout_skips_rejected_entry_already_trusted`、`security::trust::tests::server_trust_writes_leaf_and_optional_issuer` 与 `opcua-server-tui` `security_panel::tests::trust_promotion_writes_leaf_and_issuer_for_server`；现有 `rotate.rs`/`precheck.rs` 测试继续覆盖备份、CA/自签轮换与预检。
    - 能力边界写入 `docs/安全配置与多实例.md`（T13 验收矩阵）与 `docs/migration/04-security-migration.md`：CRL/OCSP 不生效（无注入点）；服务端 CA 链完整校验受限（按叶子指纹匹配，运营工具已适配）；服务端证书/私钥/信任目录/CRL 变更需重启 Server，无运行时热轮换/自动重建；客户端 `SecurityFileWatcher` 仅覆盖本端文件变化重连。同步 README、`docs/服务端操作说明.md`、`docs/certificate_management_plan.md`、`docs/OPC-UA-客户端连接路线-工程使用说明.md`、`docs/TUI-使用与测试.md`、`docs/成熟度与演进路线.md`、`docs/opcua_能力补全计划.md`。验证：fmt/clippy 通过，全量 `669 passed / 0 failed / 3 ignored`。

- [x] **T19 恢复服务端 Read/Subscription 逐点陈旧降级与时间边界回归**
    - 结论（2026-12-25，待审核/提交）：恢复旧 T4.2/T4.3 服务端语义，按 async-opcua `InMemoryNodeManager` 不主动周期采样的特点，改为“事件通知即时计算质量 + 后台 100ms 清扫补发转换”实现。
    - 实现：`comm-core` 新增 `PointState::reported_quality_at(now, policy)`（基于 `received_at_mono` 的单调 elapsed，统一 `FreshnessPolicy::classify_elapsed(...).degrade(...)`，仅把 `Good` 降为 `Uncertain`）；`comm-opcua` 新增 `server::freshness`（`policy_for_point` 按点位 > 数据源 > 全局解析、`FreshnessState` 持有逐点策略与最近已上报质量，`refresh` 原地更新策略、`take_transition` 仅在质量变化时返回新质量，含首次观察已陈旧场景）。`ServerShared` 接入 `FreshnessState`，启动时按全局 `reliability.stale_after_ms` 配置策略；`LabNodeManagerImpl::read_values`、`create_value_monitored_items`（初始已陈旧仍创建监控项并由初始值携带真实质量）、写入与方法调用通知、`point_store_watcher` 全部按当前策略计算质量并 `note_reported`；新增 `stale_sweeper` 每 `100ms` 扫描 `PointStore` 并调用 `SubscriptionCache::notify_data_change`，保留值与 SourceTimestamp，收紧/放宽阈值均能补发一次转换通知且不重复刷屏。
    - 阈值热更新与校验：`PointsFileWatcher::poll` 先 `load_points` 再 `validate_points`，校验失败按解析失败保留旧配置；`HotReloadPlan { history, freshness, dtsp_mapping }` 支持 `[history]`、点位/数据源 `stale_after_ms`、纯 DTSP 映射任意组合一次应用（应用失败不部分生效），`RunningServer::reload_freshness` 校验后原地刷新策略，保留会话/订阅/点位值与 `received_at_*`；非法阈值（0 或超 7 天）整份拒绝并保留旧策略；其余对象/点位/类型/权限/模拟参数/事件/Methods/Views 等变更仍需重启。日志前缀新增 `[Freshness]`（成功 `[Freshness] 已从 <路径> 自动热更新陈旧阈值配置`、失败按端打印），解析/校验失败日志统一为 `[History] 监听 <路径> 解析/校验失败（保留当前配置）: ...`，需重启提示更新为包含“陈旧阈值”的文案。
    - 测试：`comm-opcua/tests/stale_threshold.rs` 3 个端到端测试（逐点>数据源>全局优先级与 Read/订阅一致、值/SourceTimestamp 保留、时钟偏移；60s→150ms 收紧与放宽双向通知、会话保持、非法 0 阈值拒绝；发布间隔 600ms 大于阈值时 Uncertain 不丢失不重复）；`apps/opcua-server/tests/stale_threshold.rs` 进程级真实 `opcua-server --source static` 测试（原子重写 points.toml 触发热更新、非法阈值日志/旧策略保留、会话指纹不变、放宽恢复）；`apps/opcua-server/tests/dtsp.rs` 新增 `dtsp_time_boundaries_drive_stale_with_long_publish_interval`（源时间落后/超前 1 小时、发布间隔 900ms 大于阈值 600ms、Good→Uncertain→Good 且保留值/源时间）；`comm-core` / `server::freshness` / `server::lifecycle` 补齐单测。
    - 文档：同步 `docs/时间语义与陈旧判定.md`（明确 T19 落点、单调判定、热更新与非法阈值拒绝、测试映射，并修正 ServerTimestamp 当前与 SourceTimestamp 同值的实现描述）、`docs/DTSP数据源适配器.md`、README、`docs/服务端操作说明.md`、`docs/点位配置说明.md`、`docs/T8.2-升级与回滚指引.md`、`docs/TUI-使用与测试.md`、`docs/安全配置与多实例.md`、`docs/成熟度与演进路线.md`、`docs/opcua_能力补全计划.md`、`docs/migration/{05-new-architecture,08-final-migration-report}.md`；T18 已完成（服务端已启用逐点阈值并在点位节点暴露 `StaleAfterMs`，Client TUI 感知服务端逐点阈值并回退客户端全局）。
    - 验证：`cargo fmt --all -- --check`、`cargo clippy --workspace --all-targets --offline -- -D warnings` 通过；全量 `PATH=/opt/homebrew/bin:$PATH cargo test --workspace --offline` **683 passed / 0 failed / 3 ignored**。

### P1 — 类型、协议能力与业务扩展

- [ ] **T5.2（续）类型切片补齐（原 T5.2 保持未完成）**
    - 已完成：嵌套结构、嵌套结构数组、可选字段、结构点 Raw/Modified/AtTime 历史与 `HistoryUpdate`（见 §5）。
    - 剩余：结构字段 `Union`；类型成员嵌套对象/方法成员、可选成员（当前仅一级 Mandatory 变量成员）；按真实 DTSP 样本确认后再实施，仍遵循一次一种类型能力的约束。
- [x] **T14 事件历史/历史服务能力补齐或上游跟踪**
    - 结论（2026-12-26，待审核/提交）：核对 async-opcua 0.20.1 源码，`ServerBuilder`/`ServerHandle`/`ServerInfo` 无修改 `ServerInfo.capabilities` 的公开入口（`capabilities` 字段仅在 `Server::new` 初始化为 `Default`），无法把 `HistoryServerCapabilities` 标志置 true；`InView`/`RelatedTo` 当前事件模型无 View 节点建模与事件关联关系（上游代码同样注释需先支持 View），结构点 processed 聚合保持 `BadHistoryOperationUnsupported`。按任务约定保持明确报错与文档限制：`tests/events.rs` 新增 InView/RelatedTo 返回 `BadHistoryOperationUnsupported` 回归，`tests/history.rs` 已覆盖结构点 processed 拒绝；`docs/history_趋势.md`、`docs/成熟度与演进路线.md`、`docs/opcua_能力补全计划.md` 与 `docs/migration/08-final-migration-report.md` 同步限制与上游跟踪点；待真实 DTSP 样本确认事件关联需求与上游暴露 capabilities 写入后再补。
- [~] **T15 Methods 扩展**
    - 已完成（2026-12-26，待审核/提交）：结构体输入/输出参数（`type = "structure"` + `struct_type`），支持结构点位目标；配置校验要求结构类型存在且与目标 `struct_type` 一致、非 structure 参数不得配置 `struct_type`、结构目标不支持固定 `value`；服务端 `InputArguments`/`OutputArguments` 的 DataType 指向实际配置结构类型节点，按目标结构 codec 解码/编码并校验非有限值/NUL；客户端 TUI 对结构体参数给出明确不支持提示；测试 `tests/methods.rs::methods_support_structure_input_output_and_reject_invalid` 覆盖成功写入、输出 `DynamicStructure` 解码、非 `ExtensionObject`/空对象/缺参/多参拒绝且不落库，`comm-points` 新增结构方法校验单测。
    - 已完成（2026-12-26，同轮）：`execute_method` 写入成功后把 `PointWriteRequest` 推入共享 `WriteBackQueue`，与 Client Write 路径和 `docs/DTSP-点位映射契约.md` 一致；`apps/opcua-server/tests/dtsp.rs::dtsp_method_write_is_forwarded_to_write_back` 通过 fake DTSP 子进程验证方法调用触发 `write|line1.valve.opening|Double(66.5)` 写回调。
    - 剩余：多维数组参数、长任务/异步回调与状态点位建模（需真实 DTSP 业务语义确认）；结构体参数暂不支持 TUI 文本输入（客户端 API 直接传 `ExtensionObject`）。
- [x] **T16 订阅运行期动态调整与 TransferSubscriptions 收口**
    - 结论（2026-12-25，待审核/提交）：`SubscriptionSession` 新增 `modify_deadband(deadband, deadband_type)` 与 `modify_item_deadband(monitored_item_id, deadband, deadband_type)`，支持运行期设置或清除 OPC UA `DataChangeFilter`；复用数值标量+`EURange` 解析（非数值/无有效量程回退无过滤器），非法值（非有限数、负绝对死区、超出 0–100 的百分比）在发请求前拒绝；空监控项订阅仅更新 `options`。
    - 失败回滚：`modify_monitored_items_transactional` 校验 `ModifyMonitoredItems` 结果数量与每项 `StatusCode`，请求失败或任一 Bad 时按修改前参数批量回滚服务端，并在错误中说明回滚结果；`modify_intervals` 先改发布间隔再事务化改监控项，监控项失败时回滚监控项与发布间隔；本地 runtime/options/快照仅成功后更新，快照反映动态修改后的发布/采样间隔。原 `modify_intervals` 的错误文案已在重写中统一，不再重复拼接请求前缀。
    - 限制（上游行为，已以真实测试验证并文档化）：async-opcua 0.20.1 仅在 `CreateMonitoredItems` 对 Percent 过滤器读取并缓存 `EURange`，`ModifyMonitoredItems` 不刷新；因此未以 Percent 创建的监控项运行期切 Percent 会返回 `BadDeadbandFilterInvalid` 并回滚旧过滤器，需初始以 Percent 创建订阅或重建订阅；以 Percent 创建后 Percent↔Absolute 切换可成功。
    - `client::transfer_subscriptions` / `TransferResult` 占位移除并从 `client` 根导出清理：async-opcua 0.20.1 新 `Session` 侧无公开 API 挂载旧订阅回调，项目级显式转移无法延续通知；断线恢复仍由 managed 重建连接/重新发现/重建订阅（async-opcua 内部会话重激活按上游机制使用 TransferSubscriptions/重建）。
    - 测试：`crates/comm-opcua/src/client/subscription.rs` 新增 3 个单测（死区校验、结果数量/状态校验、真实服务端部分失败回滚并验证服务端已回滚与本地状态不变）；新建 `crates/comm-opcua/tests/subscription_adjust.rs` 2 个端到端测试（运行期收紧绝对死区/非法拒绝/清除/间隔快照/单监控项修改与清除；初始 Percent 订阅运行期切 Absolute 再切 Percent；非 Percent 初始切 Percent 失败回滚）。验证：`cargo fmt --all -- --check`、`cargo clippy --workspace --all-targets --offline -- -D warnings` 通过；全量 `PATH=/opt/homebrew/bin:$PATH cargo test --workspace --offline` **688 passed / 0 failed / 3 ignored**（日志 `/tmp/opcua_t16_workspace.log`）。
- [x] **T18 Client TUI 逐点陈旧阈值联动（2026-12-29）**
    - 结论：服务端在各点位节点新增 `HasProperty` 子节点 `StaleAfterMs`（`UInt64`，毫秒），暴露按“点位 > 数据源 > 全局 > 默认”解析后的有效阈值；`RunningServer::reload_freshness` 校验通过后同步刷新属性值，非法阈值仍整份拒绝并保持旧属性值。`comm-opcua::client::PointMetadata` 新增 `stale_after_ms: Option<u64>`，`read_point_metadata_with_data_type` 把元数据属性读取合并为单次批量 Read 并解析 `StaleAfterMs`。
    - Client TUI：`App` 维护服务端逐点策略表（`point_freshness` + `refresh_point_freshness` / `merge_point_freshness` / `freshness_for_point` / `freshness_for_entry`），连接 Browse 后按服务端 `stale_after_ms` 展示/降级陈旧，服务端未暴露该属性的点位回退客户端全局 `reliability.stale_after_ms`；Point details / Point page 显示 `StaleAfter`（server/client 来源）。服务端阈值热更新后，已连接 TUI 的本地策略在下次重连/Browse 后刷新，服务端下发的质量转换通知仍即时生效。
    - 测试：`comm-opcua/tests/stale_threshold.rs` 断言点位/数据源/全局阈值通过 `StaleAfterMs` 分别暴露为 1000/200/1800ms，并验证收紧/放宽/非法重载后的属性刷新与保持；`comm-tui::state::tests::server_point_stale_threshold_overrides_client_global_policy` 验证逐点优先与全局回退；`comm-opcua::client::attributes::tests::parses_stale_after_ms_integer_variants` 验证变体解析。
    - 验证（2026-12-29）：`cargo fmt --all -- --check`、`cargo clippy --workspace --all-targets --offline -- -D warnings` 通过；全量 `PATH=/opt/homebrew/bin:$PATH cargo test --workspace --offline` **707 passed / 0 failed / 7 ignored**（日志 `/tmp/opcua_t18_workspace.log`）；`comm-tui` 111→112 个单测（新增 `point_page::tests::client_point_page_uses_server_stale_threshold` 校验点位页按逐点阈值把 500ms 前 Good 值降级并显示 `200 ms`）。

### P2 — 迁移后验证与交付

- [~] **T17 迁移后工业验证（本地性能/故障/事件突发/1h Soak/1h 事件洪泛与 SQLite 吞吐已完成，Windows 24h 与外部环境待做）**
    - 性能（已完成并提交 `ed45497`）：恢复并适配 `apps/opcua-server/tests/performance.rs` 到 async-opcua，采集 1k/10k 点位 + 5 客户端端到端基线，产物 `docs/T17-迁移后性能基线/{performance.json,performance.csv,run.log}`，报告 `docs/T17-迁移后性能指标与基线.md`。两场景均 0 错误；对比脚本自检与 T6.4 对比退出码 0。关键发现与修复：① 10k 一次 CreateMonitoredItems 超过服务端默认 327675 字节上限（`BadRequestTooLarge`），客户端改为 1000 项/请求分片；② 服务端默认单订阅 1000 监控项拒绝 10k（`BadTooManyMonitoredItems`），改为不设监控项上限；③ 发布通知不限条数时 10k 初始通知塞入单条 Publish 超限导致超时，改为每次 Publish 最多 1000 条；新增 `crates/comm-opcua/tests/subscription_large.rs`（7000 点位，2.28s）回归。移除 bench workflow 中已不存在的 `--test stress` 步骤。指标观察：10k Browse 发现 30.7s 明显慢于迁移前 2.45s，原因是 `browse_tree_scoped` 逐变量串行 5 次属性 Read（约 5 万 RTT），本次仅记录未优化。
    - 本地故障与事件突发（已完成并提交 `0e01b2a`）：① 事件突发测试 `events.rs::event_burst_1000_events_are_delivered_without_loss`（250 规则 × 4 轮 = 1000 条）首次仅收到 40 条，根因 async-opcua 默认 `max_monitored_item_queue_size=10` 将客户端 `queue_size=400` 协商压到 10；在 `server/lifecycle.rs` 将上限放宽到 1000 后 1000 条事件全部到达、EventId 不重复、洪泛后 Read Good（3.22s）。② `network_recovery.rs::managed_connection_survives_long_partition_and_reconnect_churn` 覆盖 6s 网络分区（超过 `session_recovery=2s`）+ 2 轮 500ms 断链抖动，均重新 Connected 并恢复订阅推送（13.52s）；既有 `reconnect_recovery` 服务端重启用例全量通过。③ 新增 `slow_consumer.rs`（通道容量 1、80 次更新不消费）：慢消费者累计 `dropped_notifications>0`，另一客户端读写全部 Good，排空后收到终值 777.0（1.72s）。报告 `docs/T17-迁移后故障与稳定性验证.md`。提交时全量 **693 passed / 0 failed / 4 ignored**（`/tmp/opcua_t17_fault_workspace.log`）；首次全量出现一次既有 `stale_notification_respects_long_publish_interval_and_is_not_repeated` 5s 超时，单独与重复 3 轮通过、复跑全量通过。
    - 持续事件洪泛（已完成并提交 `bde43cf`）：`events.rs::event_flood_1000_per_second_keeps_delivery_and_server_responsive` 用 1000 条阈值规则按 1s 周期触发 1000 条/秒（高/低各保持 500ms，订阅 `queue_size=1000`），同步客户端每 100ms 探测普通读取；默认 5 轮 5000 条连续 3 轮均 5000/5000、探测 0 错误、最大读延迟 4.02–12.79ms（测试 5.56–5.87s）；`EVENT_FLOOD_SECS=30` 实测 30000/30000、探测 291 次 0 错误、最大延迟 21.20ms、`EventTriggers=30000`（30.90s）。提交时全量 **694 passed / 0 failed / 4 ignored**（`/tmp/opcua_t17_event_flood_workspace.log`）。
    - Soak 测试恢复与冒烟（已完成并提交 `6661556`）：恢复 `apps/opcua-server/tests/stress.rs`；`stress_1000_points` 默认通过（4.25s）、`stress_10000_points --ignored` 通过（45.37s）、`STRESS_SOAK_SECS=30 stress::soak_read_write --ignored` 通过（30 轮，30.58s）。
    - 24h 混合 Soak 测试恢复与 macOS 55s 冒烟（已完成 2026-12-25，待审核/提交）：恢复 `apps/opcua-server/tests/soak_24h.rs` 并抽取 `tests/common/mod.rs` 公共夹具；热更新故障适配为切换 P0 `stale_after_ms`（7 天 ↔ 6 天，当前自动热更新不再在线增删点位）。macOS 55s 冒烟通过（1000 点；测试 62.22s；读 32 次/32000 点次、写 20 次、订阅 Good/Bad=3018/2000、连接/断线/恢复=3/2/2、network/reload/restart=1/1/1，`phase=complete`，产物 `/tmp/opcua_soak24_smoke/`）。**24h 正式测试不在本机执行，按计划仅在 Windows 运行**；`scripts/run_soak_24h.ps1` 尚未在 Windows 实跑。报告 `docs/T17-迁移后故障与稳定性验证.md`。验证：fmt/clippy 通过，全量 **695 passed / 0 failed / 7 ignored**（`/tmp/opcua_t17_soak24_workspace_final.log`）。
    - 正式 1h Soak 与资源曲线（已完成 2026-12-25，已提交 `a50fbf1`，随后 `5d2729c` 调整本地配置）：`caffeinate -dimsu -t 3720` 防休眠下运行 `STRESS_SOAK_SECS=3600 STRESS_POINTS=1000 stress::soak_read_write --ignored`，1 Hz libproc 采样 Server CPU/RSS。结果：测试 3603.36s（循环 3600.55s），3540 轮读写（3,540,000 点次批量读 + 3540 次写/回读），0 错误、0 失败、exit 0；Server 日志 2 行无 warning/error，无残留进程。CPU 平均 6.58%/P95 9.73%/峰值 13.93%；RSS 平均 31,935 KB、峰值 68,800 KB（启动瞬态）、20 分钟后均值 29,572 KB（22,768–32,112 KB，结束 28,912 KB），10–60 分钟分桶均值 29.2–30.0 MB，无持续增长/泄漏；采样 3572 样本、跨度 3585s、最大间隔 2s。对比迁移前 T6.1（`7f97a7a` open62541）：CPU 1.89%→6.58%、稳定期 RSS 约 14.5MB→29.5MB，作为迁移后新基线。证据 `docs/T17-迁移后1小时Soak基线/`，报告 `docs/T17-迁移后1小时Soak基线.md`。
    - 正式 1h 事件洪泛与事件历史 SQLite 磁盘吞吐（已完成 2026-12-25，已提交 `0f141ea`）：扩展 `events.rs::event_flood_1000_per_second_keeps_delivery_and_server_responsive` 支持 SQLite 历史与容量参数，并新增 `event_flood_with_sqlite_history_shares_writer_between_samples_and_events` 回归。首次 1h 运行约 21 分钟后队列满并累计丢弃 264,000 条，根因是样本/事件各开 SQLite 连接导致锁争用，叠加按 OFFSET 容量裁剪全量扫描拖慢单写线程；修复为生命周期与 `reload_history` 共享 `Arc<HistorySqlite>`、写线程 `HistoryCounts` 行数缓存、`INSERT OR IGNORE`+冲突 UPDATE 精确计数、按 `excess` 删最旧行、新增事件保留索引。修复后正式 1h：测试有效 3652.79s（洪泛 3630.29s），3.6M/3.6M 事件送达且 EventId 无重复，probe 34,891 次 0 错误/最大 478.71ms，事件 100k/100k、样本 7.2M/7.2M、`integrity=ok`、队列满/锁冲突/写入失败 0、持久化 991.7 events/s；DB 13.2→853 MiB（含 WAL 858 MiB，约 14 MiB/min，WAL 稳定 ~5.4 MiB）；CPU 平均 21.96%/稳态峰值 66.66%，RSS 含测试端 3.6M EventId HashSet 峰值 1,049,440 KB 不代表独立 Server 内存。宿主机多次休眠导致资源采样 11 段缺口合计 5799s，已如实记录为“有效运行 1 小时”基线。验证：fmt/clippy 通过，全量 **697 passed / 0 failed / 7 ignored**（`/tmp/opcua_t17_event_history_full_after.log`）；证据 `docs/T17-迁移后1小时事件洪泛基线/`，报告 `docs/T17-迁移后1小时事件洪泛基线.md`。
    - Server TUI 会话数诊断修复（已完成 2026-12-25，待审核/提交）：修复 Server TUI 顶部 `Sessions 0` 不随外部客户端变化的真实缺陷。根因：`DiagnosticKind::SessionCount` 写死返回 0，且 `ServerBuilder` 未启用 `diagnostics_enabled(true)`，async-opcua 会话管理器不更新 `ServerDiagnosticsSummary.CurrentSessionCount`。修复：`lifecycle.rs` 构建 Server 时调用 `.diagnostics_enabled(true)`；`node_manager.rs::diagnostic_value` 接收 `RequestContext`，`SessionCount` 从 `context.info.diagnostics.get(Server_ServerDiagnostics_ServerDiagnosticsSummary_CurrentSessionCount)` 读取 `UInt32` 并转 `i64`，缺失/未启用回落 0；`server_session_count` 语义为当前活跃会话总数（含读取端自身），Server TUI 已有 `count.saturating_sub(1)` 扣除自身监控连接，存在外部客户端时显示 1+ 并转绿。安全边界：项目自定义 `LabAuthManager` 未授予 `read_diagnostics`，启用 diagnostics 不会向客户端额外开放标准 `ServerDiagnostics` 节点值（上游按 `core_permissions().read_diagnostics` 拒绝）。回归：新增 `crates/comm-opcua/tests/server_diagnostics.rs::session_count_diagnostic_tracks_connected_clients` 验证内部计数 0 → 单客户端节点读 1 → 双客户端 2 → 断开第二个后 1 → 全部断开内部 0；同步 `docs/TUI-使用与测试.md`。验证：fmt/clippy 通过；全量 **698 passed / 0 failed / 7 ignored**（`/tmp/opcua_session_count_workspace.log`）；首次全量出现一次既有 `stale_threshold` 偶发源时间戳断言失败，单跑 3/3 与复跑全量通过。
    - 稳定性与长时（本机 1h Soak 与 1h 事件洪泛已完成，Windows 24h 等待）：`stress.rs` 已完成 1k/10k 链路、30s 冒烟与正式 1h Soak/CPU-RSS 曲线（无持续 RSS 增长）；`soak_24h.rs` 完成 55s macOS 冒烟；1h 事件洪泛与事件历史 SQLite 磁盘压力已完成（有效运行 1 小时，休眠缺口已记录；2 订阅端同时事件洪泛与 SQLite 历史强杀断电恢复已补回归；严格无休眠墙钟连续重跑、5+ 客户端事件洪泛、慢磁盘/磁盘满待补，断电恢复仅覆盖单实例进程强杀场景）；Windows 24h 正式运行与 `scripts/run_soak_24h.ps1` 实跑待 Windows 环境（24h 不在本机执行）；未做内核级随机丢包（当前以 TCP 代理断链与拒连模拟）；现有 `crates/comm-opcua/tests/{reconnect_recovery,network_recovery,multi_client_concurrent,write_queue_replay}.rs` 在全量测试中通过。
    - 外部环境（未完成）：Windows 24h Soak 实测；GitHub Actions `windows`（MSVC）与 `release`（ubuntu-22.04 / glibc 2.35）以及 `bench` job 实跑与发布冒烟；UaExpert / CTT Lite 手工互操作；真实 DTSP 联调（T10.4）。
    - 验收：留存 commit SHA、机器规格、配置副本、日志与指标；未执行项保持未完成，不以迁移前数字冒充。

## 外部依赖与待确认项（`[?]`）

- [?] **真实 DTSP 后端手工验收（T10.4）**：当前仓库无真实 DTSP 进程与 SDK；`--source dtsp` 已接线且 fake producer 端到端测试已在 `apps/opcua-server/tests/dtsp.rs` 恢复，但应用边界仍是拒绝写入的占位写回调；需接入真实回调线程/写接口并完成真实后端联调。
- [?] **真实 DTSP 类型样本确认（T5.2 续 / T14）**：嵌套结构、结构数组、可选字段已在 `comm-opcua` 实现；联合类型 `Union`、类型成员嵌套对象/方法成员、可选成员、事件历史操作符是否进入范围需按真实业务样本确认。
- [?] **UaExpert / CTT 手工互操作（T17）**：迁移前 `asyncua 2.2.0` 仅验证过旧 Browse ACL；T11 已恢复 async-opcua 服务端多角色 Browse/BrowseNext/TranslateBrowsePaths 裁剪并有安全端点测试，但本机未安装 UaExpert；需补 UaExpert 手工验证与 CTT Lite 评估。
- [?] **Windows 24 小时 Soak 实测（T17）**：历史场景与脚本存在，但正式 24h 运行按约定只在 Windows 机器执行；同步需在迁移后 async-opcua 栈上重新执行并归档。
- [?] **GitHub Actions Windows / 旧 GLIBC 发布包实跑（T17）**：`windows`、`release` job 与 `scripts/release_smoke.sh` 已配置，但尚未在托管 runner 实跑；迁移后需确认编译、核心单测与冒烟结果。
- [?] **服务端证书运行时热轮换 / CRL / 服务端 CA 链（T13）**：async-opcua 0.20.1 公开能力受限；若生产要求在线轮换或完整 CRL/CA 链校验，需评估受控重建 Server 或等待上游接口。

---

## 历史任务记录（迁移前至 2026-12-23）

> 以下 T0–T9 为迁移前 open62541 基线及中间阶段记录，保留用于追溯；其中的 `apps/opcua-server/tests/*` 路径、852/832 等测试数、open62541/Native 热重载/ACL 实现描述已不代表当前代码。当前任务以上方“当前剩余任务清单”为准。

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
> **迁移后状态（2026-12-25）**：该 open62541 FFI 方案已随协议栈迁移移除；服务端 Browse/BrowseNext/TranslateBrowsePaths 角色裁剪已通过 async-opcua 公开 NodeManager 扩展点在 `crates/comm-opcua/src/server/browse_acl.rs` 等价恢复（见上方 T11 结论）。以下为迁移前历史记录。
>
> 已知技术约束（迁移前）：依赖 `open62541-sys 0.6.5` 内部服务描述表、`UA_Session` 前缀布局与 DefaultBinary 服务 ID（Browse=527、BrowseNext=533），升级协议栈时必须回归 `auth` 分页用例。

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
- [~] **T5.2 优先补齐被确认的类型切片**（嵌套结构、结构数组、可选字段、结构历史已完成；剩余 Union、类型成员嵌套/可选成员等，见上方 T5.2（续）/T14）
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
    - 结论（2026-12-23，提交前 HEAD `2e14e61` + T8.2 改动；已提交为 `8a756bb`；**迁移后已重写为 async-opcua 升级与当前回滚语义，旧 open62541 清单已失效**）：新增 `docs/T8.2-升级与回滚指引.md`，并在 `docs/README.md`、`README.md`、`docs/服务端操作说明.md`、`docs/安全配置与多实例.md` 增加入口/交叉链接。① 升级清单记录当前 `open62541 = "=0.12.1"` / `open62541-sys = "=0.6.5"` pin、vendored fork（`crates/open62541`，workspace exclude）及补丁范围，逐项列出 `service_hook.rs` 的 `#[repr(C)] ServiceDescription` 与 `getServiceDescription`、`browse_acl.rs` 的 `RawSessionPrefix`/`BrowseResponsePrefix`/`UA_Server_getConfig.accessControl.allowBrowseNode`、`lds_server.rs` 的 FindServers 钩子、`authorization.rs` 的 `AccessControl::apply` 回调/PKI 字段、`write_queue` 二进制帧探测与 `reconnect` 回归、fork 事件回调 `UA_KeyValueMap` 与自定义类型补丁；给出升级步骤、定向测试命令（`auth` 3、`write_queue` 11、`reconnect` 22 等）与失败回退门槛。② 配置回滚指引覆盖 `active.toml`、入口 `server_8840/8841/no-security`、`server_common.toml`、`points.toml`、`client.toml`、`config/pki`、`client_project.toml` 的校验方式、生效范围、备份来源与回滚步骤；明确 `.bak`（固定名会被覆盖）与 `.bak.<时间戳>` 备份差异、`server_common.toml`/`active.toml` 不热监听需重启、整代重建失败时进程存活但服务等待下一次文件变化、证书/私钥必须成对恢复。③ 本次仅文档改动，未改 Rust 代码、依赖或行为，未重跑全量测试；实际执行文档中的校验命令 `check_config`（3 份配置）、`check_points`（2 份点位）、`opcua-server -- --profile no_security --check-security` 均通过。④ 未改变外部待确认项（UaExpert Browse/BrowseNext 手工验证、真实 DTSP 等）。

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
