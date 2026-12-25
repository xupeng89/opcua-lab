# Events 事件与报警

本文件描述 async-opcua 迁移后的服务端阈值事件与客户端事件订阅实现。事件不是点位变量：规则引用已有对象和数值点位，越限上升沿经 async-opcua `SubscriptionCache::notify_events` 下发给事件监控项客户端。

## 1. 配置

`config/points.toml` 可选 `[[events]]` 段：

```toml
[[objects]]
id = "Process"
browse_name = "Process"
display_name = "Process"

[[points]]
id = "Temperature"
parent = "Process"
browse_name = "Temperature"
display_name = "Temperature"
data_type = "double"
initial_value = 25.0
access = "read_write"

[[events]]
id = "TemperatureHigh"
display_name = "Temperature High"
source = "Process"
point = "Temperature"
condition = "above"
threshold = 38.0
severity = 600
message = "Temperature above 38 °C"
```

字段：

- `id`：事件规则唯一标识；`display_name`：显示名。
- `source`：事件源对象 ID，必须存在于 `objects`；服务端只给被规则引用的对象设置 `EventNotifier = SubscribeToEvents`。
- `point`：触发点位，要求 `Int32` / `Int64` / `Double` 且质量 Good。
- `condition`：`above` 或 `below`；`threshold`：有限数；`severity`：1..=1000（默认 500）。
- `message`：可选字符串，原样发送；默认消息包含规则显示名、点位 ID、当前值、条件与阈值（数值三位小数）。
- `enabled`：默认 `true`；停用规则不计边沿、不触发事件。

### 自定义事件类型

默认事件类型为 `BaseEventType`。声明 `[[event_types]]` 后，规则通过 `event_type` 引用（可写配置 EventType ID，也可写 NodeId 文本）：

```toml
[[event_types]]
id = "Process.HighTemperature"
display_name = "High Temperature"
description = "温度越限事件"
super_type = "i=2041"                  # 可选：NodeId 文本或配置内另一个 EventType ID，默认 BaseEventType
fields = [
  { name = "CurrentValue", data_type = "double", description = "当前值" },
  { name = "Threshold", data_type = "double" },
  { name = "Point", data_type = "string" },
  { name = "Active", data_type = "boolean" },
]

[[events]]
id = "CustomTemperatureHigh"
display_name = "Custom Temperature High"
source = "Process"
point = "Temperature"
condition = "above"
threshold = 30.0
severity = 700
event_type = "Process.HighTemperature"
fields = { CurrentValue = "{value}", Threshold = 30.0, Point = "{point}", Active = true }
```

- 字段类型：`boolean` / `int32` / `int64` / `double` / `string` / `double_array` / `int32_array`；字段名不可重复，最多 32 个。数组字段对应一维 `Double[]` / `Int32[]`（`valueRank = 1`）。
- 规则 `fields` 的键必须已在 `event_type` 的继承链上声明。取值可以是字面量或模板：`{value}`（当前值，三位小数）、`{threshold}`（阈值，三位小数）、`{point}`（点位 ID）、`{source}`（事件源对象 ID）；数组字段也支持模板字符串（如 `"[{value}, 2.5]"`）。
- 服务端启动时把每个 EventType 建为 `super_type` 的 `HasSubtype` ObjectType 节点，并把字段建为其 `PropertyType` 属性节点（ns0 BrowseName，`HasProperty` 引用）；配置 ID → NodeId 写入运行时映射。`super_type` 支持多级配置内继承，注册按父子依赖拓扑排序。
- 自定义事件触发时，事件值携带配置规则生成的类型化字段；客户端以 `BaseEventType` 或该自定义 EventType NodeId 作为 `type_definition_id` 的 SimpleAttributeOperand 都能取到标准字段与自定义字段。

## 2. 服务端

实现位于 `crates/comm-opcua/src/server/events.rs` 与 `server/lifecycle.rs`：

- 地址空间阶段：被 `[[events]]` 引用的对象写 `EventNotifier = SubscribeToEvents`；其它对象不打开该属性。事件源映射在 `ServerShared::event_sources`，自定义类型映射在 `ServerShared::event_types`。
- `start_server_instance` 在存在 `[[events]]` 时启动 `event_monitor` 任务（受 `TaskManager` 与 `CancellationToken` 管理，停服一起退出）。
- 监控任务每 250 ms 扫描一次共享 `PointStore`：
  - 条件从 false 变 true 且点位质量 Good 时触发一次事件；
  - 持续越限不重复；回落后复位，再次越限重新触发；
  - 点位缺失、质量非 Good 或值非数值时复位为未触发；
  - 每条事件生成 16 字节 EventId（纳秒时间 + 进程内序号），`Time` 取点位状态时间戳，`ReceiveTime` 取服务端当前时间，`SourceNode` 为事件源对象 NodeId，`SourceName` 为事件源显示名；
  - 事件通过 `SubscriptionCache::notify_events` 推送给当前所有事件监控项，`EventTriggers` 计数增加并输出 `[Event:<id>] ...` 日志。

## 3. 客户端

实现位于 `crates/comm-opcua/src/client/events.rs`：

```toml
[connections.opcua.events]
min_severity = 500
extra_fields = ["CurrentValue", "Threshold", "Point", "Active"]
```

- `discover_event_sources`：读取候选对象的 `EventNotifier` 属性，筛出包含 `SubscribeToEvents` 的节点；单节点读失败直接跳过，不中断整次发现。
- `EventOptions`：发布间隔、队列长度、生命周期、keepalive、`min_severity`、`extra_fields`。
- `EventSession::start`：
  - 用 async-opcua `Session::create_subscription` + `EventCallback` 创建订阅；
  - 在事件源对象上创建 `AttributeId::EventNotifier` 监控项，`filter` 为 `EventFilter`；SelectClauses 固定为标准 BaseEventType 七字段 `EventId`、`EventType`、`SourceName`、`Severity`、`Time`、`Message`、`ReceiveTime`，随后按 `extra_fields` 追加自定义字段（ns0 BrowseName）；
  - `min_severity > 0` 时在 `where_clause` 中附带 `Severity >= min_severity`（`FilterOperator::GreaterThanOrEqual` + `LiteralOperand`），服务端可先过滤；若服务端拒绝该监控项，自动退回不带 WhereClause 的订阅，客户端回调继续按 `allows()` 后置过滤兜底；
  - 通知转成 `EventNotification`，其中 `event_id_bytes` 保留原始 EventId 字节、`raw_fields` 保留原始字段文本、`extra_fields` 按声明顺序保存自定义字段文本；`summary()` 输出 `[HH:MM:SS] source message (severity) | Name=Value, ...`。
- `EventSession::shutdown`：调用 `Session::delete_subscription` 删除订阅；Client TUI 退出会话时会先关闭全部事件订阅再关闭数据订阅。
- 订阅创建失败（例如源对象未打开 EventNotifier、服务端拒绝）会返回明确错误，不静默降级为“永远收不到事件”。

## 4. TUI

Client TUI `runtime.rs` 启动会话时对 `objects` 下的对象调用 `discover_event_sources`，为每个事件源启动 `EventSession`，把 `EventNotification::summary()` 送入 Events 面板：

- `e`：打开/关闭 Events 面板；`Tab` / `t`：在 Events 与 Logs 页签间切换；
- `↑↓` / `j k`、`PgUp/PgDn`、`Home/End`：选择事件；`x`：清空队列；`Esc`：关闭面板；
- 队列上限 1024，满时丢弃最旧事件并累计 dropped；severity >=700 红色、>=500 黄色。

TUI 当前只传递 `EventOptions`（配置文件中的 `events` 段），事件面板不展示事件历史，仅展示订阅期间实时收到的事件。

## 5. 测试

```bash
cargo test -p comm-opcua --lib client::events --offline
cargo test -p comm-opcua --test events --offline
cargo test --workspace --offline
cargo clippy --workspace --all-targets --offline -- -D warnings
```

`crates/comm-opcua/tests/events.rs` 覆盖：

1. `server_threshold_event_reaches_client_subscription`：真实 Server 启动 → 客户端发现事件源 → 启动 `EventSession` → 越限上升沿收到事件（severity/source/message/EventId/时间字段）→ 持续越限不重复 → 回落再越限重新触发 → `min_severity > 0` 时低 severity 事件不下发（服务端 WhereClause 生效）→ 诊断 `EventTriggers` 计数增加；
2. `custom_event_type_fields_are_delivered`：配置 `[[event_types]]` 与规则 `fields`，订阅携带 `extra_fields`，断言事件类型为自定义类型且 `CurrentValue` / `Threshold` 字段按模板解析送达。

单元测试覆盖 severity 过滤边界、WhereClause 构造、SelectClauses 顺序与数量、标准字段及自定义字段解析、缺字段容错和 `summary()` 格式化。

## 6. 已知限制

- 服务端事件规则只在启动时加载；当前迁移版本没有事件热更新、事件历史设施（内存/SQLite/历史事件查询与 WhereClause 事件历史过滤）。`config/points.toml` 中 `[[events]]` 的配置变更需要重启服务端生效。
- 只支持阈值上升沿触发（`above` / `below`），不支持死区、延时、结构体字段比较或事件级联。
- 自定义 EventType 当前仅建模 ObjectType 与字段 Property 节点，不提供自定义事件类型的热更新、命名空间迁移或字段集合修改。
- 事件源对象的 `EventNotifier` 只在启动建模时按配置写入；运行期动态新增事件源需要重启。
- 事件队列容量与发布周期由客户端订阅参数控制。服务端 `max_monitored_item_queue_size` 已放宽到 1000（async-opcua 默认 10 会把客户端 `queue_size=400` 协商压到 10，导致单次 250 条事件突发仅送达 10 条）；`crates/comm-opcua/tests/events.rs::event_burst_1000_events_are_delivered_without_loss` 验证 250 规则 × 4 轮共 1000 条事件全部送达、EventId 不重复且洪泛后读取正常（3.22s）。
- 持续事件洪泛：`crates/comm-opcua/tests/events.rs::event_flood_1000_per_second_keeps_delivery_and_server_responsive` 用 1000 条阈值规则以 1s 周期持续触发 1000 条/秒（订阅 `queue_size=1000`），默认 5 轮共 5000 条，并另起客户端每 100ms 读点位验证服务端响应；可用 `EVENT_FLOOD_SECS` 延长轮数，`EVENT_FLOOD_HISTORY_SQLITE=<绝对路径>` 开启 SQLite 历史并校验事件行数、点位样本行数与 `PRAGMA integrity_check=ok`，`EVENT_FLOOD_HISTORY_CAPACITY` 控制容量（默认 100000）。默认 5s 连续 3 轮均 5000/5000、探测 0 错误；`EVENT_FLOOD_SECS=30` 实测 30000/30000、探测 291 次 0 错误、最大读延迟 21.20ms；正式 1 小时（`EVENT_FLOOD_SECS=3600` + SQLite 容量 100000）有效运行 3652.79s，3,600,000/3,600,000 条事件送达且 EventId 无重复，探测 34,891 次 0 错误/最大 478.71ms，事件 100k/100k、样本 7,200,000/7,200,000、integrity ok、队列满/锁冲突/写入失败 0、持久化 991.7 events/s，DB 13.2→853 MiB（`docs/T17-迁移后1小时事件洪泛基线.md`；宿主机休眠 11 段缺口合计 5799s 已如实记录；严格无休眠墙钟连续重跑、多客户端事件洪泛与慢磁盘故障未做）。
- 项目级显式 `TransferSubscriptions` 跨会话入口已移除（由 async-opcua 会话重激活内部处理），无独立跨会话转移测试。