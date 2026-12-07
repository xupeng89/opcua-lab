# TUI 使用与测试

仓库内置两个 Ratatui 终端调试端，都是本 workspace 的正式成员，不需要额外的复制或安装步骤。服务端启动、配置档、UaExpert 连接与故障排查见 [服务端操作说明](./服务端操作说明.md)。

| 程序 | 包名 | 作用 |
| --- | --- | --- |
| 客户端调试端 | `opcua-client-tui` | 以客户端身份浏览、读写、订阅，适合手工验证点位与权限 |
| 服务端监控端 | `opcua-server-tui` | 拉起 `opcua-server` 子进程并作为普通 OPC UA 客户端监控其状态 |

## 代码结构

公共实现在 `crates/comm-tui`：

- `state.rs`：状态模型和日志缓冲
- `tree.rs`：`BrowseNode` 转树形条目
- `view.rs`：界面、实时表格、节点详情、事件区
- `input.rs`：键盘、输入模式、读写命令
- `runtime.rs`：OPC UA 连接、订阅、心跳、重连、读写
- `terminal.rs`：终端生命周期及清理

入口：

- `apps/opcua-client-tui/src/main.rs`：客户端入口
- `apps/opcua-server-tui/src/main.rs`：服务端启动及本地监控入口

## 构建

服务端监控端会启动与它同目录的 `opcua-server` 可执行文件，因此要先构建服务端：

```sh
cargo build -p opcua-server -p opcua-client-tui -p opcua-server-tui
```

## 运行

服务端监控端会启动 `target/debug/opcua-server` 子进程（退出时停止该子进程）。子进程会启动**全部启用的 Server**（默认 `opcua-main` 8840 与 `opcua-secondary` 8841），`--server` 只决定标题栏主面板监控哪一个：

```sh
# 默认监控第一个启用的 Server（opcua-main / 8840）
cargo run -p opcua-server-tui

# 主面板切到 8841；8840 仍由同一子进程提供，并在汇总行显示状态
cargo run -p opcua-server-tui -- --server opcua-secondary

# --source 透传给 opcua-server 子进程：simulation（默认）自动递增；static 保持初始值只随写入变化
cargo run -p opcua-server-tui -- --source static
```

另开终端启动客户端调试端；默认同时启动 `config/client.toml` 中所有启用的 Client 连接，`--connection` 只筛一个连接：

```sh
# 同时连接 8840 和 8841，顶部 [ / ] 切换 Server
cargo run -p opcua-client-tui

# 只调试指定连接；其他配置连接进入 standby，运行中按 N 加入
cargo run -p opcua-client-tui -- --connection opcua-client-main
cargo run -p opcua-client-tui -- --connection opcua-client-secondary
```

多 Server 模式下，每个 Server 独立连接、发现点位、建立订阅并重连；切换标签不会断开后台连接。Workspace 用每个标签的 `App` 快照渲染当前 Server，后台会话继续更新。

Client TUI 默认从 `config/client_project.toml` 恢复当前项目，按 `S` 保存，`q` / `Ctrl-C` 退出前也会保存。项目文件保存激活标签、每个连接的浏览方式/浏览根、命名 Watch View 及点位/启停状态、已发现的服务器列表（含 `a` 手动添加的设备）；运行中关闭的 Server 也会保留状态，重新按 `N` 添加时恢复。连接端点、安全、证书和密码仍来自 `client.toml`，不写入项目文件。用 `--project <path>` 可以切换项目文件：

```sh
cargo run -p opcua-client-tui -- --project config/lab-a.toml
```

项目文件不存在时使用默认工作区；解析失败会在顶部状态行显示错误并继续启动，不会覆盖原文件。

两个 TUI 都支持 `--root` 指定节点树的浏览根（默认 `objects`）：`views` 从标准 Views 文件夹（`i=87`）起浏览，`i=<n>` 指定任意 ns=0 数字 NodeId，`s=<名称>` 指定本命名空间里的字符串 NodeId（例如某个 View 节点）：

```sh
# 列出 Views 文件夹下的 View 节点
cargo run -p opcua-client-tui -- --root views

# 直接以某个 View 为根
cargo run -p opcua-client-tui -- --root s=DataAccess

# 服务端监控端同样支持；--root 只影响节点树，不影响点位发现与订阅
cargo run -p opcua-server-tui -- --root views
```

注意：open62541 服务端不支持 Browse 请求里的 `viewId` 过滤（带 viewId 一律返回 `BadViewIdUnknown`），所以「选中 View」的做法是把这个 View 节点本身当浏览根，而不是发带 view 的 Browse 请求。服务端 View 由 `points.toml` 的 `[[views]]` 定义，示例见 `docs/点位配置说明.md`；UaExpert 在 `Address Space -> Root -> Views` 下查看。

`1` / `2` / `3` 切换浏览方式：Objects、服务端 Views、客户端 Watch。`v` 是 TUI 的“Watch 视图 / 完整 Browse 树”开关，只在已经应用 Watch 范围（`g` 建视图并 `Enter` 应用）后才有意义；没有 Watch View 时按 `v` 不会产生服务端 View，也不会切换节点树。

注意：启动服务端监控端之前，不要再手动跑一个占用 8840/8841 的 `opcua-server`，否则子进程会因端口被占而启动失败。

## 快捷键

`↑↓` / `j k` 选中节点；`Enter` 或空格折叠/展开选中的对象节点（`▾` 展开、`▸` 折叠）；`Home/End`、`PgUp/PgDn` 跳转；`/` 输入过滤条件（`Enter` 应用、`Esc` 清除）；`r` 读取；`w` 输入写入值，`Enter` 后按 `y` 确认提交，其他键取消；`o` 把选中的对象/View 设为浏览根，`Backspace` 回到上一个根（标题里的 `Nodes · <根名>` 显示当前根）；`1` / `2` / `3` 切换 Objects / Views / Watch；`g` 打开 Watch Views 面板；`X` 清空当前 Server 的监听集合（保留命名 Watch View 定义），`A` 恢复 All points；`S` 保存当前项目；`N` 从 standby 添加下一个配置连接，`C` 关闭当前 Server 标签并放回 standby；`[` / `]` 切换 Server 标签；`Esc` 取消输入；`q` 或 `Ctrl-C` 退出全部 Server 会话，退出前自动保存当前项目。

节点列表与实时值表只渲染选中项附近的一屏（右表跟随选中行滚动），10k 点位下每帧成本与屏幕高度相关，而不是与点位总数相关；过滤生效时标题显示 `匹配数/总数`，并临时忽略折叠以显示全部匹配节点。折叠状态在重连后清空，避免节点下标变化后错位。空闲重绘周期为 500ms，键盘和数据更新仍即时刷新。Client TUI 的连接区汇总监控客户端可观测指标：点位数、有值数、Good/Uncertain/Bad 分布、陈旧值、最近更新时间和重连次数。Server TUI 的同类指标在 `Server overview`；服务端暴露诊断节点时，宽屏额外显示运行秒数、业务点位数、仿真更新次数、外部写入成功/拒绝次数与进程 CPU/RSS。

## 服务端监控界面

Server TUI 复用 Client TUI 的节点树、Live values、Discover、Watch View 与输入处理，只在 `App.server_monitor` 为真时切换布局：

- 顶部 `Server overview` 替代客户端的三行连接摘要；实例/端点、会话数、点位数、质量统计始终可见，Uptime/Sim updates/Writes/Rejects 与进程 CPU/RSS 仅在高度足够的宽屏显示。
- 主区域仍是三列：Nodes、Live values、右侧上半 `Server instances` + 下半 `Point details`；实例表只列 `--server` 主实例和本进程拉起的其他启用 Server。
- 底部 `Server log` 默认展示子进程日志与 `[server]` 前缀行；按 `e` 聚焦、`Tab` 切到 `UA events`。日志面板行数随终端高度伸缩，不再是固定 6 行。
- Controls 在服务端固定为两行，窄屏也能看到 `e log`、`Tab disc`、`X clear`、`A all` 等动作。
- 80x24 已验证不越界；120x40 已验证实例表、日志和 Point details 完整显示。

## 压力与长期运行测试

测试位于 `apps/opcua-server/tests/stress.rs`：自动生成 1,000/10,000 点的临时配置，用临时端口起停真实 server，不影响本地 8840/8841。

```sh
# 默认：1,000 点完整链路（启动、发现、批量读写、订阅），并检查宽松耗时上限
cargo test -p opcua-server --test stress -- --nocapture

# 手动：10,000 点，只打印各阶段耗时
cargo test -p opcua-server --test stress stress_10000 -- --ignored --nocapture

# 手动：长时间运行，每秒批量读全部点并写一个点回读，默认 60s
STRESS_SOAK_SECS=3600 cargo test -p opcua-server --test stress soak -- --ignored --nocapture
```

参考基线（本机 debug 构建，仅供数量级对比）：1,000 点启动约 1.3s、发现约 0.15s、批量读写各 < 10ms、订阅初始值约 0.5s；10,000 点发现约 1.2s、批量读约 19ms、写约 32ms、订阅约 0.4s。

## 故障注入测试

`apps/opcua-server/tests/fault.rs` 默认随 `cargo test` 执行：

```sh
cargo test -p opcua-server --test fault -- --nocapture
```

覆盖：服务端晚于客户端启动（持续重试而非放弃）、运行中崩溃后自动重连并重建订阅、端口可连但不完成 OPC UA 握手时的超时与退避、半开连接（TCP 仍连着但不再转发）靠心跳发现并在解冻后恢复、两个客户端并发写共享点位与共享 `PointStore` 的一致性、约 6s 长时断线期间退避递增且重启后恢复订阅。整套用例约 70s。

连接层另有 `apps/opcua-server/tests/reconnect.rs`（重连状态机）与 `apps/opcua-server/tests/metrics.rs`（诊断节点指标）两个独立测试目标。

## LDS 发现端到端测试

`apps/opcua-server/tests/lds.rs` 默认随 `cargo test` 执行。注册目标用测试 harness 里的 `MiniLds`（`open62541-sys` 裸 API 起的真实 DiscoveryServer）——协议规定只有 DiscoveryServer 接受 RegisterServer：

```sh
cargo test -p opcua-server --test lds -- --nocapture
```

覆盖：FindServers 返回 LDS 自身、RegisterServer 注册→FindServers 查到→is_online=false 注销后消失、普通 Server 拒绝注册（BadServiceUnsupported 降级）、FindServersOnNetwork 在无多播 LDS 上按不支持降级、Server 侧周期注册句柄启动即注册/Drop 即注销。自检 example：`cargo run -p comm-opcua --example lds_check -- opc.tcp://127.0.0.1:4840`。

## Watch View 订阅端到端测试

`apps/opcua-server/tests/grouping.rs` 默认随 `cargo test` 执行，与 TUI 走同一条链路（`App` Watch 状态 → `points_for_subscription` → 真实 `SubscriptionSession` 重建）：

```sh
cargo test -p opcua-server --test grouping -- --nocapture
```

覆盖：应用 Watch View 后只有视图内点位收到通知（组外模拟点位持续变化也不推送）、视图内缺失点位给出清单且其余点位订阅成功、重建失败时旧订阅继续交付并回滚范围选择、清空监听后空订阅仍保持通道且没有点位更新。另有 `tests/source.rs` 验证 `--source static` 数据源注入（点位保持初始值、只随写入变化）。

## 互操作性测试

`scripts/interop_asyncua.py` 使用独立实现的纯 Python OPC UA 栈（asyncua）双向验证：

- asyncua 客户端 → 我们的 Server：浏览、读取、写入、订阅。
- 我们的 Client → asyncua Server：分层点位发现、读写、订阅。

asyncua 装在临时虚拟环境，不作为仓库依赖：

```sh
python3 -m venv /tmp/opcua-lab-asyncua
/tmp/opcua-lab-asyncua/bin/pip install asyncua
ASYNCUA_PYTHON=/tmp/opcua-lab-asyncua/bin/python \
  cargo test -p opcua-server --test interop -- --ignored --nocapture --test-threads=1
```

两个互操作测试标记为 `#[ignore]`，未安装 asyncua 时默认 `cargo test` 不会失败。

## 重要边界

服务端 TUI 通过**本地 OPC UA 监控客户端**访问 Server，读写均走正常 OPC UA 路径和权限校验；不是直接调用服务端 `PointStore`。Server TUI 顶部 Connected 表示**监控连接正常**。

服务端在 `urn:dtsp:opcua:lab` 命名空间下创建 `ServerDiagnostics` 对象（NodeId `server_diagnostics`），其下发布诊断变量：`server_session_count`（当前会话数）、`server_uptime_seconds`、`server_point_count`（业务点位数）、`server_simulation_updates`、`server_external_writes`、`server_write_rejects`，每秒刷新（点位数仅启动时写入）。该对象子树不参与业务点位发现和订阅，需按固定 NodeId 读取。

Server TUI 顶部是 `Server overview`：第一行显示实例 ID 与 endpoint，第二行是连接状态、`Sessions`、`Points` 与当前 Browse 方式，第三行是 Good/Uncertain/Bad/Stale 与最近更新时间。宽屏再追加 Uptime、Sim updates、Writes、Rejects 以及进程 CPU/RSS；终端高度不足 30 行时进入 compact，只保留前三行。`Sessions` 已扣除本 TUI 自身的监控连接，表示**其他客户端数量**；连接状态绿色表示存在外部客户端，仅有自身监控连接时为黄色。

右侧 `Server instances` 第一行是 `--server` 选中的实例，下面每行汇总其他启用的 Server，由独立的后台监控连接更新状态；`Cli` 同样扣除了该监控连接自身。`Point details` 在实例表下方，显示当前选中节点的类型、质量、时间戳和元数据。

底部默认显示 `Server log`：接入子进程 stdout/stderr（前缀 `[server]`）并过滤周期性的 `[Source:*] ... revision=` 数据源更新行（频率由点位 `interval_ms` 决定），写入、错误和安全相关日志保留。按 `e` 聚焦当前页签，`Tab` 在 `Server log` 与 `UA events` 之间切换；有未读 UA 事件时面板上方出现提示，切到 `UA events` 后标题显示未读计数。会话列表尚未接入事件区。

关闭窗口、`Ctrl-C`、`kill`（SIGTERM）都会走正常退出流程，向服务端发送 `CloseSession`；`kill -9` 无法拦截，服务端会保留该会话直到超时。
