# Point 领域模型设计

> 状态：T9（2026-12-22）已落地，代码与本文一致。
>
> 证据来源：`crates/comm-points/src/{domain,points,validator,loader,edit}.rs`、`crates/comm-core/src/point/model.rs`、`crates/comm-core/src/store/memory.rs`、`crates/comm-opcua/src/server/{node_manager,auth,lifecycle}.rs`；配置字段细节见 `docs/点位配置说明.md`，IoType 与 DataType 组合表见 `docs/类型兼容矩阵.md`。

## 1. 目标与边界

Point 是通信层、仿真与 DTSP 适配器共享的最小工业数据单元。本模型把点位的**工业语义**集中为协议无关的领域类型，把协议细节留给各适配器：

- `comm-core` 保持协议无关，不引入当前协议栈（async-opcua）的 `NodeId` / `Variant` / `DataValue` 或其他协议类型。
- `comm-points` 负责配置解析、默认值、校验与文本编辑；通信适配器只做协议映射和必要的协议级校验。
- 不把领域元数据塞进 `PointValue`（`PointValue` 仍然只承载值）；保留 `PointKind`、点位 ID 与 NodeId 映射规则。
- 不引入自动单位换算。

### 1.1 依赖方向与落位决策（与初始设想的差异）

原设想把全部领域原语放在 `comm-core`，但现有依赖方向是 `comm-points ← comm-core ← 各适配器`（`comm-core` 为读取 `PointsConfig` 已经依赖 `comm-points`）。若把配置层要用的原语放进 `comm-core` 会形成循环依赖，因此实际落地为：

- 领域原语定义在 `comm-points::domain`：`AccessLevel`、`UserAccessLevel`、`EngineeringUnit`、`EngineeringRange`、`WriteLimits`、`ENGINEERING_UNIT_NAMESPACE_URI`、`is_io_type_compatible`；
- `comm-points` crate 根直接重导出这些类型，供 `comm-points`、`comm-tui` 与配置示例使用；
- `comm-core` 依赖并重导出（`comm_core::{AccessLevel, UserAccessLevel, EngineeringUnit, EngineeringRange, WriteLimits, ENGINEERING_UNIT_NAMESPACE_URI}` 与 `comm_core::point`），并定义运行时元数据结构 `PointMetadata`；
- 适配器通过 `comm-core` 取得领域类型与 `PointStore` 规则，不需要知道 `comm-points` 的配置细节。

这样既保持 `comm-core` 协议无关，也避免在多层重复定义 `PointIoType` / `PointDataType`。`PointMetadata` 的字段仅由这些领域类型组成，不包含任何协议类型。

## 2. 模型结构

```text
PointConfig（comm-points，配置层）
├── id / parent / browse_name / display_name / description / namespace
├── point_kind: PointKind                （保留：telemetry / setpoint / status / command）
├── io_type: Option<PointIoType>         （AI / AO / DI / DO，工业信号方向与性质）
├── data_type: PointDataType             （Boolean / Int32 / Int64 / Double / String /
│                                         DoubleArray / Int32Array / Enum / Structure / Struct）
├── initial_value / 类型引用字段
├── access: PointAccess                  （read_only / read_write）
├── read_roles / write_roles             （节点级角色规则）
├── engineering_unit / engineering_unit_id（兼容字段）
├── engineering_range: Option<EngineeringRange>  [points.engineering_range] low/high
├── write_limits: Option<WriteLimits>            [points.write_limits] min/max
├── limits: Option<LimitsConfig>         （已弃用：[points.limits] min/max，兼容映射）
└── simulation / modbus / dtsp / history / stale_after_ms ...

PointMetadata（comm-core，运行时元数据）
├── access: AccessLevel
├── engineering_unit: Option<EngineeringUnit>
├── engineering_range: Option<EngineeringRange>
└── write_limits: Option<WriteLimits>
```

`PointValue`（`comm-core`）独立承载 Boolean / Int32 / Int64 / Double / String / 数组 / Enum 值 / Structure 值；`PointState` 记录值、质量、时间戳、修订号与陈旧计时，不持有配置元数据。

配置访问方法（`PointConfig`）：

| 方法 | 语义 |
| --- | --- |
| `access_level()` | `AccessLevel::from_point_access(self.access)` |
| `engineering_unit_domain()` | 名称非空时构造 `EngineeringUnit::new(name, engineering_unit_id.unwrap_or(0))` |
| `effective_engineering_range()` | 显式 `engineering_range` 优先；否则旧 `limits` 等值映射为 `low=min, high=max` |
| `effective_write_limits()` | 显式 `write_limits` 优先；否则旧 `limits` 等值映射；再否则回退 `simulation.min/max` |
| `uses_legacy_limits()` | 是否仍在使用已弃用的 `limits` |

`StructFieldConfig` 拥有同样的 `engineering_range` / `write_limits`（以及旧 `limits`）与 `effective_*` 方法，`expand_structs` 会把它们复制到展开后的子点位。其他结构字段也保留单位与新旧限制字段，语义与点位一致。

## 3. IoType 与 DataType

### 3.1 职责划分

- **IoType**（`PointIoType`）描述工业信号的方向与性质：`AI` 模拟量输入、`AO` 模拟量输出、`DI` 开关量输入、`DO` 开关量输出。它不作为 OPC UA DataType 使用，也不替代 `data_type`；不配置 `io_type` 时不创建 UA `IoType` 属性，仍按 `data_type` 建模。
- **DataType**（`PointDataType`）描述实际数据类型，决定 `PointValue` 变体、UA DataType、ValueRank、历史编码、MQTT/Modbus/DTSP 映射。
- 各适配器负责把 `PointDataType` 映射到协议类型；`PointIoType` 只做兼容性校验与展示，不直接改变协议类型。

### 3.2 兼容性规则与扩展机制

`PointIoType::accepts_data_type` 给出兼容矩阵（`is_io_type_compatible` 为其函数形式），校验在 `comm-points/src/validator.rs` 的统一配置校验阶段执行（启动与热重载、结构字段各自校验）：

| IoType | 允许的 DataType |
| --- | --- |
| `AI` / `AO` | `Double`、`Int32`、`Int64`、`DoubleArray`、`Int32Array` |
| `DI` / `DO` | `Boolean`、`Int32`、`Int64`、`Int32Array`、`Enum` |
| 任意 | `String`、`Struct`、`Structure` 均不兼容（报错“不兼容”并提示该 IoType 允许的类型） |

说明：

- 不是“AI/AO 只能 Double、DI/DO 只能 Boolean”：模拟量允许整数和数值数组（工业上常见整型采样/数组通道），开关量允许整数状态码/计数数组/枚举（如模式/档位反馈）。
- 枚举通过 `PointDataType::is_numeric_scalar()` 不参与数值范围校验；String/Boolean/数组/枚举/结构不做数值写入范围校验。
- 扩展方式：在 `PointIoType::accepts_data_type` 单点维护矩阵，并同步 `docs/类型兼容矩阵.md` 与 `validator.rs` 单测；`validator` 的 `io_type_allowed_types` 会按矩阵生成错误提示，不需要在适配器另写规则。
- 未声明 `io_type` 的点位不做该项校验，保持已有配置兼容。

## 4. AccessLevel 与权限模型

### 4.1 两个层次

| 类型 | 含义 | 生产者 |
| --- | --- | --- |
| `AccessLevel { read, write }` | 点位**允许**具备的访问能力，仅由配置 `access`（`read_only` / `read_write`）决定 | `PointConfig::access_level()` / `PointMetadata.access` |
| `UserAccessLevel { read, write }` | **当前用户**实际拥有的有效能力 = 点位能力 ∩ 角色规则 | `UserAccessLevel::from_access_and_roles(access, role_allows_read, role_allows_write)` |
| `read_roles` / `write_roles` | 节点级角色规则；缺省表示所有已登录用户允许（仍受 AccessLevel 约束） | `comm-opcua/src/authorization.rs` 的 `NodePolicy` |

`AccessLevel::bits()` / `from_bits()` 与 OPC UA `AccessLevel` / `UserAccessLevel` 的 `CurrentRead = 0x01`、`CurrentWrite = 0x02` 位对应（只保留读写位）。`admin` 是内置全权限角色：`UserAccessLevel = UserAccessLevel::from_access_and_roles(policy.access, true, true)`，仍不会突破点位 AccessLevel（只读点位对 admin 仍无写位）。

### 4.2 统一判定路径

- 配置校验：`PointConfig::access_level()`；`PointMetadata.writable` 已移除，运行时统一读取 `PointMetadata.access`（`is_writable()` 等价 `access.can_write()`）。
- OPC UA 节点注册：`AccessLevel` 属性写入 1/3 位；授权回调对已登记点位返回 `UserAccessLevel.bits()`；未登记节点（对象、NamespaceArray、属性子节点等）保持 `0xFF` 兼容行为；匿名未登录会话返回 `0`。
- 业务入口：**所有外部写入最终都经过 `PointStore::write_external()`**。它先检查 `metadata.access.can_write()`（失败 `NotWritable`），再对数值标量（`Double` / `Int32` / `Int64`）检查 `write_limits`（越界或非有限值 `OutOfRange`）。MQTT 下行、DTSP 写回、Methods、HistoryUpdate 与 OPC UA Client Write 走同一入口或共享同一领域判定。
- OPC UA 角色拒绝发生在 `authorization.rs` 访问控制回调（`BadUserAccessDenied`）；`PointStore` 不感知角色，但任何协议入口都不能绕过 `access` 与 `write_limits`。
- `read_roles` / `write_roles` 在 `comm-opcua` 授权层的 `role_allows_read` / `role_allows_write` 中执行；HistoryRead / HistoryUpdate 复用 `read_allowed` / `write_allowed`。所有登记点位（包括没有角色限制的点位）都会登记 `NodePolicy`，确保 `AccessLevel` 变化和角色规则走同一条路径。
- 兼容性：匿名访问保持“未登录返回 0”；已有用户角色配置语义不变；`access = read_only` 的点位即使 `write_roles` 允许某角色写，`UserAccessLevel` 也不含写位，写入返回 `BadNotWritable` / `BadUserAccessDenied`（取决于拒绝层）。

### 4.3 外部写入入口覆盖

| 入口 | 如何遵循统一规则 |
| --- | --- |
| OPC UA Write / Methods | 授权回调判定角色与 `UserAccessLevel`；`PointStore::write_external` 判定 `access` 与 `write_limits` |
| MQTT 下行 `/set/<id>` | 桥接调用 `PointStore::write_external`，无独立权限旁路；只读点位/越界均拒绝并计入 `rejected` |
| DTSP 写回（`WriteBackQueue`） | `MappedPoint::writable` 来自 `point.access_level().can_write()`；写回前 `validate_write`（类型规格 + 与 `PointStore` 相同的 `WriteLimits::allows`），越界丢弃并计 `write_dropped` |
| Modbus | 无独立外部写入入口：写入队列只接收 `PointStore::write_external` 已接受的值，codec/binding 只做类型映射 |
| HistoryUpdate / 其他 | 经 `authorization.rs` 的写权限判定后进入 `PointStore` |
| Simulation | 仅生成 Double 仿真值并通过内部 `update()` 写入，不是外部写入入口 |

## 5. EngineeringUnit

`EngineeringUnit { display_name, code, namespace_uri: Option<String> }` 是统一领域类型：

- `display_name`：单位显示名称（如 `°C`、`m³/h`），配置仍由 `engineering_unit` 提供（≤32 字符，非空白）；
- `code`：UNECE CEFACT Common Code 单位编码（如 `°C = 4408652`），配置仍由 `engineering_unit_id` 提供，必须与 `engineering_unit` 同时出现；
- `namespace_uri`：单位编码所属命名空间。`EngineeringUnit::new(name, code)` 在 `code > 0` 时自动填 `http://www.opcfoundation.org/UA/units/un/cefact`，`code == 0` 时为空；`with_namespace` 用于自定义编码命名空间；
- 兼容：配置字段 `engineering_unit` / `engineering_unit_id` 不变；`PointConfig::engineering_unit_domain()` 在名称非空时构造领域对象，名称存在但编码缺省按 0 处理；
- OPC UA 映射：`address_space.rs` 将 `EngineeringUnit` 写入 `EngineeringUnits` 属性（标准 `EUInformation`：`namespaceUri`、`unitId`、`displayName`、`description`）。无编码时 `namespaceUri` 为空字符串、`unitId = 0`；客户端 `read_point_metadata()` 继续返回 `engineering_unit` 与 `engineering_unit_id`；
- 明确不做任何自动单位换算；同一单位语义在 DTSP、MQTT、Modbus、历史与 UI 中保持一致，只作为元数据与展示。

## 6. EngineeringRange 与 WriteLimits

两个概念严格分离，不再让一个 `limits` 字段同时承担量程与写入校验：

| 类型 / 配置 | 语义 | 生效范围 | OPC UA 映射 |
| --- | --- | --- | --- |
| `EngineeringRange { low, high }` / `[points.engineering_range]` | 工程量程（测量或控制量的工程范围，如 0..200℃） | 仅元数据与展示；**不参与**写入校验 | `AnalogItemType` 的 `EURange`（`Range { low, high }`）；数值标量且配置了 `effective_engineering_range()` 时默认按 `AnalogItemType` 建模 |
| `WriteLimits { min, max }` / `[points.write_limits]` | 外部允许写入的数值范围（如 0..150℃） | 仅数值标量 `Double` / `Int32` / `Int64` 的外部写入校验（含边界）；String、Boolean、数组、枚举、结构不校验 | 不映射为 `EURange`；只约束写入 |

- 两者可以不同（例如 `engineering_range = 0..200`、`write_limits = 0..150`）；只有 `write_limits` 时点位仍为 `BaseDataVariableType`，无 `EURange`；只有 `engineering_range` 时写入不受限。
- 数值校验规则：`WriteLimits::is_valid()` 要求有限数值且 `min <= max`；整数类型点位的 `min/max` 必须是整数值，Int32 必须在 Int32 范围，Int64 限 ±2^53（与配置校验一致）；`allows(value)` 要求有限且在 `[min, max]` 内；`NaN`/`Infinity` 一律拒绝。
- 校验位置：`validator.rs::validate_engineering_range` / `validate_write_limits` 在启动与热重载时校验参数与适用类型；`PointStore::write_external` 在运行时对数值标量执行写入限制；`comm-simulation` 的 DTSP 写回路径（`src/dtsp.rs`）在写回前复用同一领域规则（旧 `comm-dtsp-source` 待 T10.3 删除）。
- 旧 `limits` 兼容迁移：
  - 旧 `[points.limits]`（`min/max`）仍可加载，**等值映射**为 `engineering_range(low=min, high=max)` 与 `write_limits(min, max)`，语义不静默改变（旧配置原本既作为 `EURange` 又作为写入范围）；
  - `limits` 不能与 `engineering_range` 或 `write_limits` 同一层级同时配置，校验直接报错；
  - `loader.rs` 加载旧 `limits` 时向 stderr 输出 `[Config] 警告: 点位 <id> 使用已弃用的 [points.limits]...`（结构字段同理）；
  - TUI 编辑新字段时（`edit.rs`）自动把旧 `limits` 就地迁移为显式 `engineering_range` + `write_limits` 并移除 `limits`，避免混用校验失败且语义不丢；
  - `effective_write_limits()` 的兼容回退顺序：显式 `write_limits` > 旧 `limits` 映射 > `simulation.min/max`（旧行为“未配 limits 时回退 simulation 区间”保留）；`effective_engineering_range()` 只取显式 `engineering_range` 或旧 `limits`，不回退 simulation。
- 热更新：`engineering_range`、`write_limits`、`engineering_unit_id` 变化均归类为点位元数据更新（增量更新节点属性与 `PointStore` 元数据，不重建 UA_Server），见 `hot_update.rs::classifies_engineering_range_write_limits_and_unit_changes`。

## 7. 配置兼容与校验摘要

推荐写法：

```toml
[[points]]
id = "Temperature"
parent = "Process"
data_type = "double"
io_type = "ai"
initial_value = 25.0
engineering_unit = "°C"
engineering_unit_id = 4408652
access = "read_only"

[points.engineering_range]
low = 0.0
high = 200.0

[points.write_limits]
min = 0.0
max = 150.0
```

校验规则（`comm-points/src/validator.rs`）：

- `io_type` ↔ `data_type` 必须兼容；
- `engineering_range` / `write_limits` 仅适用于数值标量（Double / Int32 / Int64）；
- 旧 `limits` 与 `engineering_range` / `write_limits` 不得混用；
- 其余既有规则（id 唯一、初始值类型、枚举/结构引用、dtsp 约束等）保持不变。

## 8. 各模块职责与改动

| 模块 | 职责 / 本次改动 |
| --- | --- |
| `comm-points` | 新增 `domain.rs` 领域原语；`points.rs` 兼容矩阵与配置访问方法；`validator.rs` IoType/范围/写入限制校验；`loader.rs` 旧 limits 警告；`edit.rs` TUI 字段与新字段迁移；测试 90 个 |
| `comm-core` | `PointMetadata` 改为 `AccessLevel` + `EngineeringUnit` + `EngineeringRange` + `WriteLimits`；重导出领域类型；`PointStore::write_external` 统一 access / write_limits |
| `comm-opcua` | `AccessLevel`/`UserAccessLevel` 属性与授权回调；`EUInformation`、`EURange` 映射；元数据热更新；新增工程属性与角色权限集成测试 |
| `comm-simulation`（DTSP） | `DtspPointSpec.write_limits`、`validate_write`、写回路径复用领域规则；`writable` 来自 `access_level()`；旧 `comm-dtsp-source` 待 T10.3 删除 |
| `comm-mqtt` | 下行写回本就走 `PointStore::write_external`，无旁路；测试夹具适配 `PointMetadata` 新字段并补权限/写入限制测试 |
| `comm-modbus` | 无独立外部写入入口，仅做类型映射；仅机械适配 `tests/e2e.rs` 的 `PointMetadata` 字面量 |
| `comm-simulation` | 仅生成 Double 仿真值并通过内部 `update()` 写入，无外部写入入口，无需修改 |
| `comm-tui` | Point page 展示 IoType、DataType、单位与 `Ranges` 分区（Engineering range / Write limits），支持字段级编辑与旧 limits 兼容展示 |
| `config/`、`docs/` | `points.toml`、`points-no-security.toml`、`dtsp_points_sample.toml` 等值迁移到新字段；同步更新四份文档与 `TODO.md` |

## 9. 已知边界与后续风险

- 数组类型（`DoubleArray` / `Int32Array`）目前不做数值写入范围校验（与旧行为一致），仅校验类型/长度/有限值；如需对数组元素设限，应作为单独的领域扩展。
- 旧 `limits` 到新字段的兼容映射是等值映射（量程与写入限制相同）；若用户希望工程量程与写入限制不同，需要显式拆分配置。
- `engineering_unit_id` 与 `engineering_unit` 仍由配置层成对校验；领域类型允许独立构造自定义命名空间，但配置尚不暴露自定义命名空间字段。
- `comm-opcua` 的 `PointMetadata` 客户端侧结构（`client/attributes.rs`）保持原有 `engineering_unit` / `engineering_unit_id` 字段以兼容外部客户端；运行时元数据与配置字段通过适配层转换。