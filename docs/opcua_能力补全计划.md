# OPC UA 能力补全计划（v2）

> 状态（2026-12-25）：本文件保留作为 P0–P4 历史补全计划与设计记录；**当前真实能力与剩余任务以 `TODO.md` 顶部“当前剩余任务清单”与 `docs/成熟度与演进路线.md` 为准**。文中迁移前 open62541 实现细节、`apps/opcua-server/tests/*` 路径与“全部落地”表述已不代表当前代码。
>
> 当前协议栈：`async-opcua = "=0.20.1"` + Tokio；最新本地基线 **695 passed / 0 failed / 7 ignored**（2026-12-25，T17 24h Soak 恢复与 1h 正式 Soak 后待提交），`cargo fmt`/`clippy -D warnings` 通过；正式 1h Soak 与 CPU/RSS 曲线通过（`docs/T17-迁移后1小时Soak基线.md`）。
>
> 当前已落地主线：P0–P3 基础能力在 async-opcua 上重建；自定义 View、多 Server Workspace、Server TUI F1/F2/F3、订阅死区（含百分比）、`modify_intervals`、`modify_deadband`/`modify_item_deadband`（运行期动态改过滤器与失败回滚）、结构类型（嵌套结构、结构数组、可选字段、整值与字段读写、结构历史/SQLite）、37 个标准聚合、事件历史、独立标准 LDS 进程、mDNS、局域网扫描均已有代码与测试。
>
> 当前主要未完成/受限（详见 `TODO.md`）：DTSP 对接收敛（T10：T10.1–T10.3 已完成，`--source dtsp` 已接线且旧 `comm-dtsp-source` 已删除，仅剩 T10.4 真实 DTSP 环境手工验收）；完整增量配置热更新仍未实现（T12 已先完成 UI/文档提示一致性修正，T19 已恢复服务端逐点陈旧降级与 `points.toml` 陈旧阈值热更新，见 `TODO.md`）；服务端证书运行时热轮换仍未实现（T13 已完成脚本/安全页/文档与信任提升行为对齐，CRL/OCSP 不生效、服务端 CA 链限制已写入验收矩阵）；类型 `Union`/类型成员嵌套与可选成员（T5.2 续 / T14）；事件历史 `InView`/`RelatedTo`、`HistoryServerCapabilities` 标志、结构点 processed 聚合；Methods 多维数组/长任务；async-opcua 0.20.1 `ModifyMonitoredItems` 不刷新 EURange（非 Percent 创建后切 Percent 受服务端限制）；迁移后本地 1h Soak/资源曲线与故障已验证（`docs/T17-迁移后1小时Soak基线.md`），Windows 24h/CTT 与真实 DTSP 待验证（T17）。

## 1. 现状判定

当前项目是 **“OPC UA 数据访问（DA）+ 常用服务集子集”的实现**，不是全服务集实现：

- 已在 async-opcua 上具备：SecureChannel / Session / Read / Write / Browse（**已按会话角色裁剪受限节点**）/ Subscription（含客户端绝对/百分比死区、`modify_intervals`、运行期 `modify_deadband`/`modify_item_deadband` 与失败回滚）/ GetEndpoints / 独立 LDS 进程 `opcua-lds` + 客户端查询 + Server 注册 / mDNS / 重连恢复 / 点位读写与历史角色校验 / 审计 / 自定义 View（服务端注册，只做地址空间组织）/ Methods / Events / History（raw、37 聚合、readAtTime、readModified、Update/Delete、事件历史、SQLite 持久化）/ 配置级枚举、ObjectType、VariableType、自定义 Structure DataType（嵌套、结构数组、可选字段）与标准 `EUInformation`/`EURange`
- 仍缺/受限：`points.toml` 非历史配置、入口配置与证书自动热重载（T12 已修正 UI/文档提示，完整增量热更新未实现）；服务端证书运行时热轮换、CRL/OCSP、服务端 CA 链完整校验（async-opcua 0.20.1 限制）；DTSP 运行期接入；PubSub、GDS、ECC 安全策略、X509 用户令牌（项目级显式 TransferSubscriptions 入口已移除，断线恢复由 managed 重建；异步栈内部会话重激活按上游机制使用 TransferSubscriptions/重建）
- 部分：类型系统（缺 `Union`；类型成员仅一级 Mandatory 变量成员，无嵌套对象/方法成员与可选成员；结构点 processed 聚合不支持；枚举字段读取为 Int32；结构点不能绑定 Modbus）；Methods（仅短动作同步写点位，支持结构体输入/输出，不支持多维数组、长任务/异步回调）；事件历史（缺 `InView`/`RelatedTo`）；事件规则/类型仅启动建模

成熟度自评 55%–65%（协议栈迁移后基础能力完整，但安全裁剪、热更新与工业验证需补齐；详见 `docs/成熟度与演进路线.md`）。“先正确性、再业务能力、最后交付级”的前三阶段在旧协议栈上已完成，当前处于 **async-opcua 迁移后的能力对齐与工业验证阶段**。

## 2. 范围

| 阶段 | 主题 | 目标 |
| --- | --- | --- |
| P0-A | 正确性与一致性 | P0-1/2/3/4/7，不改变现有默认连通性，随时可回归 |
| P0-B | 安全默认收紧 | P0-5/6，会改变默认行为，单独一批做迁移与回归 |
| P1 | Methods 命令下发 | 支持客户端调用服务端方法（带权限与审计） |
| P2 | Events 报警 | 服务端事件源 + 客户端事件订阅 + TUI 事件流 |
| P3 | History 趋势 | 历史数据读取（依赖外部存储，先做方案验证） |
| P4 | 交付级能力 | 跨会话订阅转移项目能力 / GDS / ECC，观察项，不排期 |

### 不做（本期）

- PubSub：无业务驱动，库虽编译开启但配置面与测试成本高
- 服务端冗余（Redundancy）：超出单机 lab 定位
- 完整信息模型建模（ObjectType / VariableType / 自定义 DataType）：等真实设备模型需求
  - 已落地：对象/点位可配 `type_definition` 引用已有 ObjectType；`Double + limits` 的点位按 `AnalogItemType` 建模并暴露 `EURange`；配置级 `[[enums]]`、`[[object_types]]`、`[[variable_types]]`、`[[struct_types]]`（自定义 Structure DataType，含嵌套结构、结构数组、Optional 字段）；标准 `EUInformation` 工程单位；结构点历史与 SQLite 持久化
  - 仍未做：结构字段 `Union`；类型成员仅一级 Mandatory 变量成员（无嵌套对象/方法成员、无可选成员）；结构点 processed 聚合
- GDS 服务端：open62541 不提供，需外部 PKI，单独立项

## 3. P0-A：正确性与一致性（约 1 周）

> 原则：不改默认连通性、不改安全默认值，现有联调链路保持可用。

### P0-1 补 SourceTimestamp（已完成 2026-12-01）

- 现状：`crates/comm-opcua/src/data_source.rs:177` 只 `with_status`，`PointState.timestamp` 没有传给客户端
- 改动：
  - `common/conversion.rs` 增加 `systemtime_to_ua_datetime`（Unix epoch → 100ns ticks）
  - `PointDataSource::read` 改为 `DataValue::new(variant).with_status(&status).with_source_timestamp(&ts)`
  - 客户端链路已解析 `source_time`，TUI Details 增加“源时间”一行（缺失显示 `-`）
- 验收：
  - 单测：读回 DataValue 的 `source_timestamp` 等于 `PointStore` 中的 `timestamp`
  - 集成：asyncua 读取断言 SourceTimestamp 非空且随模拟更新推进
  - TUI：模拟更新后 Details 显示源时间

### P0-2 订阅死区（DataChangeFilter，已完成 2026-12-01）

- 现状（迁移前历史）：`client/subscription.rs` 的 `SubscriptionOptions` 无过滤项，值抖动即上报
- 语义（评审补充）：
  - **只对数值型生效**：Int32 / Int64 / Double（数组本期不挂）
  - `DataChangeTrigger = StatusValue`：数值变化小于死区被抑制，**状态码变化（Good → Uncertain/Bad）不受死区抑制，必须立即上报**
  - Boolean / String 等非数值点位跳过 filter，行为与现状一致，启动时记一次 debug 日志
  - Percent 死区依赖 EURange，本期不做，只支持 Absolute
- 边界：**仅客户端订阅侧**；服务端采样仍按 `sampling_interval`，不做服务端死区。配置项写在 `config/client.toml` 的订阅段，作用到该连接的所有数值型监控项
- 实现：`MonitoredItemCreateRequestBuilder::filter()` 已可用；但 `ua::DataChangeFilter` 绑定没有字段构造器，需要通过 `DataType::as_mut`（或 sys 层）写 `trigger` / `deadbandType` / `deadbandValue`。这部分受控 unsafe 集中封装在一个函数里，加注释与单测
- 验收：
  - 抖动幅度 0.1、死区 1.0、发布周期 500ms → 10 秒内除首个值外 **0 次**更新
  - 模拟质量置 Bad → 下一次发布立即上报（不被死区吞掉）
  - Boolean / String 点位配置 deadband 不报错、不挂过滤器
  - 单测覆盖 filter 字段值（trigger=StatusValue、deadbandType=Absolute）

### P0-3 统一浏览深度（已完成 2026-12-01）

- 现状：发现用 10 层（`client/browse.rs:34`），TUI 树用 5 层（`comm-tui/src/runtime.rs:59`），深层点位“能订阅、树里看不到”
- 改动：抽 `MAX_BROWSE_DEPTH`（默认 10）到 `comm-opcua::client`，两处共用；TUI 超深节点显示 `…` 提示
- 验收：构造 8 层点位，TUI 可见、可勾选、可订阅

### P0-4 匿名访问分支收口（已完成 2026-12-01）

- 现状：`authorization.rs:465-470`，`session_context` 为空返回 `FULL_ACCESS`；当前 `allowAnonymous=false` 走不到，但属于危险默认
- 改动：返回 0，并补注释说明“匿名会话不应获得任何点位权限”
- 验收：单测直接调用回调，null 上下文返回 0；现有登录测试不回归

### P0-7 注入 applicationUri（已完成 2026-12-02）

- 现状：`ServerBuilder::application_uri()` 写入 `applicationDescription.applicationUri`；`build_server()` 用连接的 `security.application_uri` 注入，`GetEndpoints` / `FindServers` 不再返回 open62541 缺省值
- 绑定层：本地 `crates/open62541` 补丁新增 builder 方法，仅操作 `UA_ServerConfig` 的公开 POD 字段，不引入额外 unsafe 生命周期
- 客户端：`EndpointInfo` 新增 `server_application_uri`，端点发现可直接核对服务端 URI 与证书 SAN
- 迁移：测试证书 SAN 从 `urn:open62541.unconfigured.application` 改为 `urn:dtsp:opcua:server`；`gen-dev-certs.sh` 仍同时包含两个 URI，旧证书需重签
- 验收：`secure_server_limits_none_channel_to_discovery` 断言所有端点返回 `urn:dtsp:opcua:server`；`reconnect` 19 个安全/重连测试全绿

## 4. P0-B：安全默认收紧（约 2–3 天 + 回归）

> 与 P0-A 分开提交，先改测试夹具与示例配置，再收紧默认值，避免回归测试大面积卡住。

### P0-5 None 通道仅限发现（已完成 2026-12-01）

- 现状：`builder.rs` 用 `default_with_security_policies`，open62541 默认策略集含 `SecurityPolicy#None`，配了 Basic256Sha256 也会开 None 端点
- 验证结论：直接改用 `default_with_secure_security_policies`（端点列表不含 None）不可行——open62541 客户端连接前必须先通过 None 通道做 GetEndpoints 并匹配端点，列表无 None 时返回 `BadIdentityTokenRejected`；UaExpert 等标准发现流程同样依赖 None 端点
- 改动：保留 `default_with_security_policies`；安全模式且 `allow_none_sessions=false` 时，在 `ServerAccessControl::apply` 里设置 `UA_ServerConfig.securityPolicyNoneDiscoveryOnly = true`。None 通道只允许 GetEndpoints / FindServers / FindServersOnNetwork，其它请求直接 `BadSecurityPolicyRejected`，无法建立会话
- 配置：`allow_none_sessions`（默认 false）为 true 时恢复旧的“None 通道可建会话”行为，仅供本地调试
- 访问控制：保留 Anonymous 用户令牌策略供端点匹配，`login_callback` 对空凭据直接拒绝；新增 `secure_server_rejects_anonymous_session` 验证匿名安全会话无法建立
- 迁移：
  - `config/server.toml` 注释更新，明确“默认 None 通道只做发现”
  - 新增 `secure_server_limits_none_channel_to_discovery`：断言端点列表含 None（供发现）与 Basic256Sha256，匿名 None 连接读点位返回 `BadSecurityPolicyRejected`
- 验收：
  - 安全模式下 None 通道只能 GetEndpoints，建立会话/读点位被拒
  - 加密连接、订阅、重连回归通过

### P0-6 安全模式必须配用户（已完成 2026-12-01）

- 现状：`authorization.rs` 在 `security.users` 为空时不安装访问控制，open62541 默认允许匿名全权限；与 None 端点叠加等于“配了证书但没配认证”
- 改动：`build_server` 启动前调用 `SecuritySettings::validate_server_security()`；`security_policy != None` 且无用户时启动失败，报配置错误
- 不改 `SecuritySettings::from_config`：客户端安全配置允许只带证书/凭据、不带 `users`
- 迁移（评审补充）：
  - 单测新增 `secure_server_requires_users`，覆盖“安全 + 无用户失败 / 有用户通过 / 明文无用户通过”
  - `apps/opcua-server/tests/reconnect.rs` 的 `crl_revoked_client_is_rejected` 原来没有 users，已补 operator 用户与客户端凭据
  - 新增 `secure_server_without_users_refuses_to_start`：无用户安全配置启动即失败，进程非 0 退出
  - 仓库内示例配置只有 `config/server.toml` 的安全段，已带 users，无需改数据，只改注释
- 验收：空用户 + 安全策略启动失败且错误信息明确；带 users 的示例启动通过；现有安全测试全绿

## 5. P1：Methods 命令下发（已完成）

### 5.1 契约（先冻结再写代码）

- 配置：`[[methods]]`，字段 `id`、`display_name`、`parent`（对象路径）、`role`（可调用角色）、`input_args` / `output_args`
- 参数类型（当前实现）：`Boolean`、`Int32`、`UInt32`、`Int64`、`Double`、`String`、一维 `Double[]`/`Int32[]` 及配置内自定义结构体（`type = "structure"` + `struct_type`）；多维数组仍不支持
- 执行模型：
  - `MethodCallback` 在 open62541 服务线程同步执行，**回调内禁止 await、禁止持有 tokio 锁、禁止长阻塞**
  - v1 只允许 < 50ms 的短动作（如置位、复位计数）；长任务改为“投递到核心任务 + 状态点位回传”，不在回调里等结果
  - 服务端回调超过 100ms 记 warning（含方法名与耗时）
- 超时与幂等：
  - 客户端 `call_timeout` 默认 5s，超时返回业务错误，不自动重试
  - 配置 `idempotent` 标记；非幂等方法在 TUI 调用时二次确认（`c` 后 `y`），协议层不做强制
- 错误码映射：参数缺失 `BadArgumentsMissing`、类型不符 `BadTypeMismatch`、越界 `BadOutOfRange`、无权限 `BadUserAccessDenied`、内部错误 `BadInternalError`
- 审计：新增 `[MethodAudit] ts=… user=… role=… session=… method=… args=… result=accepted|rejected error=…`

### 5.2 实现

- 服务端：`Server::add_method_node` 注册；回调内参数校验 → 调用 `PointStore` 写入或内置动作；复用点位 ACL
- 客户端：`client/call.rs` 封装 `AsyncClient::call_method`，参数编解码、超时、错误码转业务错误
- TUI：Method 节点按 NodeClass 标记为 `Method`；`c` 调用选中方法，参数按 `InputArguments` 顺序逗号分隔，结果进 Events；`m` 已被 mDNS 占用，不复用

### 5.3 验收

- 单测：参数个数/类型错误返回预期状态码；TUI 参数解析与二次确认
- 集成：客户端调用成功；viewer 角色调用被拒；审计行落盘
- TUI：Method 节点可见，`c` 读取签名、参数输入、`y` 确认，结果进 Events
- 回归：现有读写/订阅不受影响

## 6. P2：Events 报警（已完成）

> 实施状态（2026-12-01）：配置模型/校验、服务端 EventNotifier 与阈值监控、客户端 EventSession、事件端到端测试已完成；TUI 事件面板、1024 条队列、未读/丢弃提示与 Logs 页签已完成。TUI 会话内真实事件回调已验证，事件入队与面板渲染有回归测试；severity 下限过滤与客户端重连后的事件订阅恢复均覆盖集成测试。协议层事件订阅已由 `apps/opcua-server/tests/events.rs` 验证。

- 服务端：
  - 设备对象设置 `EventNotifier`，注册 `BaseEventType`（或自定义子类型）
  - 模拟/阈值模块触发 `Server::create_event`（如 Speed 超限 → severity 500）
- 客户端：
  - `client/events.rs`：EventFilter 选择 `EventId / EventType / Severity / Time / Message / SourceName`；severity 下限在客户端回调内过滤（`EventOptions.min_severity`，配置项 `connections.opcua.events.min_severity`）
  - 重连后重建事件订阅
- TUI：
  - Events 面板改为真正的 UA 事件流；本地运行日志保留为第二个 tab
  - **队列策略**：有界队列 1024，满时丢最旧、`dropped` 计数并在状态栏提示；渲染侧按帧合并，避免高频事件刷爆
- 风险缓冲：EventFilter 的 SimpleAttributeOperand 路径匹配在绑定层比普通订阅更容易踩坑，预留 1–2 天调试；先做最小可用字段集，再扩
- 验收：
  - 触发事件 → asyncua 收到且字段齐全
  - severity 过滤生效
  - 断线重连后事件订阅恢复
  - 事件风暴（1000 条/秒）下 TUI 不卡死，dropped 计数可见

## 6.1 自定义 View（已完成 2026-12-03）

- 目标：在标准 `Views` 文件夹下暴露业务对象/点位的子集，供 UaExpert 或 TUI 按 View 浏览。
- 配置：`points.toml` 的 `[[views]]`，字段为 `id` / `browse_name`（可选）/ `display_name` / `description`（可选）/ `nodes`；`nodes` 填对象或点位配置 ID，不支持 Method。
- 地址空间：View 节点挂到 `i=87`（ViewsFolder），通过 `Organizes` 引用目标节点；对象原层级不变。
- 校验：View ID 与对象/点位/方法共用命名空间，不能重名；引用目标必须存在且同一 View 内不能重复；`display_name` 必填。
- 客户端：`opcua-client-tui --root views` 从 Views 文件夹起浏览，`--root s=DataAccess` 直接以 View 为根；UaExpert 看 `Address Space -> Root -> Views`。
- 边界：open62541 服务端不支持 Browse 请求的 `viewId` 过滤，带 viewId 会返回 `BadViewIdUnknown`，因此只能把 View 节点本身当浏览根；不要把它和 UaExpert 的 `Data Access View` 面板混淆，后者是客户端订阅面板。
- 验收：`apps/opcua-server/tests/views.rs` 验证 View 出现在 Views 文件夹、只暴露配置引用、原 Objects 层级不受影响；`comm-points` 单测覆盖不存在引用、重复引用与 ID 冲突。

## 6.2 客户端 Workspace 与 Watch View（已完成，2026-12-07）

目标是把 Client TUI 从单连接调试器推进成通用客户端：同一进程连接多个 Server，每个 Server 独立 Session、Subscription 和重连；监听集合有 `All points` / 命名 Watch View / `Empty` 三种状态；浏览方式分为 Objects / Views / Watch。

已完成：

- `workspace.rs` 为每个启用连接启动独立 `App` 任务，通过 `SnapshotUi` 把状态快照回主循环；主循环只渲染当前标签，顶部 Server 标签行支持 `[` / `]` 切换，后台连接继续更新。
- 默认读取 `client.toml` 的全部启用 Client 连接，`--connection` 只启动指定一个；`--root` 对所有标签生效。
- `App` 增加 `browse_mode`，`1` / `2` / `3` 切换 Objects / Views / Watch；`g` 打开 Watch Views 面板。
- `watch_empty` 优先级高于 `subscribe_all` 和命名视图：`X` 清空监听（保留连接、Browse 树和命名视图定义），`A` 恢复 `All points`；空集合重建订阅仍保留通道。
- Watch Views 面板首行是 `All points`，命名视图由会话内 `PointGroup` 承载；每个 Server 标签的状态相互独立。
- 新增 `config/client_project.toml` 项目状态：保存激活标签、每个连接的浏览方式/浏览根、Watch View、点位/启停状态及已发现的服务器列表；启动时恢复，`S` 手动保存，`q` / `Ctrl-C` 退出前自动保存，`--project <path>` 可切换项目文件。项目文件只引用 `client.toml` 的连接 ID，不复制凭据；运行中关闭的连接状态也会保留。
- 运行中按 `N` 从未启动连接列表添加下一个 Server，按 `C` 关闭当前标签并放回待启动列表；`--connection` 只启动一个连接，其余连接自动进入 standby。
- 已保存服务器随项目恢复到发现面板（含来源分组，手动添加的设备不会被 `d` / `m` / `l` 重扫清掉）；项目文件里没有记录时首次会话自动做一次 LAN 探测，有记录则不再自动扫描。
- 多 Server 绘制开销收口：一次发布内的点位更新/事件先合并再画一帧；快照按标签 250ms 节流、通道有界（8 份）、主循环每轮只取最新一份；10,000 点位克隆基线约 0.8ms/次（debug），日志 120 条与事件队列 1024 条均有上限。基线用例 `app_clone_cost_at_ten_thousand_points`（`--ignored` 手动跑）。
- 键位收敛：大写作用于工作区/当前 Server 的监听范围，小写只作用于会话；`Ctrl-C` 一律整体退出（不再只结束当前标签），分组面板不再响应 `d` 扫描；完整分层表见 `docs/TUI-使用与测试.md` 的「快捷键」。

## 6.3 服务端 TUI 监控面板（已完成，2026-12-04；2026-12-21 重构为两页；2026-12-23 重构为三页 F1/F2/F3）

服务端 TUI 以服务端身份和运行状态为主，分三个主页面（`F1`/`F2`/`F3` 切换，默认 F1 首页）；Client TUI 不分页、Watch View 行为保持不变。`App.server_monitor` / `App.server_id` 作为模式开关，`App.server_page` 记录当前页（`Overview` / `Views` / `ViewData`）：

- **F1 Overview（首页，默认）**：顶部连接/运行摘要（实例/端点、连接状态、Sessions、Points、Browse 方式与质量统计，宽屏追加 Uptime、Sim updates、Writes、Rejects 和进程 CPU/RSS，终端高度不足 30 行进入 compact）；`Configuration (read-only)` 只读配置摘要；`Server instances` 主实例和其他启用实例；`Server log` 占满剩余高度、恒聚焦，方向键直接滚动，`Tab` 切 `UA events`，`e`/`Esc` 不退出焦点。首页不放节点树。
- **F2 Views（组服务端 View）**：三列 Nodes / Views / `View details`。左侧完整 Objects 树用 `Space` 把选中对象/点位配置 ID 加入或移出当前草稿 View（对象在 F3 展开子树，Method/Group 不可加入）；中间 View 草稿列表 `n` 新建、`[`/`]` 切换、`x` 删除；右侧显示 ID/Display/Description/保存状态/错误提示和成员列表。`s` 通过 `comm_points::replace_views` 校验并增量写回 `points.toml` 的 `[[views]]`（保留注释、`.bak` 备份、原子替换、写后校验，失败不改文件），写回后提示需重启服务端才会加载为标准 OPC UA View（当前 async-opcua 版本 Views 无自动热重载）；`r` 从磁盘快照重新加载草稿。Server TUI 不使用 Client TUI 的 Watch View 分组。
- **F3 View Data（单 View 数据页）**：只展示当前选中的单个服务端 View；从完整 Objects 节点树按 View 配置 ID 合成子树（对象展开后代、按 NodeId 去重、层级归一化）。`[`/`]` 在已保存 View 间切换，切换前重建订阅范围、成功后更新 applied View，失败回滚；`Live values` 只订阅当前 View 下点位，保留 `r`/`R`/`b`/`w`/`c`/`i`/`/`/`p` 操作。没有配置任何服务端 View 时回退到 `All points (no View)` 全量树与全量订阅。`1/2/3`、`g`、`v`、`X`、`A`、`o`、`Backspace` 在 Server TUI F3 不生效。
- `S` 安全页与 `i` Point page 仍是覆盖层；切页（`set_server_page`）会清空模态/输入态与日志滚动偏移。外部改动 `points.toml` 的 `views` 会同步草稿（草稿有未保存改动时保留草稿并记日志）、重算当前 View 范围并在会话循环中重建订阅。
- Controls：首页单行（`F1-3 switch · ↑↓/jk scroll · Tab log/events · x clear · S security · q quit`），F2/F3 各两行；80 列下仍能完整显示 `Act` 行。
- 已通过 `cargo test -p comm-points -p comm-tui -p opcua-server-tui`（含 `replace_views` 写回、F2/F3 流程与切换、页面渲染、切页与订阅范围用例），并在 120x40 与 80x24 下验证三页均不越界。
## 7. P3：History 趋势（已完成）

- 当前状态：已完成（raw、聚合、readAtTime、readModified、Update/Delete、事件历史与 SQLite 持久化），详见 [`history_趋势.md`](history_趋势.md)
  - 内存环形缓冲 + `UA_HistoryDatabase.readRaw` 已打通；
  - 外部写入、Methods 写入与模拟源更新都会记录；
  - 客户端 raw `HistoryRead` 可按时间范围读回，`numValuesPerNode` 生效；
  - 已支持 continuation point 分页、`[history]` 配置（启用开关、容量、保留时长、采样间隔）、点位级开关、采样间隔与绝对死区、可选 SQLite 持久化（含优雅重启恢复）、批量事务写入、基于 `read_roles` 的 HistoryRead 权限校验，Average/Minimum/Maximum/TimeAverage/Count 聚合读取（含 continuation point，Count 返回 UInt32，AggregateConfiguration 时间加权质量阈值与 TimeAverage 斜率外推）、readAtTime（含 continuation point、useSimpleBounds 与线性插值，返回值设置 Raw/Interpolated 信息位）、readModified、updateData / deleteRawModified（样本变更与修改类型/修改时间/用户名已持久化到 SQLite，旧库自动补列；isDeleteModified=true 只清除修改记录并保留 raw 样本）、readEvent（内部阈值事件、标准 BaseEventType 字段，SourceName=对象 display name、Time=点位源时间戳、ReceiveTime=服务端记录时间，与 live 事件语义对齐；whereClause 的 Severity 比较与 SourceName/Message 等值过滤、分页，事件随 SQLite 持久化）、deleteEvent（按 EventId 删除，EventId 由 ReceiveTime 编码以避免同写多规则碰撞、逐 ID 操作状态、删除随 SQLite 持久化）、事件容量按事件源分区计数（单源风暴不挤占其他源，内存与 SQLite 裁剪一致）、`points.toml` 热重载替换 HistoryStore 并迁移内存数据，以及 DataValue/Historian 信息位（raw、插值、聚合）、聚合分页锚点（retention 淘汰首样本后桶边界不漂移）和并发读写/停服回调验证。
- 原始现状：open62541-rs 没有 `historyDatabase` 高层绑定，`Service_HistoryRead` 在无后端时直接 `BadNotSupported`（以下为原始方案存档）
- 方案 A（推荐）：外部时序存储（SQLite 起步，量大换 Timescale）+ 通过 `open62541-sys` 注册原生 `UA_HistoryDatabase` 回调
- 方案 B：仅客户端本地缓存历史，不实现服务端 History（第三方客户端不可用，不满足“完整”目标）
- 线程约束（评审补充）：
  - 回调运行在 open62541 服务线程，**不能跨 await 持锁**，不能把 tokio 异步查询直接塞进回调
  - 读路径从同步快照/环形缓冲或带 `busy_timeout` 的 SQLite 短查询取数，单次查询设上限（如 1000 条）
  - 写路径通过 `std::sync::mpsc` 投递给采集任务，回调只做内存追加
  - spike 必须测：p99 回调耗时、并发读写下无死锁、服务端停机时回调不悬挂
- spike 产出：最小 `HistoryRead` raw 返回 N 条，评估 sys 层 unsafe 范围与测试成本
- 验收（已完成）：`HistoryRead` raw 返回正确条数与时间范围；聚合读取（Avg）已实现

## 8. P4：交付级观察项

| 项 | 状态 | 说明 | 触发条件 |
| --- | --- | --- | --- |
| TransferSubscriptions | 不提供项目级显式入口（已移除占位） | async-opcua 0.20.1 在 Session 重激活内部调用 TransferSubscriptions/重建订阅；项目层跨新 Session 无法挂载旧订阅回调，移除 `client::transfer_subscriptions`/`TransferResult` 占位避免误判可用；managed 断线恢复仍重建连接/订阅 | 仅当后续有跨会话订阅转移需求且上游提供挂载回调能力时再实现 |
| GDS | 未做 | 证书颁发、信任列表更新 | 对外多客户交付时 |
| ECC 安全策略 | 未做 | 需换 OpenSSL 后端，影响打包 | 客户强制 ECC 时 |
| 运行时 NodeManagement | 迁移前已完成 / 当前未恢复 | 迁移前基于 open62541 实现 `points.toml` 增量热重载（在线增删改对象/点位/Methods/Views 与自定义类型）；迁移到 async-opcua 0.20.1 后当前未恢复完整增量热更新，自动热更新 `[history]` 段、点位历史字段、点位/数据源陈旧阈值与纯 DTSP 映射（可组合），其它变更需重启 Server（T12 已先修正 TUI/文档提示，T19 恢复服务端逐点陈旧降级与阈值热更新） | 点位在线增删改恢复 |

## 9. 里程碑

| 里程碑 | 内容 | 周期 |
| --- | --- | --- |
| M1a | P0-A（P0-1/2/3/4/7）+ 全量回归 | 约 1 周 |
| M1b | P0-B（P0-5/6）+ 夹具迁移 + 回归 | +2–3 天 |
| M1.5 | 契约冻结：`[[methods]]` / 事件阈值配置 / 错误码表评审 | 0.5 天 |
| M2 | P1 Methods + 文档/示例 | +1.5 周 |
| M3 | P2 Events + TUI 事件面板 | +1.5 周 |
| M4 | P3 History spike（立项另定） | 2 人日 |

## 10. 测试与验收策略

- 每项改动：单测 + 集成测试（Python asyncua 双向）+ TUI pty 冒烟
- P0-A 不改默认连通性，任何时点都能跑全量回归
- P0-B 先迁移夹具与示例，再改默认值；回归前先跑 `reconnect` 与安全相关用例
- 回归基线：`cargo test --workspace`、`cargo clippy --workspace --all-targets`、现有 14 个集成测试全绿
- 手工验收：UaExpert 连接（加密 / None 各一次）、浏览、读写、订阅、方法调用、事件订阅
- 文档同步：`docs/成熟度与演进路线.md` 能力表、`docs/安全配置与多实例.md`、`docs/点位配置说明.md`

## 11. 风险与回滚

| 风险 | 影响 | 对策 |
| --- | --- | --- |
| 关闭 None 端点 | 标准客户端无法发现，连接报 BadIdentityTokenRejected | None 通道仅限发现（`securityPolicyNoneDiscoveryOnly`）；`allow_none_sessions` 仅调试 |
| P0-7 证书 URI 不匹配 | 安全测试与旧证书连接失败 | 测试证书 SAN 同步改；文档注明重建证书 |
| P0-2 构造过滤器走 unsafe | 字段写错导致行为异常 | 集中封装 + 字段单测 + 状态跳变用例 |
| SourceTimestamp 改变 TUI 显示 | 详情布局变化 | 缺失时显示 `-`，不阻塞 |
| Methods 引入写路径 | 权限/审计漏洞 | 复用点位 ACL，默认不配置任何 method |
| 方法回调阻塞服务线程 | 整个 Server 卡死 | 只允许短动作，超时告警，长任务走异步+状态点 |
| History 走 sys 层 | unsafe 与维护成本、死锁 | 先 spike，线程约束写入设计，不达标就砍 |
| 事件风暴 | TUI/带宽压力 | severity 下限 + 有界队列 + dropped 计数 |

## 12. 早期待确认问题（已关闭）

1. P0-A / P0-B 已按“先不破坏连通性、再收紧安全默认”的顺序完成。
2. Methods（命令下发）与 Events（报警）均已落地；后续按真实设备接入再排优先级。
3. Methods 仍只支持短动作；“长任务 + 状态点位”尚未建模，等有真实需求再扩展（结构体输入/输出已补齐）。
4. History 已选型 SQLite（`history.db`），未引入外部时序库。
