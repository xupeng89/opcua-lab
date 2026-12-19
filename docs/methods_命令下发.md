# Methods 命令下发（P1）

> 状态：服务端 + 客户端调用 + Client TUI 调用入口均已落地。
> 范围：只做“同步短动作 + 写点位”，不做长任务、异步回调与结构体参数；数组仅支持一维 `Double[]` / `Int32[]`。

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

`Boolean`、`Int32`、`UInt32`、`Int64`、`Double`、`String`、`Double[]`（`double_array`）、`Int32[]`（`int32_array`）。最多一个输入参数、一个输出参数；结构体与嵌套/多维数组不支持。

`UInt32` 没有对应的 `PointValue` 变体，落库时映射到 `Int64` 目标点位，并在输出时做 `0..=u32::MAX` 收窄。其他参数类型必须与目标点位类型一致；数组参数只能写同类型的一维数组点位，`Double[]` 元素拒绝 NaN/Infinity。

数组参数在 `InputArguments` 中按 `valueRank = 1` 声明；固定值同样支持 TOML 数组，例如 `value = [1, -2, 3]`。Client TUI 输入数组时可用 `[1.5, -2]` 或 `1.5, -2`（仅一个数组参数时整段输入都作为该数组）。

**枚举目标点位**（`data_type = "enum"`）：枚举在 PointStore 内按 `Int32` 存储，Methods 支持三种写法——固定 `value` 写变体名或枚举值（配置期按枚举定义校验）；`Int32` 输入参数写枚举值（运行期校验必须存在于定义中，否则 `BadOutOfRange`）；`String` 输入参数写变体名或 `display_name`（大小写不敏感，未知标签返回 `BadInvalidArgument`）。输出参数只支持 `Int32`，返回写入后的枚举值。

### 动作语义

1. 有固定 `value`：忽略输入参数，把固定值写入 `target`；
2. 无固定 `value`：必须配置一个输入参数，把参数写入 `target`；
3. 配置输出参数：先检查目标值能否用输出类型表示，再写入，最后返回写入后的值；
4. 写入与外部 OPC UA Write 共用 `PointStore::write_external`：校验点位 `access = read_write` 与 `limits` 范围，写入成功后记录历史、入 `WriteBackQueue`（配置了下游回写时与普通 Write 一样下发到 Modbus/PLC），并累加 `WriteStats` 的 `accepted` / `rejected`；
5. 失败状态码：目标只读 → `BadNotWritable`，目标点位不存在 → `BadNodeIdUnknown`，超出 `limits` → `BadOutOfRange`，类型不符 → `BadTypeMismatch`，非法值（如未知枚举标签）→ `BadInvalidArgument`。

固定值与输入参数不能同时存在；`target` 必须是 `access = read_write` 的标量或一维数组点位（Boolean/Int32/Int64/Double/String/Enum/Double[]/Int32[]），只读或类型不匹配会在配置校验期直接报错。

## 2. 权限与安全

- 方法节点注册在对象下，`role` 为唯一允许调用的角色（`admin` 例外）；
- 权限检查走 open62541 的 `getUserExecutableOnObject`，在进入业务回调前返回 `BadUserAccessDenied`；
- **配置了 methods 必须配置 `security.users`**（公共配置 `server_common.toml` 的 `[defaults.opcua.security]` 或实例文件的 `[connections.opcua.security]`），否则启动失败；这与点位 `read_roles/write_roles` 的约束一致；
- None 安全策略不能使用用户名密码登录，因此 methods 实际需要 Basic256Sha256 等安全端点；本地调试可显式打开 `allow_none_sessions = true`，但不建议用于交付。

## 3. 审计与错误码

每次允许执行的方法都会输出一行：

```text
[MethodAudit] ts=... user=operator role=operator session=... method=SetValveOpening args=75 result=accepted error=-
```

被角色拒绝的方法在权限回调输出 `result=rejected error=BadUserAccessDenied`；参数/写入失败输出对应状态码。参数文本会去掉换行并截断到 200 字符，避免日志注入。

客户端错误码归类：

| 服务端状态 | 客户端分类 | 典型原因 |
| --- | --- | --- |
| `BadArgumentsMissing` | `ArgumentsMissing` | 参数个数不足 |
| `BadInvalidArgument` / `BadTypeMismatch` | `TypeMismatch` | 参数类型不符（open62541 在回调前预检，通常返回前者） |
| `BadOutOfRange` | `OutOfRange` | 超出点位 `limits`、枚举值未定义或 UInt32 收窄失败 |
| `BadNotWritable` | `NotWritable` | 目标点位只读（通常已被配置校验拦截） |
| `BadUserAccessDenied` | `AccessDenied` | 角色不足 |
| `BadNotExecutable` / `BadMethodInvalid` | `NotExecutable` | 方法不存在/不可执行 |
| `BadInternalError` | `Internal` | 服务端内部错误 |

客户端 `call_timeout` 默认 5 秒（`DEFAULT_CALL_TIMEOUT`）；超时只返回 `Timeout`，不自动重试，避免非幂等方法重复执行。

## 4. 代码位置

- 配置模型与校验：`crates/comm-config/src/methods.rs`
- 服务端方法节点与回调：`crates/comm-opcua/src/server/methods.rs`
- 地址空间装配：`crates/comm-opcua/src/server/address_space.rs`
- 角色授权：`crates/comm-opcua/src/authorization.rs`
- 客户端调用封装：`crates/comm-opcua/src/client/call.rs`
- TUI 调用入口：`crates/comm-tui/src/input.rs`、`crates/comm-tui/src/runtime.rs`
- 端到端测试：`apps/opcua-server/tests/methods.rs`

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
cargo test -p comm-config methods --lib
cargo test -p comm-opcua call:: --lib
cargo test -p opcua-server --test methods
cargo test -p comm-tui
```

TUI pty 冒烟：`/` 过滤 `SetValve` → `c` → 输入 `75` → `Enter` → `y`，Events 输出 `Method Process.SetValveOpening(75.000) accepted -> 75.000`。

集成测试覆盖：方法节点浏览、`InputArguments` 读取、固定值调用、带参数调用、输出参数、PointStore 落库、缺参/类型错误、viewer 角色拒绝、审计行、目标 `limits` 越界拒绝且不落库（`methods_enforce_target_limits`）、一维数组点位/参数与 `valueRank = 1` 签名（`methods_support_array_points_and_arguments`），以及修改 `points.toml` 后新增、修改、删除方法的增量热重载与同一会话直接调用（`methods_change_hot_reloads_without_process_restart`）。TUI 单测覆盖方法节点标记、父对象解析、参数解析与 `y` 确认。

## 7. 已知边界

- Methods 配置变更随 `points.toml` 热重载增量生效：新增方法在线注册节点；修改同名方法先删除旧节点（含 InputArguments/OutputArguments 子节点）再按新配置注册；删除方法移除节点并注销授权（方法因父对象/目标未暴露而未注册时幂等跳过节点删除，不退化为整代重建）；父对象或目标点位迁移 namespace 时按旧布局移除方法并在新 NodeId 下重新注册；对象/点位/类型/View 变更同样走增量热重载（不兼容的显式类型定义或 VariableType 数据类型约束由启动校验与热重载共同拒绝），整个过程不重建 Server，会话与订阅保持；
- 回调运行在 open62541 服务线程，禁止 await、持有 tokio 锁或长阻塞；超过 100ms 会输出 slow 审计行；
- open62541-rs 的 `MethodCallbackContext::input_arguments()` 在“0 个参数且底层指针不是空数组哨兵”时会触发内部断言，当前无参数方法不调用该访问器；有参数方法的类型/个数由 open62541 在回调前预检；
- 不支持方法级自定义属性、结构体参数、嵌套/多维数组与异步任务编排；
- 枚举点位的输出参数只支持 `Int32`（不支持返回枚举标签字符串）。
