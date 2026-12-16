> 状态：已实现（2026-12-16）。

# 自定义 EventType 与额外字段（配置级 `[[event_types]]`）设计

日期：2026-12-15

## 意图与原因

`docs/events_事件与报警.md` §6 已知限制：事件字段目前固定为标准 BaseEventType 七字段，不支持自定义
EventType 或额外字段（如当前值、阈值、点位名）。本轮按用户选定的 **b1 形态**补齐：配置级
`[[event_types]]` 声明事件类型与字段，`[[events]]` 规则引用类型并给字段赋值。

## 目标

### 配置（`config/points.toml`）

```toml
[[event_types]]
id = "TemperatureAlarm"        # 与其它节点共用 ID 空间
display_name = "温度报警"
# namespace / browse_name / description 可选；super_type 可选（NodeId 文本，缺省 BaseEventType i=2041）
fields = [
  { name = "CurrentValue", data_type = "double", description = "触发时的当前值" },
  { name = "Threshold", data_type = "double" },
  { name = "Point", data_type = "string" },
  { name = "Active", data_type = "boolean" },
]

[[events]]
id = "TemperatureHigh"
display_name = "Temperature High"
source = "Process"
point = "Temperature"
condition = "above"
threshold = 30.0
severity = 600
message = "Temperature over limit"
event_type = "TemperatureAlarm"
fields = { CurrentValue = "{value}", Threshold = 30.0, Point = "{point}", Active = true }
```

- `[[event_types]]` 字段：`id`（必填、唯一）、`namespace`（可选）、`browse_name`（可选、缺省 id）、
  `display_name`（必填）、`description`（可选）、`super_type`（可选 NodeId 文本，缺省 BaseEventType）、
  `fields`（非空，最多 32 个；`name` 非空且唯一；`data_type` 仅 `boolean`/`int32`/`int64`/`double`/`string`；
  `description` 可选）。
- `[[events]]` 新字段：
  - `event_type`（可选）：引用 `[[event_types]]` 的 `id`；缺省为 BaseEventType。
  - `fields`（可选）：字段取值表。未配置 `event_type` 时不允许出现；键必须是该类型声明的字段名。
    值可以是字面量（按字段类型校验）或字符串模板（替换占位符后再按字段类型解析，因此数值字段也能写
    `"{value}"`）。占位符：`{value}`（当前值，三位小数）、`{threshold}`（规则阈值）、`{point}`（点位 ID）、
    `{source}`（事件源对象 ID）。未赋值的声明字段在事件里不出现（客户端解析为空文本）。
- 校验（comm-config）：类型 ID 进入全局节点 ID 空间查重；字段名唯一、类型白名单；未知 `event_type`、
  未声明字段名、类型不匹配、占位符替换后不可解析（如数值字段填了纯文本 `"abc"`）都拒绝。

### 服务端

- 地址空间：为每个 `[[event_types]]` 在声明命名空间下创建 **ObjectType** 节点（`HasSubtype` → `super_type`，
  NodeId `ns=<ns>;s=<id>`），并为每个字段创建只读 `PropertyType` 属性子节点：
  - NodeId `ns=<ns>;s=<id>.<字段名>`，`HasProperty` 引用，ModellingRule Mandatory；
  - **BrowseName 用 ns0**（`QualifiedName::new(0, 字段名)`），与客户端 select clause 的 `/字段名` 对应，
    标准客户端（UaExpert）能在 EventType 下看到这些字段；
  - DataType 为对应标量类型，ValueRank=-1，AccessLevel read。
- 事件触发：`monitor_events` 按规则找目标实例上的 EventType 节点（自定义类型未在该端点暴露时跳过该规则并
  记日志），用新增的绑定 `Server::create_event_with_fields(origin, event_type, severity, message, fields)`
  触发；`fields` 为 `ua::KeyValueMap`，key 为 `QualifiedName::new(0, "/<字段名>")`（SAO 打印串，open62541
  服务端按同一形式查找），value 为按字段类型编码的 `ua::Variant`。
- 绑定改动（vendored `crates/open62541/src/server.rs`）：新增 `create_event_with_fields`，与现有 `create_event`
  同样调用 `UA_Server_createEvent`，把 `eventFields` 指向传入的 `KeyValueMap`（现有 `create_event` 不变）。
- 事件源映射：`ServerRuntime` 增加 `event_types: HashMap<String, ua::NodeId>`，随 `EventTarget` 传给
  `monitor_events`；规则的标准字段（severity/message/source/time）行为不变。
- 增量热重载：`classify_points_delta` 把 `event_types` 变更判为不适用（回退整代重建），`events` 变更已是如此。

### 客户端

- `EventOptions` 增加 `extra_fields: Vec<String>`（缺省空；字段名按 ns0 BrowseName 选择）；因含 `Vec` 去掉
  `Copy` 派生（保留 `Clone`），调用方按需克隆。
  - 选择子句 = 7 个标准字段 + 每个额外字段一个 SAO（`type_definition_id = BaseEventType`、`browse_path = [name]`）。
  - `event_filter_with_min_severity`（公开 API）保持 7 字段行为不变；内部按 `min_severity + extra_fields` 组装。
- `EventNotification` 增加 `extra_fields: Vec<(String, String)>`（按 `extra_fields` 顺序的展示文本）；
  `summary()` 在非空时追加 ` | k=v, ...`，TUI Events 面板直接显示。
- 客户端配置：`[connections.opcua.events] extra_fields = ["CurrentValue", "Threshold"]`（comm-config
  `EventSubscriptionConfig` 新增，校验名称非空且不重复），Client TUI 透传到 `EventOptions.extra_fields`。
- 历史事件保持标准字段（`EventRecord` 不变），历史读取不携带自定义字段值。

## 非目标

- 不做事件类型的跨命名空间引用/继承配置内其它自定义 EventType（`super_type` 只接受 NodeId 文本，与 `[[struct_types]]` 一致）。
- 不做 WhereClause 对自定义字段的过滤（过滤算子仍只用 Severity；open62541 本身支持，后续按需开放）。
- 不把自定义字段持久化进历史事件；不扩展到复杂数据类型（数组/枚举/结构）。
- 不做事件类型的增量热更新（变更回退整代重建）。

## 约束

- 零新 crate 依赖；只改 vendored open62541 一个薄绑定（`create_event_with_fields`）。
- 兼容：`create_event` 原签名不变；现有 7 字段事件解析与历史读取不受影响；`EventOptions` 默认值行为不变。
- 校验在 `comm-config`（无 open62541 依赖）：字段类型白名单、模板占位符解析检查用纯 Rust 实现。

## 曾考虑的方案

1. **配置级 `[[event_types]]`（选定）**：类型节点与字段在地址空间声明，标准客户端可在 EventType 下看到字段，
   规则通过 `event_type` + `fields` 赋值；与现有 `[[struct_types]]` / `[[object_types]]` 风格一致。
2. 轻量固定附加字段（不建类型节点，只把 value/threshold/point 经 eventFields 下发）：改动小，但 UaExpert
   看不到字段声明，也做不到自定义类型与任意字段。
3. 只做固定字段 + 预置 EventType（不为每个配置建节点）：折中，但类型不可扩展、与“自定义 EventType”诉求不符。

## 实现取舍（我的决定，供检查）

- 字段属性节点 BrowseName 用 ns0（类型节点 NodeId 用类型命名空间）；`description` 作为属性 Description（`LocalizedText`）。
- 模板占位符替换后再按字段类型解析：`{value}` 与 `{threshold}` 用 `comm_config::events::format_number`（三位小数），
  因此数值字段写 `"{value}"` 得到与日志一致的数值文本；纯字面量原样解析。
- 未赋值字段不下发（客户端 `extra_fields` 中对应值显示为空字符串）；校验不强制填满所有声明字段。
- `EventOptions` 失去 `Copy`：逐个修正调用点（`comm-tui` runtime 的 `EventOptions` 改为克隆传递）。
- 新增测试：
  - `comm-config` 单测：`event_types` 合法配置通过；重复 ID、重复字段名、空字段列表、不支持的数据类型、
    未知 `event_type`、`fields` 未声明/未配 `event_type`、数值字段模板不可解析均拒绝；
  - `comm-opcua` 进程内集成测试：EventType 节点与字段属性存在（ObjectType 子类型 + HasProperty + ns0 BrowseName）；
    规则触发后事件按自定义类型到达，客户端带 `extra_fields` 收到声明的动态字段值（`{value}`/`{threshold}`/`{point}`/布尔字面量），
    标准字段不受影响；
  - `apps/opcua-server/tests/events.rs` 端到端：加载带 `[[event_types]]` 的配置，写点位触发事件，
    订阅带 `extra_fields` 收到自定义字段；
  - `comm-opcua` 单测：`summary()` 追加额外字段格式；`parse_event` 空额外字段向后兼容；
  - 增量分类单测：`event_types` 变更判为不适用。

## 文档

更新 `docs/events_事件与报警.md`：§1 配置（`[[event_types]]`、`event_type`、`fields`、占位符）、
§2 服务端（类型节点与字段节点、`create_event_with_fields`）、§3 客户端（`extra_fields` 与 `summary()`）、
§6 已知限制（移除“不支持自定义 EventType”，注明历史事件不存自定义字段、WhereClause 仍只支持 Severity）。
