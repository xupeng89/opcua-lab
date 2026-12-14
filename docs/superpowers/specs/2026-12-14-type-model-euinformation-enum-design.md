# 类型模型增强：EUInformation 与枚举 DataType

日期：2026-12-14
状态：设计已确认（EUInformation + 枚举方案 A），开始实现

## 意图

让 `points.toml` 定义的地址空间在类型语义上更接近工业现场：

- 工程单位从普通字符串升级为标准 `EUInformation` 结构（UaExpert / 第三方客户端能读到单位码、单位名称）。
- 支持配置级枚举类型，点位以自定义 `Enumeration` DataType 建模，UaExpert 能按枚举名显示，而不是只看到裸整数。

这是 `docs/成熟度与演进路线.md` P1-4「点位模型表达能力」的低风险切片。

## 目标

- `EngineeringUnits` 属性节点 DataType 改为 `ns=0;i=887`（EUInformation），值写标准 `EUInformation` 标量；NodeId（`<id>.__meta.EngineeringUnits`）与 BrowseName 保持不变。
- 新增可选配置 `engineering_unit_id`（UNECE 码，i32），与现有 `engineering_unit` 配合；省略时 `unitId = 0`，不猜符号码。
- 新增 `[[enums]]` 配置段；服务端在声明命名空间下创建 `Enumeration` 子类型 DataType 节点并挂 `EnumStrings` 属性。
- 点位支持 `data_type = "enum"` + `enum_type = "<enum id>"`；`initial_value` 接受枚举名或整数。`PointStore` 内仍存 `Int32`，订阅/历史/写入/授权/桥接无需改造。
- 客户端 `read_point_metadata` 同时兼容新的 EUInformation 与旧的 String 属性（其他厂商 Server），把 DisplayName 填进现有 `engineering_unit`，并补充 `engineering_unit_id`。
- 为枚举点位提供客户端标签解析：读 `EnumStrings` 后 TUI 显示 `Running(1)` 之类的标签（无元数据时退回数字）。

## 非目标

- 自定义 `Structure DataType` / `ExtensionObject` 整体读写（P1-4 剩余部分，另行立项）。
- 自定义 `ObjectType` / `VariableType` 定义；`limits` 扩展到非 Double。
- 枚举的 `EnumDefinition` 属性 / `EnumValues` 属性（先只写 `EnumStrings`，兼容 UaExpert 与 1.04 客户端常见读取方式）。
- 枚举与 Modbus 采集绑定（校验直接拒绝，保持 Modbus 只支持 boolean/int32/double）。
- 数据库/桥接/历史侧的类型元数据；枚举在它们看来就是 Int32。

## 方案与取舍

### EUInformation

- 配置不改旧字段语义：`engineering_unit = "°C"` 继续作为 `DisplayName`；新增可选 `engineering_unit_id`。**不内置符号→UNECE 码映射表**，避免写错码；需要标准码时显式配置。
- `unit_id > 0` 时 `namespaceUri` 使用 UNECE CEFACT URI `http://www.opcfoundation.org/UA/units/un/cefact`，为 0 时留空。
- 服务端节点 NodeId/BrowseName 与现在一致，只换 DataType 与值类型；客户端 `read_point_metadata` 先尝试 `EUInformation`，失败退回字符串，保证对旧 Server/旧客户端双向兼容。
- vendored fork (`crates/open62541`) 已有 `ua::EUInformation` 与 `UA_TYPES_EUINFORMATION`，只补构造函数（仿照 `Range::new`）与 `UnitId::value()`。

### 枚举（方案 A：自定义 Enumeration DataType）

- 配置（`points.toml`）：

  ```toml
  [[enums]]
  id = "ProcessMode"
  # namespace / browse_name 可选；缺省取主命名空间 / id
  display_name = "过程模式"
  variants = [
    { name = "Idle", value = 0 },
    { name = "Running", value = 1 },
    { name = "Fault", value = 2 },
  ]

  [[points]]
  id = "Mode"
  parent = "Process"
  browse_name = "Mode"
  display_name = "运行模式"
  data_type = "enum"
  enum_type = "ProcessMode"
  initial_value = "Idle"   # 也接受整数，如 0
  access = "read_write"
  ```

- 服务端节点：
  - DataType 节点：NodeId `ns=<enum ns>;s=<enum id>`，参考 `HasSubtype` → `ns=0;i=29`（Enumeration），`isAbstract=false`，DisplayName/BrowseName 取配置。
  - `EnumStrings` 属性：挂在 DataType 节点下（`HasProperty`），BrowseName 为 `ns=0` 的 `EnumStrings`，DataType `LocalizedText`（`ns=0;i=21`），ValueRank=1，值为按值顺序排列的 `LocalizedText[]`（变体名或其 `display_name`）。
  - 枚举点位变量：DataType 属性指向该枚举 NodeId，ValueRank=-1；值仍为 `Int32`（线上与 `PointStore` 都不变）。写入前已有的 open62541 类型兼容检查会沿 `自定义枚举 → Enumeration → Int32` 放行。
- 命名空间：枚举类型与使用它的点位必须同命名空间（与多命名空间「不做跨 ns 引用」的既有约束一致），校验拦截跨 ns 引用。
- 客户端：点位元数据新增枚举标签列表（需要按 DataType 属性找枚举节点并读 `EnumStrings`），TUI 在显示值时若命中则附加标签。

## 校验规则（comm-config）

- `engineering_unit_id` 必须与 `engineering_unit` 同时出现，值不能为负。
- `[[enums]]`：`id`/`display_name` 不能为空；`variants` 非空；变体名唯一且非空，变体值唯一；枚举 ID 与对象/点位/方法/视图共用节点 ID 空间不得冲突。
- `data_type = "enum"` 必须配置 `enum_type` 且引用已存在的枚举；非 enum 点位不得配置 `enum_type`；`initial_value` 必须是合法变体名或变体值之一。
- 枚举点位不支持 `simulation`、`limits`（与现有「仅 Double」校验一致），不支持 `modbus` 绑定。

## 测试缝（seams）

- `comm_config::validate_points`：配置校验失败/通过路径（纯函数）。
- 真实 Server + open62541 客户端（`crates/comm-opcua/src/server/integration_test.rs`）：读属性 DataType、读 `EngineeringUnits` 值为 EUInformation、读枚举节点/`EnumStrings`、枚举点位读写与类型属性。
- `comm_opcua::client::attributes::read_point_metadata`（真实 Server 端到端 + 纯转换单测）：新旧单位属性兼容、枚举标签读取。
- 客户端/TUI 纯函数（标签格式化）单测。

## 实现补充（落地时确定）

- 枚举除了 `EnumStrings`，还通过 open62541 1.4 的 `UA_Server_addDataTypeFromDescription(EnumDescription)` 注册自定义 `UA_DataType`（`typeKind = ENUM`）：客户端写入的 Int32 由 open62541 自动调整成枚举类型，`DataTypeDefinition` 属性可读；回调数据源读值时以该自定义类型编码 Int32（`CustomDataType::int32_variant`），写入解析同时接受枚举类型与内置 Int32（`Variant::to_enum_i32`）。
- 枚举同时写 `EnumValues`（`EnumValueType[]`，显式 `value`，支持任意 int32 取值）；`EnumStrings` 只在取值恰为 `0..n-1` 连续时写，供只认下标的老客户端。因此取值不再要求连续。
- 枚举点位可作为 `[[methods]]` 写入目标：固定值按枚举定义解析，`Int32` 参数校验枚举值、`String` 参数按变体名/展示名解析，输出参数仅 `Int32`；仍不支持 Modbus 绑定。
- 客户端 `read_point_metadata` 新增 `enum_values`（`(value, label)`，优先 `EnumValues` 回退 `EnumStrings`），`write_typed_value` 支持枚举标签/定义中的整数，TUI 显示 `标签 (值)`。

## 限制与后续

- 枚举只写 `EnumStrings`，不写 `EnumDefinition` 属性 / `EnumValues`；后者需要 open62541 扩展属性写入支持，可作为下一期。
- 枚举值仍以 Int32 存储，Modbus/MQTT/历史看到的是整数；Modbus 绑定直接拒绝枚举点位。
- 热重载仍整代重建 UA_Server（既有行为）。
