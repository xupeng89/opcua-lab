# Events 事件与报警

## 1. 配置

`config/points.toml` 增加可选的 `[[events]]` 段。事件由点位数值和阈值规则触发，不额外建变量节点：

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

- `id`：事件规则唯一标识，重复会被配置校验拒绝。
- `display_name`：显示名，必填。
- `source`：事件源对象 ID，必须存在于 `objects`；服务端只对该对象打开 `EventNotifier=SubscribeToEvents`。
- `point`：触发点位，必须是 `Int32` / `Int64` / `Double` 标量，且已存在。
- `condition`：`above` 或 `below`。
- `threshold`：有限数。
- `severity`：1..=1000，默认 500。
- `message`：可选，最大 200 字符。
- `enabled`：默认 `true`。

### 自定义事件类型（`[[event_types]]`）

默认事件类型是 `BaseEventType`；如需下发设备专有字段，可在 `points.toml` 声明 `[[event_types]]`，并在规则上用 `event_type` 引用：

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
message = "Custom temperature alarm"
event_type = "Process.HighTemperature"
fields = { CurrentValue = "{value}", Threshold = 30.0, Point = "{point}", Active = true }
```

- 字段类型白名单：`boolean` / `int32` / `int64` / `double` / `string` / `double_array` / `int32_array`；字段名不可重复，最多 32 个。数组字段在一维 `Double[]` / `Int32[]` 中声明（`valueRank = 1`），取值支持 TOML 数组（元素可为字面量或模板字符串）或整段数组模板字符串（如 `"[{value}, 2.5]"`）。
- `super_type` 可以是 NodeId 文本，也可以指向配置内另一个 `[[event_types]]` 的 `id`（支持多级继承，禁止自引用与循环依赖）。规则引用子类型时，字段查找沿继承链合并（父类型字段在前，子类型自身字段在后）：子类型 `fields` 可为空，但继承后的有效字段不能为空；继承链上字段名不可重复，字段总数不超过 32 个。
- 服务端把 EventType 建成 `super_type` 的 `HasSubtype` 对象类型，每个字段是 ns0 BrowseName 的 `HasProperty` 属性节点（`PropertyType` + `Mandatory`）；初始注册与增量热更新都按父子依赖拓扑排序，子类型配置排在父类型之前也能正确注册。
- `fields` 的键必须已在 `event_type` 的继承链上声明；取值可以是字面量，或含占位符的模板：`{value}`（当前值，三位小数）、`{threshold}`（阈值，三位小数）、`{point}`（点位 ID）、`{source}`（事件源对象 ID）。模板展开后按声明类型解析，配置校验期就会拒绝非法值；数组字段的字符串元素同样支持模板，元素需满足 Double 有限性与 Int32 范围校验。
- 触发时通过 `UA_Server_createEvent` 的 `eventFields` 传入 `QualifiedName(0, "/<字段名>")`，未配置 `event_type` 的规则仍走 `BaseEventType`。
- 事件触发成功时，规则字段的类型化值随事件一起写入历史（内存 + 可选 SQLite `history_events.extra_fields_json`，旧库启动自动补列）；`read_event_history_with_fields()` 在标准七字段外按 `extra_fields` 选择并解析自定义字段，缺失字段返回空串。`read_event_history_with_filter_and_fields()` 可同时使用自定义 `EventFilter`；历史 `whereClause` 支持 Severity 数值比较、SourceName/Message 与自定义字符串字段的等值与 Like（`%` / `_` / `\` 转义 / `[...]` 字符列表，大小写敏感）、自定义 Int32/Int64/Double 数值比较、数值字段闭区间 Between（3 个操作数）、数值/字符串/布尔/数组多值 InList、布尔字段等值、Int32/Double 数组字段精确等值，以及基于 ElementOperand 前向引用的 AND / OR / NOT 逻辑组合（布尔/数组非等值可用 `NOT(Equals(...))` 表达）。
- 自定义类型（或其配置内父类型）所在 namespace 未在当前端点暴露时，跳过该类型及引用它的规则并记录 warning/错误日志；同端点暴露但父子 namespace 不一致会校验报错。

## 2. 服务端

- 地址空间创建对象时，仅对事件规则引用的 `source` 写 `EventNotifier`；`specifiedAttributes` 必须置位，否则 open62541 不会保留该属性。增量热更新可为已有对象在线打开 `EventNotifier`，规则删除后保持为真。
- `monitor_events` 每 250 ms 检查一次 PointStore：
  - 条件从未满足变为满足时触发一次 `BaseEventType` 事件；
  - 持续满足不重复触发；
  - 值回落到阈值另一侧后复位，下一次越限可再次触发；
  - 点位缺失或 Bad 视作条件不满足并复位。
- 事件字段：`EventId`、`EventType`、`SourceName`、`Severity`、`Time`、`Message`。

## 3. 客户端

`comm-opcua/src/client/events.rs`：

客户端 `config/client.toml` 可选配置 severity 下限与额外选择的自定义字段：

```toml
[connections.opcua.events]
min_severity = 500
extra_fields = ["CurrentValue", "Threshold", "Point", "Active"]
```

缺省 `0`，表示接收全部 severity。`min_severity > 0` 时把 `Severity >= min_severity` 放进监控项的
**服务端 WhereClause**（`comm_opcua::client::event_filter_with_min_severity`），由服务端过滤，低 severity
事件不再占用网络与服务端队列；客户端回调里仍保留 `allows()` 后置检查作为第三方服务端兜底。若服务端拒绝
带 WhereClause 的事件监控项（不支持事件滤镜的第三方服务端），`EventSession::start` 会自动退回不带滤镜的
订阅、改由客户端后置过滤。

- `EventOptions`：发布周期、队列长度、生命周期、keepalive、`min_severity`、`extra_fields`。
- `EventSession::start`：在事件源上创建 EventNotifier 监控项，SelectClauses 为标准 BaseEventType 七字段（含 EventId 等）+ `extra_fields` 声明的自定义字段（按 ns0 BrowseName 匹配）；回调转成 `EventNotification`，自定义字段按声明顺序存入 `extra_fields` 并在 `summary()` 末尾以 `| Name=Value, ...` 展示；`min_severity > 0` 时附带 `Severity >= min_severity` 的 WhereClause。
- `discover_event_sources`：读取候选对象的 `EventNotifier` 属性，筛出可订阅源；单个节点失败不阻断整体发现。

### open62541 绑定补丁

`open62541 1.4` 的客户端事件回调参数是 `UA_KeyValueMap`（字段按 select-clause 顺序），而 `open62541-rs 0.12.1` 仍按旧版 `UA_Variant*` 数组解析，导致回调在 `ua::Array::from_raw_parts` 复制时崩溃。

仓库在 `crates/open62541` 保留最小补丁：只改事件回调签名，并按键值对顺序取 `ua::Variant`。`Cargo.toml` 通过 `[patch.crates-io]` 指向该目录；补丁不含其他行为改动。

## 4. TUI

- `e`：打开/关闭 Events 面板；打开后清空未读。
- `Tab` / `t`：在 Events 与 Logs 两个页签之间切换。
- `↑↓` / `j k`：选择事件；`PgUp/PgDn`、`Home/End` 跳转。
- `x`：清空事件队列（仅界面缓存）。
- `Esc`：关闭面板。
- 队列上限 1024，满时丢最旧并累计 `dropped`；未聚焦时面板上方显示未读提示条。
- 事件严重度：>=700 红色，>=500 黄色。

## 5. 测试

```bash
cargo test -p comm-points --lib
cargo test -p opcua-server --test events
cargo test --workspace
cargo clippy --workspace --all-targets -- -D warnings
```

`apps/opcua-server/tests/events.rs` 覆盖：

1. 启动临时服务端并发现事件源；
2. 订阅 Process；
3. 写 35 触发一次，断言 severity/message/source/EventId；
4. 写 31 保持越限，断言不重复；
5. 写 25 回落后再写 36，断言重新触发；
6. severity 低于下限时不进入客户端通道，低阈值订阅仍可收到；
7. 断开客户端后新建会话，重新发现并订阅，仍能收到新事件；
8. `custom_event_type_is_created_and_fields_selected`：声明 `[[event_types]]` + 规则 `fields`，订阅带 `extra_fields`，断言事件类型、模板生成字段与自定义字段值；`custom_event_type_supports_array_fields` 覆盖 `double_array` / `int32_array` 字段的数组模板与客户端展示；`custom_event_type_inherits_configured_parent_fields` 覆盖子类型排在父类型之前、继承字段参与事件下发；`event_history_persists_custom_event_fields_and_filters` 覆盖自定义字段（含布尔与数组）随事件历史落盘、重启恢复，以及按自定义字段 WhereClause 的文本/数值/布尔/数组/Like、Between/InList、NOT(Equals) 非等值与 AND/OR/NOT 逻辑组合过滤；
9. `where_clause_filters_low_severity_on_server_side`：用 open62541 原始订阅 + `event_filter_with_min_severity(700)`，
   回调不做任何客户端过滤、只计数；触发 severity 500 不送达，触发 900 只收到 900（证明过滤在服务端）；
10. `event_burst_thousand_per_second_keeps_delivery_and_server_responsive`（`comm-opcua` 进程内压测）：
   直接连续调用 `create_event`，1000 条/秒节拍持续约 2 秒，`EventSession`（100ms 发布、队列 400）接收；
   洪泛前断言服务端标准能力节点 `Server_ServerCapabilities_MaxMonitoredItemsQueueSize == 1000`；
   断言发射速率 ≥ 800 条/秒、收到 ≥ 90%、消息/severity 解析正确、洪泛后普通读取仍正常。
   本机实测：约 1000 条/秒 × 2000 条，收到 2000 条（100%，0 条 EventOverflow / 审计事件），2.0 秒内收完；20 进程并发复测 20/20 次均为 2000/2000。
   服务端默认（open62541）把 monitored item 队列上限限制为 100，会把客户端申请的 400 静默压到 100；本项目在 `comm-opcua` 构建 Server 时放宽到 1000，避免 1000 条/秒下 100ms 发布周期无抖动余量。

## 6. 已知限制

- severity 下限过滤已下推到服务端 WhereClause（客户端保留兜底；不支持事件滤镜的服务端自动回退为客户端过滤）。
- TUI 事件面板已验证真实回调、入队与渲染；队列在 10000 条注入下保持 1024 上限并正确累计 dropped；真实网络压测见 §5 第 10 条（约 1000 条/秒，收到 100%）。
- 自定义 EventType 支持沿配置内 `super_type` 链继承字段，也支持 NodeId 文本父类型；字段支持标量与一维 `Double[]` / `Int32[]`，不支持结构体字段；事件历史支持标准七字段 + 自定义字段（需调用 `read_event_history_with_fields` / `read_event_history_with_filter_and_fields` 显式声明字段名），历史 WhereClause 支持自定义数值/字符串/布尔字段比较、字符串 Like（`%`/`_`/`\` 转义/`[...]` 字符列表）、数值 Between、多值 InList、基于 ElementOperand 的 AND/OR/NOT，以及用 `NOT(Equals(...))` 表达布尔/数组非等值；仍未覆盖 Bitwise/Cast/IsNull 等其余操作符与文本字段 Between。
- 启动与新建对象时 `EventNotifier` 只对配置中显式引用的事件源对象打开；增量热更新新增事件源时会在线打开，移除规则后属性保持为真（不产生事件，避免在已有事件订阅时修改该属性触发 open62541 断言）。
- 自定义 EventType 自身支持增量热更新：DisplayName/Description、字段集合随配置在线增删，`super_type` 在 NodeId 与配置内父类型之间切换时更新 HasSubtype 父类型引用，`browse_name` 变化时按同 NodeId 重建类型节点并恢复子类型引用；同一批新增的父子类型自动拓扑注册；`namespace` 在已暴露命名空间之间变化时原位迁移类型节点与字段属性节点，切换到未暴露命名空间时增量删除、重新暴露时重新注册，均无需回退整代重建。
