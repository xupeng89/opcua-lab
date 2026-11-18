# OPC UA Lab

基于 Rust + [open62541](https://github.com/open62541/open62541) 绑定的 OPC UA 实验工程：一个可多实例运行的 Server、一个 Client，以及两个 Ratatui 终端调试端。用于验证 DTSP 项目在 OPC UA 协议侧的点位模型、安全通道与连接可靠性。

这是一个**实验工程**，不是工业级通信组件。能力边界、已实现项与剩余差距见 [docs/成熟度与演进路线.md](docs/成熟度与演进路线.md)。

## 技术栈

- Rust 2024 edition，Cargo workspace 多 crate
- `open62541` 0.12（`mbedtls` 特性）提供协议栈
- 配置全部走 TOML（`config/server.toml`、`client.toml`、`points.toml`）
- 界面为 Ratatui 终端

## 仓库结构

```
crates/
  comm-config/   配置模型、加载与校验
  comm-core/     与协议无关的核心：点位、事件、存储、身份
  comm-opcua/    OPC UA 适配：server 与 client 两端、节点映射、可靠性、安全
  comm-tui/      终端界面公共实现
  comm-mqtt/     MQTT 方向（尚未纳入 workspace）
apps/
  opcua-client-tui/   客户端调试端
  opcua-server-tui/   服务端监控端
opcua-server/   服务端入口
opcua-client/   客户端入口
config/         server / client / points 配置，证书在 config/pki（不入库）
scripts/        开发证书、证书轮换、互操作脚本
docs/           设计、操作与演进文档
```

分层原则：`comm-opcua` 不依赖仿真业务模块，只通过 `comm-core` 的点位接口交互；协议层只接收自己的配置段，不接收应用级配置。

## 已实现能力（摘要）

- **Server**：多实例共享 `PointStore`、安全通道与角色授权、诊断节点、写入/会话审计、点位配置热重载；
- **Client**：连接状态机 + 心跳判活 + 指数退避、递归 Browse、类型化读写、批处理、订阅重建；
- **数据质量**：`FreshnessPolicy`（`reliability.stale_after_ms`）把陈旧值降为 `Uncertain`，断线置 `Bad` 并清空值，三条断线路径统一处理；
- **端点发现**：`GetEndpoints` 封装 + 按安全策略/模式筛选排序，`connect_with_discovery` 发现失败即报错（不回退直连）；
- **标准 mDNS 发现（B 路线）**：引 `mdns-sd`，Server 启动时按 `discovery.mdns.enabled` 把自身注册成 `_opcua-tcp._tcp.local.`（实例名 `<application>-<端口>@<网卡>` + `xxx.local.` + 本机地址（IPv4 优先，双栈同时宣告）+ 端口），注册不依赖 open62541 的 mDNS 开关（TXT 带 Part 12 约定的 `path=/` 与 `application`），UaExpert 等标准客户端也能看到；Client TUI 按 `m` 浏览同一服务类型 → 解析出 `host:port`（IPv6 自动补方括号）→ 逐台 `GetEndpoints`，结果并入同一份分组设备列表（`mDNS · <实例名>` 标注）。浏览结果分 `first_match`（第一条匹配耗时）与 `window`（配置窗口），摘要形如 `first 12ms / window 3.0s`；`d` 与 `m` 可并行跑，面板按实际在跑的任务显示状态行。多播在容器/防火墙里可能被拦，失败只打日志、不阻断 Server 启动；自检：`cargo run -p comm-opcua --example mdns_check`；
- **局域网探测发现**：`discovery.scan` 配网段后，`client/scan.rs` 并发探端口（默认 4840/4841）+ 对命中主机 `GetEndpoints`，Client TUI 按 `d` 触发并显示 `Discovery: ... → N server(s)`；不需要对方广播，因此能发现任意厂商 Server（标准 LDS 仍受 open62541 0.12 绑定限制，见 `docs/成熟度与演进路线.md`）；
- **发现结果直接切换 + 分组**：客户端 TUI 里按 `d` 才扫描（示例配置 `cidr = "127.0.0.1/32"` 本机演示、`ports = [4840, 4841, 8840, 8841]`、超时 200ms），扫描中/有设备时才出现独立 Discovery 面板；设备按**安全策略（设备类型）**分组，组标题带台数，多设备时窗口滚动且选中项居中。`↑/↓` 选、`Enter` 断开当前会话并按该端点重连（只收起面板，设备列表保留，再按 `Tab` 可重新打开）、`Esc`/`Tab` 回到节点树、`d` 重扫、`a` 会话内手动添加 `host:port`（固定落 `Manual` 组，重扫不覆盖，不写回配置；TUI 文案统一英文）。切换只改端点 URL，安全设置仍取 `security` 段——若目标服务器只公布 `None` 策略，需要先把 `security_policy/security_mode` 改成 `None`；
- **订阅可观测性**：`SubscriptionSnapshot`（监控项数、通知数、Bad 通知数、最后通知时间），TUI 单行展示；
- **会话内点位分组**：连上后默认订阅全部点位；按 `g` 创建手工分组（输入组名 → 节点树 `Space` 把当前节点/整棵子树勾进组 → 再按 `g` 回到面板 `Enter` 应用）。面板首行 `All points` 与分组互斥，多个启用分组取并集；应用时只重建订阅范围（不重连），节点树自动切到按组视图（`[组名]` 顶层 + 组内点位），`v` 可在分组视图/完整 Browse 树之间切换；指标行显示 `Scope ...`，取消订阅的点位值会被清掉。分组不写回配置，重启 TUI 即消失；
- **点位元数据**：`description` / `point_kind`（telemetry/setpoint/status/command）/ `engineering_unit` 写进地址空间——open62541 0.12 的封装不能直接写 `Description` 属性，因此统一用标准 `HasProperty` 子节点承载（`Description`、`PointKind`、`EngineeringUnits`，NodeId 约定 `<点位id>.__meta.<属性名>`），UaExpert 可见；客户端 `read_point_metadata()` 按 `HasProperty` 浏览发现并读值，TUI `Details` 面板展示 `Kind` / `Unit` / `Description` / `Namespace`（`ns` 索引来自运行时按 URI 解析，配置里不存）；
- **类型体系**：标量 5 种 + `DoubleArray`/`Int32Array`（ValueRank=1）+ `Struct`（配置语法糖，加载期展开为 Object + 子点位，只能按字段读写）。

## 设计约定

- 点表是唯一事实来源：加点只改 `points.toml`，代码里不写死 NodeId；
- NodeId 的稳定身份是 **namespace URI + 标识符**，`ns` 索引只是运行时下标，必须运行时解析；
- 链路断开、权限不足、值越界要分开上报，不能都退化成一句“读不到”；
- 活性判定用独立心跳，不能拿“有没有新数据”当在线判据；
- 值的“旧”与“断”是两件事：陈旧是 `Uncertain`（最后有效值仍可用），断线是 `Bad`（值不可信）；
- 数组与结构体是配置概念：数组落到 ValueRank=1 的变量节点；结构体在加载期展开为 Object + 子点位，下游各层不再区分结构体。

## 文档

用法、配置、安全、架构与演进说明都在 [docs/](docs/README.md)。
