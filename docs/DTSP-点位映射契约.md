# DTSP 点位映射契约（T3.1）

> 状态（2026-12-24）：契约规则保留有效；T10.1 已在 `crates/comm-points/src/dtsp.rs` 落地 `DtspMapping` 映射契约，T10.2 已在 `crates/comm-simulation/src/dtsp.rs` 落地消费该契约的 `DtspSource` / `DtspHandle` / 写回线程 / generation 运行时，T10.3 已完成 `apps/opcua-server` `--source dtsp` 接线、写回队列贯通、纯 DTSP 映射热更新与 fake 端到端测试，旧 `comm-dtsp-source` 已删除。应用接线见 [`DTSP对接收敛目标.md`](./DTSP对接收敛目标.md)。本文定义 DTSP 数据模型到 `PointValue` / `PointConfig` 的映射规则与代表性样例；实现行为见 `docs/DTSP数据源适配器.md`。
>
> 事实来源：`crates/comm-core/src/point/model.rs`、`crates/comm-core/src/source.rs`、`crates/comm-core/src/write_back.rs`、`crates/comm-core/src/store/memory.rs`、`crates/comm-points/src/points.rs`、`crates/comm-points/src/validator.rs`、`crates/comm-opcua/src/data_source.rs`、`crates/comm-opcua/src/server/lifecycle.rs`、`docs/点位配置说明.md`、`docs/OPC-UA-工程架构与通信流程设计.md`。
>
> **证据边界**：真实 DTSP 数据模型与写入接口不在本仓库。下表中的 DTSP 唯一 ID、DTSP 采样周期、DTSP 质量原因和 `apply_write(...)` 名称均为**契约占位示例**，不代表 DTSP 已存在同名字段或函数；适配器只把 DTSP 唯一 ID 当不透明字符串精确匹配，不解析其内部格式。真实 DTSP 接入前仍需由 DTSP 侧确认这些字段。

## 1. 目标、边界与单一权威来源

### 1.1 单一权威来源

每个点位**只有一个权威来源**：

| 角色 | 职责 |
| --- | --- |
| DTSP 仿真核心 | 点位当前值的权威来源；计算遥测值、维护状态与设定值最终结果；决定写入是否被接受 |
| `PointStore` | 通信层共享的只读镜像/缓存（Value、Quality、Timestamp、Revision），不是业务真值 |
| OPC UA Server | 把 `PointStore` 暴露为标准地址空间；接收 Client Write / Method 后经校验写入 `PointStore` 并投递写回请求 |
| DTSP 值源（`comm-simulation`） | 只做映射与搬运：DTSP 样本 → `CollectorHandle` / `PointUpdateSink`；UA 写回请求 → DTSP 写回调；不直接操作 OPC UA Server |

约束：

- 每个已映射 OPC UA 点位在 `points.toml` 中只对应一个 DTSP 唯一 ID；禁止一对一以外的映射（一个 DTSP ID 映射多个 UA 点位，或一个 UA 点位映射多个 DTSP ID）。
- DTSP 适配器启用时，被映射点位的值只能由 DTSP 数据源推送；不得同时用 `SimulationSource` 或 `ModbusSource` 向同一点位供值。本项目不做同点位多源仲裁。
- `PointStore` 中的值在外部写入后可能短暂反映“UA 请求值”，下一次 DTSP 有效样本会覆盖为权威值；**UA Write 成功不等于 DTSP 已执行**（见第 7 节）。

### 1.2 两条数据通路

```text
上行（DTSP 仿真核心 → OPC UA Client）：
DTSP 样本 (dtsp_id, value, quality, source_time)
  → 适配器按当前 generation 映射为 (point_id, PointValue, PointQuality, source_time)
  → CollectorHandle::publish_with_time / 后续质量扩展入口（同点位只保留最新完整样本）
  → CollectorSource::run
  → PointUpdateSink::send(PointValueUpdate)
  → lifecycle: PointStore::update_with_quality_at
  → PointDataSource::read / Subscription
  → OPC UA Client

下行（OPC UA Client → DTSP 仿真核心）：
OPC UA Client Write 或 Method Call
  → authorization.rs：AccessLevel ∩ 角色规则（read_roles / write_roles）→ UserAccessLevel
  → PointDataSource::write / methods：PointStore::write_external（AccessLevel.can_write、类型、数值 write_limits）
  → 成功落库后 Push 到 WriteBackQueue
  → 适配器独立循环 drain 队列（按当前 generation 映射过滤；validate_write 复核类型与 write_limits）
  → DTSP 写回调 apply_write(dtsp_id, value)（短调用/异步受理）
  → DTSP 仿真核心应用后，通过上行通路发布权威值（或拒绝/失败时发布 Bad）
```

### 1.3 边界规则

- `comm-opcua` 不依赖 DTSP 模块；目标架构下 DTSP 配置/映射契约归 `comm-points`，值源/写回/生命周期归 `comm-simulation`，二者均不依赖 `comm-opcua` 或 async-opcua。
- DTSP 回调线程不做 OPC UA 网络操作、不直接操作协议栈、不同步等待长计算；OPC UA 回调线程不反向等待 DTSP。
- 高频更新经 `CollectorSource` 按点位合并（缺省转发节拍 20ms），内存只保留每个点位一条最新样本；不允许适配器内部为每个点位维护无界队列。
- 错误不得静默吞掉：映射缺失、类型不匹配、未知点位、写回失败、解码失败均记录日志并按规定发布 `Bad` 或丢弃写回请求。

## 2. 映射表字段定义

本契约要求每个映射条目明确以下 8 个字段：

| 契约字段 | 含义 | 落地约束 |
| --- | --- | --- |
| DTSP 点位唯一 ID | DTSP 侧稳定标识，例如 `line1.reactor.temperature`（示例） | 不透明字符串、区分大小写、不含运行时索引；在 DTSP 侧与 OPC UA 点位集合内均唯一 |
| OPC UA 点位 ID / 路径 | `points.toml` 中点位 `id`、父对象/层级路径、运行时 NodeId 形式 | 稳定身份是 **namespace URI + `s=<point id>`**；NodeId 中的 `ns=<运行时索引>` 不是持久 ID；层级路径只用于 Browse/诊断 |
| 数据类型 | DTSP 逻辑类型 → `PointDataType` → `PointValue` → UA DataType / ValueRank | 按第 3 节类型表精确映射；不做隐式截断、四舍五入或字符串化兜底 |
| 读写权限 | `point_kind`、`access`、`read_roles` / `write_roles`，以及 DTSP 是否提供写回调 | `telemetry`/`status` 默认只读；`setpoint`/`command` 仅在 `access = read_write` 且 DTSP 明确提供写入口时可写；角色由 UA 授权层按 `AccessLevel ∩ read_roles/write_roles → UserAccessLevel` 检查；外部写入范围由 `write_limits` 描述（`engineering_range` 仅作工程量程/`EURange`），`PointStore::write_external` 与适配器 `validate_write` 都执行同一数值范围判定 |
| 采样周期 | DTSP 仿真核心产生/推送该点位样本的周期（示例：`500ms`、`1s`、事件驱动） | 属于 DTSP 侧节奏，适配器不轮询 OPC UA；`points.toml` 的 `sample_interval_ms` 是**历史采样最小间隔**，不得复用为数据源采样周期；`CollectorSource.forward_interval` 只是合并转发节拍 |
| 质量码映射 | DTSP 样本状态/错误码 → `PointQuality` → UA StatusCode | 按第 4 节；未知质量按 `Bad`（fail-closed），不得默认成 `Good` |
| 源时间戳来源 | 本样本在 DTSP 仿真核心被计算/采样出的时刻 | 有 DTSP 样本时间时走 `publish_with_time`，成为 `PointValueUpdate.source_time` → `PointStore.timestamp` → UA `SourceTimestamp`；无样本时间时才回退本地接收时间（见第 5 节） |
| 写入回调 / 命令下发入口 | 只读点位写“无”；可写点位写 DTSP 写回调语义，如 `apply_write(setpoint, double)` | 值源统一经现有 `WriteBackQueue` 投递；不新建持久化命令队列；`[[methods]]` 短动作写点位后走同一队列；执行结果靠下一次 DTSP 权威发布/状态点位回传 |

### 2.1 映射声明方式（配置层已实现）

为了不让 OPC UA 点位 ID 与 DTSP 唯一 ID 强绑定，`points.toml` 为点位提供可选映射块：

```toml
[points.dtsp]
id = "line1.reactor.temperature"   # 必填；在该配置内唯一
```

规则：

- 未配置 `[points.dtsp]` 的点位不由 DTSP 适配器供值（仍可作为静态初始值/本地其他数据源点位，但启动 `--source dtsp` 时不得被两个来源同时更新）。
- 配置了 `[points.dtsp]` 的点位必须通过校验：`id` 非空、去除首尾空白后非空、不得含 NUL、全表唯一；`point_kind = telemetry/status` 必须 `access = read_only`。`point_kind = setpoint/command` 的 `access = read_write` 点位由 DTSP 写回调处理；若回调拒绝/失败，适配器按第 7.2 节发布 `Bad`，不能静默吞掉。
- `data_type = "struct"` 语法糖字段在配置读取/展开后是独立子点位，每个字段可独立映射 `[points.struct.fields.dtsp]`；`data_type = "structure"` 自定义 Structure DataType 是一个整值点位，只需一个 `dtsp.id`，其内部字段按 `struct_types.fields` 名称对应。
- 样例文件 `docs/dtsp_points_sample.toml` 已为 15 个展开点位的 `[points.dtsp]` / `[points.struct.fields.dtsp]` 填写第 3 节的契约占位 ID，并通过 `check_points`（Object 2 / Variable 15）校验；真实 DTSP ID 待 DTSP 侧确认后替换。

## 3. 代表性点位映射表（15 个）

说明：

- DTSP 唯一 ID 为**待确认的契约占位命名**；OPC UA 层级路径以对象 `Process` 为父，运行时 NodeId 为 `ns=<端点解析出的索引>;s=<点位 id>`。
- 质量码列统一执行第 4 节规则：`Good → Good / Uncertain → Uncertain / Bad → Bad`；源时间列统一执行第 5 节规则：有 DTSP 样本时间即走 `publish_with_time`，否则回退本地接收时间。
- 采样周期为验收用的契约示例值，实际由 DTSP 仿真核心节奏决定；未在 `points.toml` 中新增数据源采样字段。
- 样例配置见 `docs/dtsp_points_sample.toml`，其数据点与下表 15 行一一对应（`Motor` 展开为 3 行）。

| # | DTSP 唯一 ID（示例） | OPC UA 点位 ID / 路径 | 数据类型（DTSP → PointValue） | 读写权限（点位类型 / access / 角色 / write_limits） | 采样周期（DTSP 示例） | 质量码映射 | 源时间戳来源 | 写入回调 / 命令下发入口 |
| --- | --- | --- | --- | --- | --- | --- | --- | --- |
| 1 | `line1.reactor.temperature` | `ReactorTemperature` / `Process.ReactorTemperature` | Double → `PointValue::Double` | telemetry / `read_only` / 读 `operator,viewer` / 无写入限制 | 500ms | 第 4 节三态映射 | DTSP 样本时间 → `publish_with_time` | 无（只读，DTSP 权威） |
| 2 | `line1.reactor.pressure` | `Pressure` / `Process.Pressure` | Double → `PointValue::Double` | telemetry / `read_only` / 读 `operator,viewer` / 无写入限制 | 500ms | 第 4 节三态映射 | DTSP 样本时间 → `publish_with_time` | 无（只读，DTSP 权威） |
| 3 | `line1.reactor.flow_rate` | `FlowRate` / `Process.FlowRate` | Double → `PointValue::Double` | telemetry / `read_only` / 默认角色 / 无写入限制 | 500ms | 第 4 节三态映射 | DTSP 样本时间 → `publish_with_time` | 无（只读，DTSP 权威） |
| 4 | `line1.valve.opening` | `ValveOpening` / `Process.ValveOpening` | Double → `PointValue::Double` | setpoint / `read_write` / 写 `operator` / write_limits 0..100 | 1s + 变更即推 | 第 4 节三态映射 | DTSP 样本时间 → `publish_with_time` | `WriteBackQueue → apply_write(setpoint, double)`；`SetValveOpening` Method 走同一入口 |
| 5 | `line1.pump.running` | `PumpRunning` / `Process.PumpRunning` | Boolean → `PointValue::Boolean` | status / `read_only` / 默认角色 / 无写入限制 | 事件驱动（变更即推），最长心跳 1s | 第 4 节三态映射 | DTSP 样本时间 → `publish_with_time` | 无（只读，DTSP 权威） |
| 6 | `line1.batch.count` | `BatchCount` / `Process.BatchCount` | Int32 → `PointValue::Int32` | telemetry / `read_only` / 默认角色 / 无写入限制 | 1s | 第 4 节三态映射 | DTSP 样本时间 → `publish_with_time` | 无（只读，DTSP 权威） |
| 7 | `line1.system.runtime_seconds` | `TotalRuntime` / `Process.TotalRuntime` | Int64 → `PointValue::Int64` | telemetry / `read_only` / 默认角色 / 无写入限制 | 1s | 第 4 节三态映射 | DTSP 样本时间 → `publish_with_time` | 无（只读，DTSP 权威） |
| 8 | `line1.recipe.name` | `RecipeName` / `Process.RecipeName` | String（UTF-8，无 NUL）→ `PointValue::String` | setpoint / `read_write` / 写 `operator` / 无写入限制 | 1s + 变更即推 | 第 4 节三态映射 | DTSP 样本时间 → `publish_with_time` | `WriteBackQueue → apply_write(setpoint, string)`；整串覆盖 |
| 9 | `line1.mode` | `RunMode` / `Process.RunMode` | Enum `ProcessMode`（Int32 码）→ `PointValue::Int32` | setpoint / `read_write` / 写 `operator` / 无写入限制 | 1s + 变更即推 | 第 4 节三态映射；未知枚举码为 Bad | DTSP 样本时间 → `publish_with_time` | `WriteBackQueue → apply_write(setpoint, enum code: i32)` |
| 10 | `line1.reactor.temperature_trend` | `TemperatureTrend` / `Process.TemperatureTrend` | Double[]（长度 4）→ `PointValue::DoubleArray` | telemetry / `read_only` / 默认角色 / 无写入限制 | 1s | 第 4 节三态映射 | DTSP 样本时间 → `publish_with_time` | 无（只读，DTSP 权威） |
| 11 | `line1.batch.setpoints` | `BatchSetpoints` / `Process.BatchSetpoints` | Int32[]（长度 3）→ `PointValue::Int32Array` | setpoint / `read_write` / 写 `operator` / 无写入限制 | 1s + 变更即推 | 第 4 节三态映射 | DTSP 样本时间 → `publish_with_time` | `WriteBackQueue → apply_write(setpoint, int32[3])`；整组写入 |
| 12 | `line1.motor.speed` | `Motor.Speed` / `Process.Motor.Speed` | Double → `PointValue::Double`（`struct` 字段展开） | setpoint / `read_write` / 默认角色 / write_limits 0..3000 | 1s + 变更即推 | 第 4 节三态映射 | DTSP 样本时间 → `publish_with_time` | `WriteBackQueue → apply_write(setpoint, double)`；字段独立映射 |
| 13 | `line1.motor.current` | `Motor.Current` / `Process.Motor.Current` | Double → `PointValue::Double`（`struct` 字段展开） | telemetry / `read_only` / 默认角色 / 无写入限制 | 500ms | 第 4 节三态映射 | DTSP 样本时间 → `publish_with_time` | 无（只读，DTSP 权威） |
| 14 | `line1.motor.running` | `Motor.Running` / `Process.Motor.Running` | Boolean → `PointValue::Boolean`（`struct` 字段展开） | status / `read_only` / 默认角色 / 无写入限制 | 事件驱动（变更即推），最长心跳 1s | 第 4 节三态映射 | DTSP 样本时间 → `publish_with_time` | 无（只读，DTSP 权威） |
| 15 | `line1.valve.diagnostics` | `ValveDiagnostics` / `Process.ValveDiagnostics` | Structure `ValveDiagnosticsType`（Open:Boolean, Position:Double, FaultCode:ValveFault）→ `PointValue::Structure` | telemetry / `read_only` / 默认角色 / 无写入限制 | 200ms | 第 4 节三态映射；字段缺失/多字段/类型错整体 Bad | DTSP 样本时间 → `publish_with_time` | 无（只读，DTSP 权威）；若将来可写则整值走 `apply_write(structure)` |

## 4. 数据类型映射规则

### 4.1 标量与数值范围

| DTSP 逻辑类型 | `PointDataType` | `PointValue` | UA 类型 / ValueRank | 映射规则与拒绝条件 |
| --- | --- | --- | --- | --- |
| `bool` | `boolean` | `Boolean` | Boolean / -1 | 直接映射 |
| 有符号 8/16/32 位整数；无符号 8/16 位整数 | `int32` | `Int32` | Int32 / -1 | 必须落在 `i32::MIN..=i32::MAX`；超出拒绝映射，不截断/环绕 |
| 有符号 64 位整数；`u32` 中 `> i32::MAX` 的值；`u64` 中 `<= i64::MAX` 的值 | `int64` | `Int64` | Int64 / -1 | 超出 `i64` 的 `u64` 不支持，映射阶段拒绝，不转 Double 以避免精度丢失 |
| `f32` / `f64` | `double` | `Double` | Double / -1 | 宽化到 f64；NaN、±Infinity 不合法，必须改用 `Bad` 质量样本而不是写入非法数值 |
| UTF-8 文本 | `string` | `String` | String / -1 | 支持长度为 0 的字符串；禁止内嵌 NUL；超长文本由 DTSP/UA 应用约束决定，适配器不静默截断 |
| 枚举 | `enum`（配 `enum_type`） | `Int32` | 自定义 Enumeration DataType / -1 | 按 `EnumVariantConfig.value` 映射，见 4.4 |
| 一维 Double 数组 | `double_array` | `DoubleArray` | Double / ValueRank=1 | 非空、一维、元素有限，见 4.5 |
| 一维 Int32 数组 | `int32_array` | `Int32Array` | Int32 / ValueRank=1 | 非空、一维，见 4.5 |
| 复合结构语法糖 | `struct` | 加载期展开为对象 + 子点位，无单一 `PointValue` | 子点位各自标量/数组 | 见 4.6；字段不支持嵌套 `struct` |
| 自定义 Structure DataType | `structure`（配 `struct_type`） | `Structure(StructureValue)` | 自定义 Structure DataType / -1 | 见 4.6；仅标量字段与枚举字段，整值读写 |

**映射边界**：二维/多维数组、`Union`、ByteString/字节数组、DateTime、UUID、XML/ExtensionObject 透传、带单位缩放的隐式数值转换不在 v1 范围，不自动降级。嵌套结构、结构数组与 `optional` 字段：**契约与 `comm-opcua` 类型系统均支持**，由 `comm-points::DtspMapping` 递归展开为类型规格（见 4.6）；`Union` 不在当前配置类型模型内，不提供映射规格。T10.2 的 `comm-simulation/src/dtsp.rs` 消费 `comm-points::DtspMapping`；旧 `comm-dtsp-source` 已在 T10.3 删除。

### 4.2 数值合法性

- `PointStore::validate_value` 拒绝 `Double` / `DoubleArray` / `Structure` 中 Double 字段的 NaN / Infinity，拒绝 `String`（含结构内字符串）的内嵌 NUL。
- 适配器在发布前完成映射校验；遇到非法值不得传入 `PointStore` 赌它拒绝：应记录原因并按第 4.7 节发布该点位 `Bad`（保留最近有效值/质量规则），不得修改其他点位。

### 4.3 单位映射

- 工程单位只作为元数据：`engineering_unit`（显示名称，非空白、≤32 字符）与可选 `engineering_unit_id`（UNECE CEFACT 码，必须与 `engineering_unit` 同时配置，例如 `°C = 4408652`），领域类型为 `EngineeringUnit { display_name, code, namespace_uri }`；服务端暴露为 `EngineeringUnits` 属性（标准 `EUInformation`，`code > 0` 时 `namespaceUri` 为 `http://www.opcfoundation.org/UA/units/un/cefact`，否则为空）。
- **v1 不做任何隐式 scale / offset / 单位换算**：DTSP 送到适配器的值必须已经是点位配置声明的工程单位下的值；`engineering_range` 与 `write_limits` 也按同一单位解释。
- 工程量程 `engineering_range(low/high)` 与写入限制 `write_limits(min/max)` 分离：前者只映射 `EURange` 元数据，不参与写入校验；后者仅对数值标量生效并约束写回；旧 `limits` 等值映射为两者（加载时警告）。兼容回退：未配置 `write_limits`/旧 `limits` 时 `effective_write_limits` 可回退 `simulation.min/max`，量程不回退 simulation。
- 如果 DTSP 原始数据使用原始码/其他单位，必须在 DTSP 侧或独立明确的映射规则中先转换为工程值，并把换算公式记录到契约/专题文档；不得在适配器代码里硬编码隐藏换算。
- 结构体字段可各自声明 `engineering_unit` / `engineering_unit_id`；`data_type = "struct"` 展开后的子点位同样保留各自单位；自定义 `[[struct_types]]` 的字段当前不支持单位元数据（沿用现有配置能力，不新增字段）。

### 4.4 枚举映射

- 配置级 `[[enums]]` 定义 `id` 与变体 `{ name, value: i32 }`；点位或 Structure 字段用 `data_type = "enum"` + `enum_type = "<id>"` 引用，并须与点位同命名空间。
- 线上编码、`PointStore`、历史、MQTT 及写回队列看到的都是 `PointValue::Int32` / `Int32` 枚举值；UA DataType 指向自定义 Enumeration 节点，客户端 `write_typed_value` 可用整数或变体标签解析。
- DTSP 枚举码必须与配置的 `EnumVariantConfig.value` 一致；DTSP 侧若使用不同整数映射，必须在映射表逐项列明，不做按 `ordinal` 的默认假设。
- DTSP 返回未在 `[[enums]]` 中定义的枚举码：**不得**当作普通整数发布为 Good；该点位发布 `Bad`（沿用最近有效值/无有效值用初始值规则），日志记录未知码。恢复后回到 `Good`。
- 枚举点位不支持 `simulation`、`engineering_range`、`write_limits`（旧 `limits` 同，现有校验约束）；写回队列中的枚举值以 `PointValue::Int32` 传给 `apply_write`；Structure 枚举字段同样是 `StructureFieldValue::Int32`。

### 4.5 数组映射

- 仅支持一维 `DoubleArray`（`Double[]`）和 `Int32Array`（`Int32[]`），UA `ValueRank = 1`；v1 不支持嵌套、多维、空数组与不规则长度。
- 点位配置的 `initial_value` 决定示例长度（如 `TemperatureTrend` 长度 4、`BatchSetpoints` 长度 3）；契约要求 DTSP 每次样本数组长度与映射约定长度一致。
- 长度不一致、空数组、元素类型不符、Double 含 NaN/Infinity：**不得截断、补零或部分更新**；该点位整条样本判为映射失败并发布 `Bad`（保留最近一次有效值），日志带 `dtsp_id`、期望长度与实际长度。
- 写入：OPC UA Write / Method 写入的数组是整组 `PointValue::DoubleArray` / `PointValue::Int32Array`，经 `WriteBackQueue` 传给 `apply_write(dtsp_id, array)`；v1 不支持元素级部分回写。

### 4.6 结构体映射

必须区分两类“结构体”：

1. **配置语法糖 `data_type = "struct"`**（样例 `Motor`）：
   - 加载时 `PointsConfig::expand_structs()` 展开为 `Object("Motor")` 和子点位 `Motor.Speed`、`Motor.Current`、`Motor.Running`；结构体本身不接受点位级 `[points.dtsp]`（校验显式拒绝），DTSP 映射必须写在字段上；
   - 下游只看到普通对象与普通点位，**不存在整体 `PointValue`、不能整体 Read/Write**，只能按字段读写；
   - DTSP 侧如提供复合结构，适配器必须拆成各字段独立样本并按各子点位 `dtsp_id` 发布；字段名/ID 与子点位一一对应，映射表按展开后的子点位逐行登记（如本契约表的 12–14 行）。
2. **配置级 Structure DataType `data_type = "structure"`**（样例 `ValveDiagnostics`）：
   - 点位声明 `struct_type = "<[[struct_types]] id>"`，值是单个 `PointValue::Structure(StructureValue { fields: Vec<StructureField> })`，支持整体 Read/Write 与 ExtensionObject 编解码；
   - 字段顺序与 `struct_types.fields` 定义一致；适配器按**字段名精确匹配**生成 `StructureField`，不接受缺字段、多字段、重名字段或类型不符；任一字段不合法则整条样本失败，不做部分更新；
   - 字段支持 Boolean / Int32 / Int64 / Double / String / Enum（枚举按 `StructureFieldValue::Int32` 编码）、一维 `DoubleArray` / `Int32Array`、嵌套 Structure、一维 Structure 数组（`value_rank = 1`）与 `optional` 字段（缺省/显式 `StructureFieldValue::Null`）；`Union` 不在当前配置类型模型与 v1 映射范围；字段数值数组与结构数组无类型级固定长度，运行期按一维、非空等规则校验，任一字段不合法则整条样本失败并发布 `Bad`；
   - 现有约束：Structure 点位不记历史（`history` 行为沿用当前实现边界）；写入时 `WriteBackQueue` 传完整 `PointValue::Structure`，适配器整值调用 `apply_write(dtsp_id, structure)`；客户端字段级写入已由 OPC UA 层读-改-写合并成整值，不产生逐字段回写命令；
   - `engineering_range` / `write_limits` 当前不适用于 Structure（配置校验限制）；DTSP 写回调仍须自行校验业务范围，拒绝时按第 7 节处理。

### 4.7 映射失败时的值/质量行为

- 任何类型/长度/字段/枚举校验失败都不得向 `PointStore` 写入非法 `PointValue`，也不得“把错误值强行转成 0 或空串”发布为 Good。
- 统一规则：对该点位发布 `PointQuality::Bad`，值沿用最近一次 DTSP 有效样本（若当前 generation 内从未有效，则保留 `PointStore` 中初始值），时间戳按第 5.3 节；日志记录原因；后续收到合法样本即恢复正常质量。该行为把“协议层坏值”与“设备真实值”区分开，符合 `PointValueUpdate::degraded` 的既有语义。

## 5. 质量码与源时间戳映射

### 5.1 质量码三态映射

`PointQuality` 只有 `Good` / `Uncertain` / `Bad` 三态；`PointDataSource::quality_status` 映射到 UA StatusCode：

| DTSP 样本状态（建议语义，待 DTSP 确认） | `PointQuality` | UA StatusCode（`quality_status`） | 值与行为 |
| --- | --- | --- | --- |
| 有效 / Good / Normal | `Good` | `Good` | 发布本次样本值和本次 `source_time` |
| 可疑 / 陈旧 / 超量程但仍可表示 / 仿真降级 | `Uncertain` | `Uncertain` | 发布本次样本（若样本明确携带值）或最近有效值，质量 `Uncertain`，附对应样本时间；绝不上报 `Good` |
| 故障 / 断线 / 无效 / 未知状态 / 类型解码失败 / 写回被 DTSP 拒绝 | `Bad` | `Bad` | 保留最近有效值（或初始值）并标 `Bad`；禁止把旧值伪装为 `Good`；恢复必须等下一次合法 DTSP 样本 |
| 缺失/未识别状态码 | `Bad` | `Bad` | fail-closed，记录日志 |

补充规则：

- `PointQuality` 只表达三态，DTSP 更细的错误码/子状态码在 v1 记录到适配器日志，不进入 `PointState`；不要自行扩展 UA StatusCode 子码，除非后续单独设计并通过评审。
- 采集失败/断线/解码失败时，值源必须主动向每一个受影响点位发布 `Bad`（值沿用上次，或 `PointValueUpdate::degraded` 等价构造）；不得只停止发布——停止发布会让 `PointStore` 里最后一次 `Good` 值继续被 Read 成 `Good`。
- 无法从 DTSP 感知失败且长时间无新样本时，服务端当前没有源侧内置超时（陈旧判定属于 T4 `FreshnessPolicy` 范围）；值源应按 DTSP 接口能力实现连接状态/心跳失败检测，收到失败即发布 `Bad`，恢复后先处理数据再恢复真实质量。不得用旧值“重发一次”当作恢复信号。
- 恢复语义：失败后的第一条有效 DTSP 样本携带新值（即使恰好等于旧值）和真实 `source_time`，质量才可恢复为 `Good`/`Uncertain`；适配器不得在连接恢复事件上直接发布缓存值为 `Good` 而未收到新样本。

### 5.2 源时间戳来源与传递

- **源时间戳定义**：DTSP 仿真核心计算/采样出该样本的时刻（UTC wall-clock），是 `SystemTime` 语义；不是 OPC UA 服务端读取/响应时刻。
- 有 DTSP 样本时间：适配器调用 `CollectorHandle::publish_with_time(point_id, value, source_time)`（质量-时间-值应作为完整样本一起入队），经 `PointValueUpdate.source_time` → `PointStore::update_with_quality_at` 写入 `PointState.timestamp` → `PointDataSource::read` 作为 UA `DataValue.SourceTimestamp`。
- 无 DTSP 样本时间：只能用 `publish`（`source_time = None`），由生命周期在写入时用本地接收时间填充 `PointState.timestamp`；该时间只是接收时间，不能冒充 DTSP 采样时间，需在映射表/适配器日志中如实标注。
- UA `ServerTimestamp` 由当前协议栈（async-opcua）在生成 Read 响应/订阅通知时生成，不从 `PointStore` 覆盖；两者语义不得混用。
- 合并约束：`CollectorSource` 同点位只保留最新样本，`(value, quality, source_time)` 必须作为同一份完整样本原子替换；禁止把样本 A 的值与样本 B 的时间拼在一起。`CollectorHandle::publish_with_time` 当前已把 `value + source_time` 一起保存，质量扩展必须保持三者同进同出。
- 时钟异常（未来时间、回拨、重复时间戳、跨机时钟偏差）在 v1 一律按 DTSP 原值透传，不做钳制/去重；相应异常策略由 T4.1/T4.2 单独立项定义，适配器只需保证附着的样本时间与值同源。

### 5.3 Bad / Uncached 的时间戳规则

- **Bad 且沿用最近有效值**：`source_time` 复用最近有效样本的采集时间（因为值确实是那时采到的）；`PointState.timestamp` 因此保持真实采样时刻，质量已由 StatusCode 明确为 `Bad`，订阅方不会误判为 `Good`。若当前 generation 内没有有效样本，则使用本次失败检测的本地时间（记录日志区分）。
- **映射解码失败**：失败样本自身的 DTSP 时间不可信/不完整，不写入 `PointStore`；按上一条使用最近有效样本时间或失败检测时间。
- **Uncertain 携带新样本**：使用该样本的 DTSP 时间；若只是状态降级无新样本，使用最近有效样本时间并在日志说明。

### 5.4 完整样本合并接口（已实现）

T3.1 发现的接口差距已在 `crates/comm-core/src/source.rs` 补齐：

- 新增 `CollectorHandle::publish_sample(point_id, value, quality, source_time: Option<SystemTime>)`，内部缓存改为 `HashMap<String, PointValueUpdate>`，同一点位只保留最后一份完整 `(value, quality, source_time)`；原有 `publish` / `publish_with_time` 签名保留并等价于 `Good` 质量的包装。
- `CollectorSource` 新增 `drain_pending() -> Vec<PointValueUpdate>` 与 `discard_pending() -> usize`；`PointValueSource::run` 直接转发完整 `PointValueUpdate`，DTSP 等需要按 generation 过滤的适配器可自行取走/丢弃合并缓存。
- `comm-core` 单测覆盖“高频合并保留最新质量与时间、`Bad` 转发、`source_time` 不串样本”与“discard 丢弃未转发样本”。

## 6. 哪些值由 DTSP 提供、哪些允许 OPC UA Client 写回

| 点位语义 `point_kind` | DTSP 角色 | OPC UA `access` | UA Client 可写？ | 写入后的权威路径 |
| --- | --- | --- | --- | --- |
| `telemetry`（遥测） | 仿真核心持续计算并提供值，是唯一权威 | `read_only` | 否（`BadNotWritable`） | 无写回调；仅 DTSP 上行发布 |
| `status`（状态/反馈） | 仿真核心维护状态并提供反馈 | `read_only` | 否 | 无写回调；命令结果用状态点位回传 |
| `setpoint`（设定值） | 维护实际生效的设定值并发布权威当前值 | `read_write`（仅在 DTSP 提供写回调时） | 是，受角色 + AccessLevel + write_limits + 类型校验 | Client Write → `PointStore::write_external` → `WriteBackQueue` → `apply_write` → DTSP 应用 → 下一次上行样本覆盖为权威值 |
| `command`（指令） | 执行短动作；长任务只受理并以后续状态点位反馈 | `read_write`（目标点位存在 DTSP 命令/写入口时） | 是；优先经 `[[methods]]` 短动作 | 同 setpoint 写回路径；Methods 只同步返回 `PointStore` 写入结果，不等待 DTSP 长计算；执行结果靠状态点位/质量变化回传 |

边界结论：

- **不写回的值**：`ReactorTemperature`、`Pressure`、`FlowRate`、`PumpRunning`、`BatchCount`、`TotalRuntime`、`TemperatureTrend`、`Motor.Current`、`Motor.Running`、`ValveDiagnostics` 等由 DTSP 仿真核心提供的遥测/状态值为只读；任何 `read_only` 点位即使被 Client 发起 Write，也在 UA/`PointStore` 层返回 `BadNotWritable`，不进入写回队列。
- **允许写回的值**：`ValveOpening`、`RecipeName`、`RunMode`、`BatchSetpoints`、`Motor.Speed` 等明确声明 `read_write` 且 DTSP 提供写回调的设定值；UA 写入只是“请求”，DTSP 接受并应用后的值才是权威，下一轮 DTSP 样本会覆盖 `PointStore` 中的暂存请求值。
- 如果某点位在 DTSP 侧不可写，映射必须在配置/适配器初始化时将其声明为 `read_only` 或拒绝映射；不得仅凭 `points.toml` 写了 `read_write` 就假定 DTSP 能应用写入。
- `write_limits` 只对 Double / Int32 / Int64 标量生效（整数值限制见校验规则），由 `PointStore::write_external` 在入队前拒绝越界，适配器写回前再用 `MappedPoint::validate_write` 复核（越界/类型不符丢弃并计 `write_dropped`，不调用 `apply_write`）；`engineering_range` 仅作为工程量程元数据（`EURange`），不限制写入；数组/字符串/布尔/枚举/结构体不参与数值范围校验，由类型与枚举码校验及 DTSP 回调业务校验负责，v1 不新增数组/结构范围字段。

## 7. 写入回调 / 命令下发契约

### 7.1 统一入口与队列语义

- 值源复用 `comm_core::WriteBackQueue`：`PointWriteRequest { point_id, value }`，有界容量 256，队满丢最旧（`push` 返回丢弃数）。不自建持久化命令队列、不改变 `WriteBackQueue` 公共结构（见 7.3 generation 说明）。
- 触发源只有两个，且汇合到同一队列：OPC UA Client Write 成功落 `PointStore` 后入队；`[[methods]]` 短动作成功写目标点位后入队（现有 `methods.rs` 已复用该路径）。不新增第二条命令协议。
- 适配器在**自己的循环/工作线程**中 drain 队列，不在 DTSP 采集回调线程或协议栈服务回调线程里做阻塞调用；`apply_write(dtsp_id, value)` 应是短调用或“受理后返回”，长计算由 DTSP 异步执行并通过状态点位回传。
- 队列条目没有点位类型/DTSP ID 信息，适配器必须用**当前 generation 的映射表**校验 `point_id`：不存在映射、点位已删除、`read_only`（`access.can_write() == false`）、类型不匹配或超出 `write_limits` 的请求丢弃并记录日志；不能把未知点位发送给 DTSP。
- 写回是“至多一次”尽力投递：队列满丢最旧；进程退出/重启后不持久化重放；v1 不对失败写入自动无限重试（避免重复执行非幂等命令）。需要最终一致确认的上位机应读取点位当前值/状态点位，而不是把 UA Write 响应当成设备执行成功。

### 7.2 成功、拒绝与回执

- OPC UA Write 返回成功仅表示通过授权与 `PointStore::write_external` 校验并入队；**不是** DTSP 执行完成确认。
- DTSP `apply_write` 被拒绝/抛错/超时受理失败：
  - 适配器记录包含 `point_id`、`dtsp_id`、值摘要与错误原因的日志；
  - 对该点位发布 `Bad`（按第 5.3 节保留最近有效值/时间戳，或失败检测时间），覆盖可能残留的暂存写入值；
  - 不自动把请求值伪造为 `Good`，不重试到无限；直到 DTSP 发布合法新样本才恢复质量。
- DTSP 接受并应用：DTSP 仿真核心更新内部状态，并通过上行通路发布应用后的权威值（Good，带该样本源时间）；如 DTSP 对值做了裁剪/限幅，以 DTSP 发布值为准，UA Client 通过下一次 Read/订阅看到真实结果。
- 非幂等命令（如复位、启动/停止）的防重复由 Methods 的 `idempotent` 提示/客户端确认与 DTSP 侧幂等逻辑承担；写回队列本身不保证恰好一次。

### 7.3 热重载与 generation 行为

- 适配器周期性读取 `context.generation()`；generation 变化时：
  1. 重建 `dtsp_id ↔ point_id` 映射，校验新配置的点位类型/权限/唯一性；
  2. 旧 generation 的映射立即失效，后续 DTSP 回调/旧样本不得再按旧映射写入 `PointStore`（按 `dtsp_id` 在当前映射中查不到即丢弃并计数，不按 `point_id` 猜测）；
  3. 对写回队列中旧 generation 的待处理请求：由于 `PointWriteRequest` 当前不携带 generation，适配器在检测到 generation 变化时必须先 drain 并丢弃旧待处理请求（记录丢弃数量），再启用新映射；宁可要求上位机重写，也不能把旧请求误发到新映射的另一个 DTSP 点位；
  4. 已删除点位停止发布并清理适配器缓存；新增点位按新配置映射；类型变更点位只按新类型发布，旧类型样本丢弃并计数，不做静默强制转换，直到收到新类型合法样本；
  5. 映射重建失败时记录错误并保持不向未知点位发布；不影响 OPC UA Server 现有地址空间与已有 `PointStore` 值（直到新配置校验/生成规则给出后续处理）。
- 当前采用不改公共结构、代次变化先 drain 丢弃的保守方案；若后续需要消除“generation 变化窗口内新写入被一起丢弃”的边界，可另行评审为 `PointWriteRequest` 增加代次字段。

## 8. 样例与可验证性

- 代表性点位样例：`docs/dtsp_points_sample.toml`，包含对象 `Process`、15 个展开后的点位（覆盖 Boolean / Int32 / Int64 / Double / String / Enum / DoubleArray / Int32Array / `struct` 语法糖字段 / 自定义 `structure`），以及一个 `SetValveOpening` Method 展示统一写回路径。
- 当前可用现有校验命令验证样例配置（不新增代码）：
  ```bash
  cargo run -p comm-points --example check_points -- docs/dtsp_points_sample.toml
  ```
- 待 DTSP 侧确认事项：
  1. DTSP 唯一 ID 命名与真实 DTSP 模型是否一致（本文 ID 为占位示例）；
  2. DTSP 侧质量码/错误分类是否能归并为 Good/Uncertain/Bad 三态，以及失败事件是否可感知（适配器入口为 `DtspHandle::publish_bad`）；
  3. DTSP 写入回调签名、同步/异步受理语义与拒绝回执方式（适配器边界为 `DtspWriteHandler::apply_write`）；
  4. 真实 DTSP 样本时间戳是否可用（决定走 `publish_with_time` 还是回退本地接收时间）；
  5. 采样周期以 DTSP 为准的边界是否认可（不复用 `sample_interval_ms` 历史采样字段）。

## 9. 实现落点与约束

- T10.1 契约实现位于 `crates/comm-points/src/dtsp.rs`（`DtspMapping` / `DtspPointSpec` / `DtspValueSpec` / `DtspFieldValueSpec` / `DtspStructureSpec` / `DtspEnumSpec` / `DtspMappingError`），`check_points` 示例已构建并校验该映射；单元测试见 `crates/comm-points/tests/dtsp_mapping.rs`；
- T10.2 运行时实现位于 `crates/comm-simulation/src/dtsp.rs`（只依赖 `comm-core`、`comm-points`），测试见 `crates/comm-simulation/tests/dtsp.rs`（11 个）；不修改 `comm-opcua` 协议实现；适配器实现 `PointValueSource`，通过 `CollectorHandle` / `PointUpdateSink` 供值，不直接操作 OPC UA Server。T10.3 应用接线在 `apps/opcua-server/src/dtsp.rs`，fake 端到端测试见 `apps/opcua-server/tests/dtsp.rs`；旧 `crates/comm-dtsp-source` 已删除。
- 回调线程经 `DtspHandle::{publish, publish_with_time, publish_with_quality, publish_bad}` 发布完整样本；写回由 `DtspSource` 内部独立线程消费 `WriteBackQueue` 并调用 `DtspWriteHandler::apply_write`，慢回调不阻塞样本转发。
- generation 变化时在映射写锁内丢弃旧代次合并样本、重建 `dtsp_id ↔ point_id` 映射并从 `PointStore` 重置最近有效值缓存；写回线程先丢弃旧代次队列，旧请求不发送到新映射。
- 详细组件、状态语义、现有单测与端到端测试说明见 `docs/DTSP数据源适配器.md`，收敛任务见 `docs/DTSP对接收敛目标.md`。