# Events：服务端 WhereClause severity 过滤 + 千条每秒压测 设计

日期：2026-12-15

## 意图与原因

`docs/events_事件与报警.md` §6 已知限制里两条待办：

1. severity 下限过滤是客户端后置过滤，不是服务端 WhereClause；大量低 severity 事件仍占用网络与服务端队列。
2. 真实网络 1000 条/秒事件压力未做专项压测。

本轮只做这两项。自定义 EventType / 额外字段按用户选定的 **b1 形态（配置级 `[[event_types]]`）**
留到下一轮，不混进本次改动。

## 目标

### (a) 服务端 WhereClause severity 过滤

- `comm_opcua::client` 公开 `event_filter_with_min_severity(min_severity) -> ua::EventFilter`（已有实现，
  目前是 `pub(crate)`、仅历史事件读取在用）：SelectClauses 仍为 7 个标准 BaseEventType 字段；
  `min_severity > 0` 时附 `WhereClause: Severity >= min_severity`。
- `EventSession::start` 按 `options.min_severity` 选择滤镜：`0` → 不带 WhereClause 的 `event_filter()`；
  `> 0` → `event_filter_with_min_severity`。
- 保留回调里的 `event_options.allows()` 后置检查作为第三方服务端兜底（服务端若忽略 WhereClause 也不会漏进低 severity）。
- 兼容回退：若带 WhereClause 的监控项被服务端拒绝（如第三方服务端不支持事件 WhereClause）且
  `min_severity > 0`，自动用不带 WhereClause 的 `event_filter()` 重试一次建监控项，失败才返回错误。
- 服务端不改代码：open62541 1.4 的 `ua_subscription_event.c` 已实现事件 WhereClause 求值。

### (c) 1000 条/秒压力测试

- 进程内测试（`crates/comm-opcua/src/server/integration_test.rs`，需要直接拿 `Server` 句柄触发事件）：
  - 配置一个打开 `EventNotifier` 的对象（借用一条不会触发的 `[[events]]` 规则让对象成为事件源）；
  - 洪泛线程直接连续调用 `Server::create_event(source, BaseEventType, 600, message)`，按 1000 条/秒
    节拍持续 2 秒（约 2000 条），记录实际发送条数与耗时；
  - 客户端用 `EventSession::start`（`publishing_interval = 100ms`、`queue_size = 400`）接收并计数，
    校验收到的 severity/message 解析正确；断言实际发射速率 ≥ 800 条/秒、收到 ≥ 90% 发送条数且在 5 秒内收完；
  - 洪泛结束后服务端仍能正常应答普通读取（`read_typed_value`），并能正常断开连接；
  - 若实测发现发布参数需要调整，按实测值收口并在文档写明参数与实测吞吐。

## 非目标

- 不做自定义 EventType / 额外字段（下一轮 b1：配置级 `[[event_types]]` + `[[events]]` 引用与字段赋值）。
- 不扩展 WhereClause 其它字段/操作符（Like/And/Or 等）；历史事件的 whereClause 维持现状。
- 不在服务端强制过滤进入历史存储的事件（历史事件仍按规则记录，与订阅过滤无关）。
- 不改 TUI 事件面板与队列上限。

## 约束

- 零新依赖；不改 open62541 绑定（`event_filter_with_min_severity` 已可用；仅把可见性从 `pub(crate)` 改为 `pub` 并 re-export）。
- 第三方兼容：不支持事件 WhereClause 的服务端不能因此建不起事件订阅（回退重试一次）。
- 压测断言留出 CI 抖动余量（发射速率 ≥ 800/s、接收 ≥ 90%），不追求本地 100% 无损；
  实际数值在测试输出与文档中记录。
- 现有事件测试（阈值上升沿、历史事件、severity 下限、重连恢复）全部保持不变并通过。

## 曾考虑的方案

1. **服务端 WhereClause + 客户端兜底 + 拒滤镜回退一次（选定）**：过滤真正下推到服务端（省带宽与服务端队列），
   同时对第三方服务端保持兼容；改动集中在客户端事件订阅与测试。
2. 只把 WhereClause 加到订阅里、删掉客户端后置检查：更“纯”，但遇到忽略 WhereClause 的服务端会把低 severity
   全灌进客户端，破坏现有配置语义。
3. 服务端按配置强制丢弃低 severity 事件（不依赖客户端）：会让低阈值订阅收不到事件，违反 OPC UA 订阅语义。

## 实现取舍（我的决定，供检查）

- 滤镜选择逻辑抽成内部函数 `event_filter_for(min_severity)`，单测直接断言 0 时无 whereClause、>0 时
  whereClause 元素数与 SelectClauses 数量（7）。
- `EventSession::start` 的监控项创建抽成内部辅助 `create_event_item(...)`，带滤镜失败且 `min_severity > 0`
  时换普通滤镜重试一次；两次都失败才把错误返回（错误上下文保留原服务端结果）。
- 压测用 `EventOptions { publishing_interval: 100ms, queue_size: 400, ..Default::default() }`：1000 条/秒 ×
  100ms = 100 条/发布周期 < 400，正常情况下不触发服务端队列丢弃。
- 测试断言阈值：发射速率 ≥ 800 条/秒（实测输出）；收到 ≥ 90%；消息里带上实测发射速率与接收条数便于 CI 排查。
- 文档：更新 `docs/events_事件与报警.md` §3（服务端 WhereClause + 回退）、§5（新增两条测试）、§6（移除已解决
  的两条限制，注明压测参数与实测结果；自定义 EventType 保留为下一轮）。

## 测试与验收

- `comm-opcua` 单测：`event_filter_for(0)` 无 WhereClause；`event_filter_for(700)` 的 WhereClause 1 元素、
  SelectClauses 7 个。
- `apps/opcua-server/tests/events.rs` 新增：`where_clause_filters_low_severity_on_server_side`
  —— 用 open62541 原始订阅 + `comm_opcua::client::event_filter_with_min_severity(700)`，回调不做任何客户端
  过滤、只计数收到的字段；触发 severity 500 事件后 1.5 秒内收到 0 条；再触发 severity 800 事件后收到 1 条。
  这条能区分「服务端过滤」与「客户端后置过滤」。
- `comm-opcua` 进程内压测：`event_burst_thousand_per_second_keeps_delivery_and_server_responsive`
  （见目标 (c)）。
- 回归：`cargo fmt --all --check`、`cargo clippy --workspace --all-targets -- -D warnings`、
  `cargo test --workspace`。
