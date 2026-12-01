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

## 2. 服务端

- 地址空间创建对象时，仅对事件规则引用的 `source` 写 `EventNotifier`；`specifiedAttributes` 必须置位，否则 open62541 不会保留该属性。
- `monitor_events` 每 250 ms 检查一次 PointStore：
  - 条件从未满足变为满足时触发一次 `BaseEventType` 事件；
  - 持续满足不重复触发；
  - 值回落到阈值另一侧后复位，下一次越限可再次触发；
  - 点位缺失或 Bad 视作条件不满足并复位。
- 事件字段：`EventId`、`EventType`、`SourceName`、`Severity`、`Time`、`Message`。

## 3. 客户端

`comm-opcua/src/client/events.rs`：

客户端 `config/client.toml` 可选配置 severity 下限：

```toml
[connections.opcua.events]
min_severity = 500
```

缺省 `0`，表示接收全部 severity。过滤在客户端回调内完成（severity 低于下限不进入通道），不依赖服务端 WhereClause。

- `EventOptions`：发布周期、队列长度、生命周期、keepalive、`min_severity`。
- `EventSession::start`：在事件源上创建 EventNotifier 监控项，选择标准 BaseEventType 六字段，回调转成 `EventNotification`。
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
cargo test -p comm-config --lib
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
7. 断开客户端后新建会话，重新发现并订阅，仍能收到新事件。

## 6. 已知限制

- severity 下限过滤是客户端后置过滤，不是服务端 WhereClause；大量低 severity 事件仍会占用网络与服务端队列。
- TUI 事件面板已验证真实回调、入队与渲染；队列在 10000 条注入下保持 1024 上限并正确累计 dropped，真实网络 1000 条/秒压力未做专项压测。
- 事件字段目前固定为标准 BaseEventType 六字段，不支持自定义 EventType 或额外字段。
- `EventNotifier` 只对配置中显式引用的事件源对象打开；未引用对象不会出现在事件源发现结果中。
