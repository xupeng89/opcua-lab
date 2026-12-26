# Methods 命令下发（P1）

> 状态：服务端建模/调用、客户端调用封装与 Client TUI 调用入口均已迁移到 async-opcua 0.20.1。
> 范围：只做“同步短动作 + 写点位”，不做长任务、异步回调与多维数组；参数支持内置标量、一维 `Double[]` / `Int32[]` 与配置内自定义结构体（`type = "structure"` + `struct_type`，含嵌套结构/结构数组/可选字段）。

## 1. 配置契约

在 `config/points.toml` 增加 `[[methods]]`：

```toml
[[methods]]
id = "SetValveOpening"
display_name = "Set Valve Opening"
parent = "Process"          # 必须是已定义的对象
role = "operator"           # 可调用角色；admin 始终可调用
browse_name = "SetValveOpening"  # 可选，缺省用 id
description = "设置阀门开度"
idempotent = true           # 非幂等方法由 TUI 二次确认

target = "ValveOpening"     # 写入目标点位
input_args = [{ name = "Opening", type = "double" }]
output_args = [{ name = "Current", type = "double" }]
```

固定值命令不需要输入参数：

```toml
[[methods]]
id = "ResetBatchCount"
display_name = "Reset Batch Count"
parent = "Process"
role = "operator"
target = "BatchCount"
value = 0
output_args = [{ name = "Current", type = "int32" }]
idempotent = true
```

### 参数类型

`Boolean`、`Int32`、`UInt32`、`Int64`、`Double`、`String`、`Double[]`（`double_array`）、`Int32[]`（`int32_array`）以及自定义结构 `Structure`（`type = "structure"`，并配置 `struct_type` 指向 `[[struct_types]]` 的 ID）。最多一个输入参数、一个输出参数；嵌套/多维数组不支持。

结构体参数示例（目标点位为 `data_type = "structure"` 且 `access = "read_write"`）：

```toml
[[methods]]
id = "SetController"
display_name = "Set Controller"
parent = "Process"
role = "operator"
target = "Controller"          # 结构点位，struct_type = "ControllerConfig"
input_args = [{ name = "Config", type = "structure", struct_type = "ControllerConfig" }]
output_args = [{ name = "Current", type = "structure", struct_type = "ControllerConfig" }]
```

- 结构体输入参数在线上是 `ExtensionObject`（默认二进制编码），服务端按目标点位的结构 codec 校验字段类型/长度/可选字段并拒绝 NaN/Infinity、内嵌 NUL（`BadTypeMismatch`/`BadInvalidArgument`）；
- 输出参数返回写入后的结构 `ExtensionObject`，结构体类型只需与目标点位的 `struct_type` 一致即可（配置校验会拒绝指向不存在或不一致的结构类型）；
- 结构类型目标点位不支持固定 `value`（配置校验拒绝）；客户端 TUI 文本输入暂不支持结构体参数，需通过客户端 API 传入 `ExtensionObject`（`parse_method_arguments` 会给出明确提示）。

`UInt32` 没有对应的 `PointValue` 变体，落库时映射到 `Int64` 目标点位，并在输出时做 `0..=u32::MAX` 收窄。其他参数类型必须与目标点位类型一致；数组参数只能写同类型的一维数组点位，`Double[]` 元素拒绝 NaN/Infinity。

数组参数在 `InputArguments` 中以 `valueRank = 1`、`arrayDimensions = [0]`（未知长度）声明；固定值同样支持 TOML 数组，例如 `value = [1, -2, 3]`。Client TUI 输入数组时可用 `[1.5, -2]` 或 `1.5, -2`（仅一个数组参数时整段输入都作为该数组）。

**枚举目标点位**（`data_type = "enum"`）：枚举在 PointStore 内按 `Int32` 存储，Methods 支持三种写法——固定 `value` 写变体名或枚举值（配置期按枚举定义校验）；`Int32` 输入参数写枚举值（运行期校验必须存在于定义中，否则 `BadOutOfRange`）；`String` 输入参数写变体名或 `display_name`（大小写不敏感，未知标签返回 `BadInvalidArgument`）。输出参数只支持 `Int32`，返回写入后的枚举值。

### 动作语义

1. 有固定 `value`：不接受输入参数，把固定值写入 `target`；
2. 无固定 `value`：必须配置一个输入参数，把参数写入 `target`；
3. 配置输出参数：先检查目标值能否用输出类型表示，再写入，最后返回写入后的值；
4. 写入复用 `PointStore::write_external`：校验点位 `access = read_write`、类型与 `limits` 范围，成功后更新当前值并通知订阅数据变化（`PointStore` 广播可被 `point_store_watcher` 采集为历史样本），并把 `PointWriteRequest` 推入共享 `WriteBackQueue`（与 Client Write 同一路径；由 DTSP 等数据源的写回线程按当前映射下发，不等待设备执行结果）；
5. 成功计数 `MethodCalls` / `ExternalWrites`，执行器拒绝计数 `MethodRejects`（上游 `validate_method_calls` 预检拒绝，例如参数个数超过签名，不进入执行器计数）；
6. 失败状态码：目标只读 → `BadNotWritable`，目标点位不存在 → `BadNodeIdUnknown`，超出 `limits` → `BadOutOfRange`，类型不符 → `BadTypeMismatch`，非法值（如未知枚举标签）→ `BadInvalidArgument`，缺少输入 → `BadArgumentsMissing`。

固定值与输入参数不能同时存在；`target` 必须是 `access = read_write` 的标量、一维数组或结构点位（Boolean/Int32/Int64/Double/String/Enum/Double[]/Int32[]/Structure），只读或类型不匹配会在配置校验期直接报错；结构体输入/输出参数的 `struct_type` 必须存在且与目标点位一致。

## 2. 服务端建模与权限

- 启动装配地址空间时为每个 `[[methods]]` 创建 `Method` 节点：挂在 `parent` 对象下（`HasComponent`），带 `Executable = true` / `UserExecutable = true`、`DisplayName`、可选 `Description`；
- 有输入/输出参数时同时创建 `InputArguments` / `OutputArguments` 属性节点（`HasProperty`，DataType 为 `Argument`，`ValueRank = 1`），供客户端读取方法签名；
- 调用由自定义 `InMemoryNodeManagerImpl::call` 处理：按 `method_id` 找到绑定，执行参数/枚举/limits 校验与写入；未知方法返回 `BadMethodInvalid`；
- 角色授权由 `LabAuthManager::is_user_executable` 实现：方法节点登记了 `role`，启用用户角色认证（配置了 `security.users`）后，匿名用户不可调用，`admin` 始终可调用，其他用户必须与 `method.role` 匹配，否则返回 `BadUserAccessDenied`；
- 未配置 `security.users` 时角色认证不启用，方法对匿名会话也可执行（与点位 `read_roles` / `write_roles` 行为一致）；这些角色约束需要配合 `security.users` 使用。

## 3. 审计与错误码

每次进入执行器的方法调用都会输出一行：

```text
[Method] method=SetValveOpening user=operator session=1 args=75 result=accepted duration_ms=0
[Method] method=SetValveOpening user=operator session=1 args=105 result=rejected error=BadOutOfRange (2151415808) (point-write)
```

参数文本会去掉换行并截断到 200 字符，避免日志注入。被 `is_user_executable` 拒绝的调用不会进入执行器。

客户端错误码归类：

| 服务端状态 | 客户端分类 | 典型原因 |
| --- | --- | --- |
| `BadArgumentsMissing` | `ArgumentsMissing` | 参数个数不足 |
| `BadInvalidArgument` / `BadTypeMismatch` | `TypeMismatch` | 参数类型不符或未知枚举标签 |
| `BadOutOfRange` | `OutOfRange` | 超出点位 `limits`、枚举值未定义或 UInt32 收窄失败 |
| `BadNotWritable` | `NotWritable` | 目标点位只读（通常已被配置校验拦截） |
| `BadUserAccessDenied` | `AccessDenied` | 角色不足 |
| `BadNotExecutable` / `BadMethodInvalid` | `NotExecutable` | 方法不存在/不可执行 |
| `BadInternalError` | `Internal` | 服务端内部错误 |

客户端 `call_timeout` 默认 5 秒（`DEFAULT_CALL_TIMEOUT`）；超时只返回 `Timeout`，不自动重试，避免非幂等方法重复执行。

## 4. 代码位置

- 配置模型与校验：`crates/comm-points/src/methods.rs`
- 服务端方法建模与执行：`crates/comm-opcua/src/server/methods.rs`
- 调用分发与订阅通知：`crates/comm-opcua/src/server/node_manager.rs`
- 方法角色注册/校验：`crates/comm-opcua/src/server/auth.rs`
- 启动装配：`crates/comm-opcua/src/server/lifecycle.rs`
- 客户端调用封装：`crates/comm-opcua/src/client/call.rs`
- TUI 调用入口：`crates/comm-tui/src/input.rs`、`crates/comm-tui/src/runtime.rs`
- 端到端测试：`crates/comm-opcua/tests/methods.rs`

## 5. TUI 调用

1. 在节点树中选中 `Method` 节点（树的类型列显示 `Method`）；
2. 按 `c`：客户端读取服务端 `InputArguments` 签名；
3. 无参数方法直接在底部提示 `Confirm method ...`，按 `y` 执行；
4. 有参数方法在 `Method args:` 行按签名顺序输入逗号分隔值，`Enter` 进入确认；
5. 再按 `y` 才真正下发调用；其他键取消。当前统一二次确认（`idempotent` 尚未作为节点属性暴露）；
6. 成功时 Events 输出 `Method ... accepted -> 输出值`，失败按 `MethodCallError` 分类输出。

`m` 已被 mDNS 浏览占用，因此方法调用使用 `c`（Call）。

## 6. 验证

```bash
cargo test -p comm-points --lib methods
cargo test -p comm-opcua --lib server::methods
cargo test -p comm-opcua --lib server::auth
cargo test -p comm-opcua --test methods
cargo test -p comm-tui
```

`crates/comm-opcua/tests/methods.rs` 端到端覆盖：方法签名 `InputArguments` 读取与类型/维度、固定值调用、`UInt32` 输入与输出收窄、写入后 `PointStore` 与客户端读回、订阅收到方法写入通知、类型不匹配/参数过多/缺参/越界拒绝且不落库、枚举标签匹配与未知标签拒绝、`Int32[]` 输入输出、结构体输入/输出（`InputArguments` 指向配置结构类型节点、`DynamicStructure` 编解码、失败不落库）、诊断计数；`comm-points` 结构方法配置校验覆盖缺失/未知/不一致 `struct_type`、非结构参数携带 `struct_type` 与结构目标固定值拒绝。`server::auth` 单测覆盖方法角色策略（未启用角色认证、匿名/未知用户拒绝、operator 允许、viewer 拒绝、admin 覆盖、未登记方法默认放行）。

## 7. 已知边界

- 当前方法节点仅在服务端启动时按配置注册，不随 `points.toml` 热更新增量增删改；修改配置后需重启服务端；
- 方法写入与当前 OPC UA Write 路径一致：更新 `PointStore`、通知订阅并推入 `WriteBackQueue`（`--source dtsp` 时由 DTSP 写回线程消费；其他数据源下队列入队但不消费，与 Client Write 行为一致）；`[history].enabled` 开启且目标点位启用历史时，经 `PointStore` watcher 进入历史存储（配置 `sqlite_path` 时同步落盘）；
- 不支持方法级自定义属性、多维数组、长任务与异步任务编排；
- 结构体参数在 TUI 中无文本输入格式（客户端 API 直接传 `ExtensionObject`）；
- 枚举点位的输出参数只支持 `Int32`（不支持返回枚举标签字符串）；
- `MethodCalls` 统计执行器接受的调用次数，`MethodRejects` 统计执行器内拒绝次数；上游预检（如参数个数超过签名）直接拒绝的调用不进入这两个执行器计数（`MethodRejects` 不包含）。