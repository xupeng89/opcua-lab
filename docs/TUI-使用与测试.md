# TUI 使用与测试

> 状态（2026-12-25，async-opcua 0.20.1）：TUI 页面与按键以本文为准；**当前服务端自动热更新 `points.toml` 的 `[history]` 段、点位历史字段（`history`/`sample_interval_ms`/`deadband`）、点位/数据源陈旧阈值（`stale_after_ms`）与纯 DTSP 映射变更（可组合），其它点位/字段/View/Methods/Events/入口配置/证书变更写回后需重启 Server 生效**。T19 已恢复服务端逐点陈旧降级与阈值热更新；T18 已实现 Client TUI 逐点陈旧阈值联动：Browse 读入服务端点位 `StaleAfterMs` 属性，按逐点阈值展示/降级陈旧，未暴露该属性的点位回退客户端全局 `reliability.stale_after_ms`（详见 `docs/时间语义与陈旧判定.md`）；服务端阈值热更新后，已连接 Client TUI 的本地策略在下一次重连/Browse 后刷新，期间服务端下发的质量通知即时生效。T12 已修正 TUI 提示与文档承诺（View/非历史字段/安全页写回提示需重启，历史字段提示约 1 秒自动热更新）；完整增量热更新与服务端证书运行时热轮换仍未实现；T13 已统一安全页/脚本“需重启 Server”提示与信任提升行为（同时写入叶子证书与 CA）。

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

多 Server 模式下，每个 Server 独立连接、发现点位、建立订阅并重连；切换标签不会断开后台连接。Workspace 用每个标签的 `App` 快照渲染当前 Server，后台会话继续更新。绘制开销有四道限制：一次发布内的点位更新和事件先合并再画一帧；每个后台标签每 250ms 最多回传一份快照（连接状态变化时立即回传，保证标签行的状态标记及时）；快照通道有界（8 份），主循环处理按键或重绘期间到达的旧快照直接丢弃，不随运行时长堆积；主循环把排队中的快照一次取完，每个标签只按最新一份重绘。10,000 点位时克隆一份 `App` 约 0.8ms（debug 构建），折合每个标签每秒约 3ms；日志（客户端调试端默认保留 120 条；服务端监控端默认保留 20 条，可在 `active.toml` 的 `[tui].log_lines` 调整）与事件队列（1024 条）同样有上限。基线可用 `cargo test -p opcua-client-tui app_clone_cost -- --ignored --nocapture` 复测。

Client TUI 默认从 `config/client_project.toml` 恢复当前项目，按 `S` 保存，`q` / `Ctrl-C` 退出前也会保存。项目文件保存激活标签、每个连接的浏览方式/浏览根、命名 Watch View 及点位/启停状态、已发现的服务器列表（含 `a` 手动添加的设备）；运行中关闭的 Server 也会保留状态，重新按 `N` 添加时恢复。连接端点、安全、证书和密码仍来自 `client.toml`，不写入项目文件。用 `--project <path>` 可以切换项目文件：

```sh
cargo run -p opcua-client-tui -- --project config/lab-a.toml
```

项目文件不存在时使用默认工作区；解析失败会在顶部状态行显示错误并继续启动，不会覆盖原文件。项目里没有已保存的服务器时，第一个会话建立后自动做一次 LAN 探测（`d` 的那次扫描），结果随项目落盘；已有记录则不再自动扫描，交给 `d` / `m` / `l` 按需刷新，避免每次启动都对局域网发流量。

两个 TUI 都支持 `--root` 指定节点树的浏览根（默认 `objects`）：`views` 从标准 Views 文件夹（`i=87`）起浏览，`i=<n>` 指定任意 ns=0 数字 NodeId，`s=<名称>` 指定本命名空间里的字符串 NodeId（例如某个 View 节点）：

```sh
# 列出 Views 文件夹下的 View 节点
cargo run -p opcua-client-tui -- --root views

# 直接以某个 View 为根
cargo run -p opcua-client-tui -- --root s=DataAccess

# 服务端监控端同样支持；--root 只影响节点树，不影响点位发现与订阅
cargo run -p opcua-server-tui -- --root views
```

注意：当前服务端未实现完整的 Browse `viewId` 过滤语义，所以「选中 View」的做法是把这个 View 节点本身当浏览根，而不是依赖带 view 的 Browse 过滤。服务端 View 由 `points.toml` 的 `[[views]]` 定义，示例见 `docs/点位配置说明.md`；UaExpert 在 `Address Space -> Root -> Views` 下查看。

`1` / `2` / `3` 切换浏览方式：Objects、服务端 Views、客户端 Watch。`v` 是 TUI 的“Watch 视图 / 完整 Browse 树”开关，只在已经应用 Watch 范围（`g` 建视图并 `Enter` 应用）后才有意义；没有 Watch View 时按 `v` 不会产生服务端 View，也不会切换节点树。

注意：启动服务端监控端之前，不要再手动跑一个占用 8840/8841 的 `opcua-server`，否则子进程会因端口被占而启动失败。

## 快捷键

按键分两层，按大小写区分：**大写字母作用于整个工作区或当前 Server 的监听范围，小写字母只作用于当前会话**。正在输入文字时（过滤、写入值、方法参数、设备地址、视图名、点位页字段编辑）所有按键都进入输入框，只有 `Enter` / `Esc` / `Backspace` 例外；`Ctrl-C` 任何时候都退出整个 Workspace（先放弃未完成的输入与待确认操作）。`q` 是唯一的小写全局键。

工作区级（所有 Server 标签共用，输入状态下不生效）：

| 按键 | 作用 |
| --- | --- |
| `[` / `]` | 切换 Server 标签 |
| `N` | 从 standby 添加下一个配置连接 |
| `C` | 关闭当前 Server 标签并放回 standby |
| `S` | 保存当前项目 |
| `q` / `Ctrl-C` | 退出全部 Server 会话，退出前自动保存当前项目 |

当前 Server 的监听范围（大写，不跨标签）：

| 按键 | 作用 |
| --- | --- |
| `X` | 清空监听集合，保留命名 Watch View 定义 |
| `A` | 恢复 `All points` |

会话内：

| 区域 | 按键与作用 |
| --- | --- |
| 页面切换（Server） | `F1` Overview 首页（连接摘要 + 只读配置 + 实例 + 大幅日志，默认页）；`F2` Views 组服务端 View（节点树勾选 + View 草稿列表 + View details，`s` 写回 `points.toml`，重启 Server 后生效）；`F3` View Data 单 View 数据页（当前 View 的节点树 / Live values / Point details，`[`/`]` 切换 View）。下面「节点树 / 读写 / 监听范围 / 服务器发现」各键只在 Server TUI 的 F3 生效（F2 另有组 View 键）；首页方向键直接滚动日志，`e`/`Esc` 不退出焦点；F2/F3 `e` 不作用，完整日志按 `F1` 回首页看。Client TUI 不分页，Watch View 行为不变 |
| 节点树 | `↑↓` / `j k` 选中；`Home/End`、`PgUp/PgDn` 跳转；`Enter` 或空格折叠/展开对象节点（`▾` 展开、`▸` 折叠），勾选 Watch View 时空格把当前节点或整棵子树加入/移出该视图，`Esc` 结束勾选；`/` 输入过滤条件（`Enter` 应用、`Esc` 清除）；`o` 把选中的对象/View 设为浏览根，`Backspace` 回到上一个根（标题里的 `Nodes · <根名>` 显示当前根）；`1` / `2` / `3` 切换 Objects / Views / Watch；`v` 在 Watch 视图与完整 Browse 树之间切换 |
| 点位页 | 选中任意节点按 `i` 打开全屏 Point page：按 `Runtime` / `Config` / `Labels` / `Authorization` / `Simulation` / `Limits` / `History` / `Modbus` / `Structure` 分区展示；`↑↓` / `jk` / `PgUp` / `PgDn` / `Home` / `End` 滚动，`Esc` 或 `i` 关闭，`q` 退出。Server TUI 启动时加载 `--points` 指向的原始 `points.toml`（不展开结构体），带 `*` 的字段按 `Enter` 进入编辑：`Enter` 保存、`Esc` 取消；可编辑 `display_name`、`description`、`point_kind`、`io_type`、`engineering_unit` / `engineering_unit_id`、`access`、`read_roles` / `write_roles`、`simulation.*`（double 点位未配置 `[points.simulation]` 时，编辑任一模拟字段会按默认值 `enabled=true / interval_ms=1000 / mode=increment / step=1 / min=0 / max=100` 创建该段；非 double 点位不可创建）、`limits`（仅 Double/Int32/Int64）、`history` / `sample_interval_ms` / `deadband`。写回用 `toml_edit` 就地改表（保留注释与其他点位），校验通过后备份 `points.toml.bak` 并原子替换，页脚提示写盘结果；校验失败保留输入并在页脚显示原因。**仅历史字段（`history`/`sample_interval_ms`/`deadband`）写回后提示约 1 秒自动热更新；其它字段（`display_name`、`access`、`simulation`、`limits` 等）写回提示需重启 Server 生效**，服务端日志出现非历史变更提示时按需重启。点位的新增/删除不在 TUI 提供入口（工程操作，直接编辑 `points.toml` 并重启服务端生效）。Client TUI 不加载点位配置，页面只读（仅运行时与 UA 元数据；元数据 `Stale after` 行展示服务端暴露的 `StaleAfterMs` 阈值（未暴露时显示 `-`））。角色名必须在服务端 `security.users` 中已配置。 |
| 读写 | `r` 读取选中点位；`R` 一次批量读取当前视图里的全部点位（对象/方法自动跳过，日志给 good/bad 汇总）；`p` 循环发布间隔（100/250/500/1000/2000/5000ms，按当前订阅范围重建订阅后生效，顶部 `Pub` 显示新值）；`b` 打开批量读取面板（空格勾选、`a` 全选、`n` 清空、`Enter` 读取勾选点位，`b`/`Esc` 关闭）；`w` 输入写入值，`Enter` 后按 `y` 确认提交，其他键取消（结构点位先弹出字段面板：首行 `* whole value (JSON)` 整值写入，之后各字段行预填当前值，按字段写走客户端读-改-写）；`c` 调用选中的方法，输入参数后 `Enter`，再按 `y` 下发，其他键取消 |
| 订阅管理（Client） | `s` 打开订阅管理面板：`/` 按点位路径过滤，`f` 只看失败项，`↑↓`/`j k`/`PgUp`/`PgDn`/`Home`/`End` 选择监控项；`Space` 暂停/恢复选中监控项（基于 `SetMonitoringMode`），`d`/`x` 移除选中监控项（基于 `DeleteMonitoredItems`）；不可用动作显示禁用原因且不产生命令；`Esc` 或 `s` 关闭 |
| 监听范围 | `g` 打开 Watch Views 面板；面板内 `↑↓` 选择、空格切换 All points 或某个视图、`Enter` 应用（只重建订阅范围，不重连）、`n` 新建视图并输入名称、`x` 删除选中的视图、`Esc` 或 `g` 关闭面板 |
| 服务器发现 | `d` 局域网探测、`m` mDNS 浏览、`l` LDS 查询、`a` 手动添加 `host[:port]`；节点树里按 `Tab`（已有设备时）进入设备列表，`↑↓` 选择、`Enter` 连接选中的服务器（只换端点，安全配置不变）、`Esc` 或 `Tab` 回到节点树 |
| 证书页（Client） | `K` 打开/关闭当前 Server 标签的证书页：`g` 生成客户端证书（有本地 CA 时 CA 签发）、`e` 导出 CSR、`a` 用本地 CA 代签 CSR、`i` 导入证书/私钥（校验密钥匹配、Application URI 与有效期）、`[` / `]` 切换多证书组、`s` 读取并展示服务端证书（校验 endpoint SAN，显示到期日与当前信任状态）、`u` 信任刚读取的服务端证书 / `t` 按路径信任 CA、`r` 刷新；生成/导入/信任/代签都需 `y` 二次确认，路径写入 `client.toml`，已有证书先备份 |
| 底部面板 | `e` 聚焦/离开事件区；聚焦时 `Tab` 或 `t` 在 UA 事件与本地日志间切换；事件页签 `↑↓` 选事件；日志页签 `↑↓` / `PgUp/PgDn` / `Home/End` 滚动保留的历史日志（回到最新后恢复自动跟随），标题显示 `起-止/总数`；`x` 清空当前页签（日志或事件队列）；`Esc` 离开。Server TUI 的 F1 首页日志即主体、恒聚焦，无需 `e`，`e`/`Esc` 不退出焦点；F2/F3 没有日志面板，只有 Controls 上方一行 `Last:` 最近日志，完整日志回 F1 看 |

`1` / `2` / `3` 切换浏览方式：Objects、服务端 Views、客户端 Watch。`v` 是 TUI 的“Watch 视图 / 完整 Browse 树”开关，只在已经应用 Watch 范围（`g` 建视图并 `Enter` 应用）后才有意义；没有 Watch View 时按 `v` 不会产生服务端 View，也不会切换节点树。

节点列表与实时值表只渲染选中项附近的一屏（右表跟随选中行滚动），10k 点位下每帧成本与屏幕高度相关，而不是与点位总数相关；过滤生效时标题显示 `匹配数/总数`，并临时忽略折叠以显示全部匹配节点。折叠状态在重连后清空，避免节点下标变化后错位。空闲重绘周期为 500ms，键盘和数据更新仍即时刷新。Client TUI 的连接区汇总监控客户端可观测指标：点位数、有值数、Good/Uncertain/Bad 分布、陈旧值、最近更新时间和重连次数。Server TUI 的同类指标在三页顶部的连接/运行摘要；服务端暴露诊断节点时，宽屏额外显示运行秒数、业务点位数、仿真更新次数、外部写入成功/拒绝次数与进程 CPU/RSS。

## 服务端监控界面

Server TUI 分三个主页面，`F1` / `F2` / `F3` 切换（默认停在 F1 首页）；Client TUI 不分页，保持单页监控布局，Watch View 仍只存在于 Client TUI。安全页 `S` 与全屏 Point page `i` 仍是覆盖层（Point page 在 F3 打开），在页面上方弹出。

### F1 Overview（首页，默认）

只放连接信息与日志，不放节点树：

- 顶部 `Server · Overview [F1]`：实例/端点、连接状态、会话数、点位数、质量统计始终可见；Uptime/Sim updates/Writes/Rejects 与进程 CPU/RSS 仅在高度足够（≥30 行）的宽屏显示。
- `Configuration (read-only)`：启动快照摘要——profile、监控连接 ID、server 配置文件路径、`points.toml` 路径、数据源（simulation/static）、安全策略/模式、用户认证、证书路径；当前 async-opcua 0.20.1 不支持内嵌 LDS Server，仓库配置均关闭 `lds_server`；若配置开启会在启动前被预检拒绝，因此不追加 `LDS` 行（独立 LDS 由 `opcua-lds` 提供，见 `docs/服务端操作说明.md` 5.1）。运行期不可编辑，改配置走文件修改 + 重启 Server；小屏（<30 行）裁剪到 4 行，完整内容仍在配置文件里。证书到期日等动态信息在 `S` 安全页查看。
- `Server instances`：仅当本进程还拉起了其他启用的 Server 时出现；首行是 `--server` 选中的主实例，下面每行汇总其他启用 Server，由独立后台监控连接更新；`Cli` 扣除了监控连接自身。单实例时顶部摘要已展示实例名、状态和 Sessions，实例面板隐藏，把高度留给日志。
- `LDS services`（仅配置文件启用内置 LDS 时才会进入绘制路径；async-opcua 0.20.1 不支持内嵌 LDS，开启 `lds_server.enabled = true` 会在启动前被预检拒绝，仓库配置下不显示）：标准发现改由独立进程 `opcua-lds` 提供，Client TUI 按 `l` 查询。
- `Server log` 占满剩余高度（首页主体）：默认展示子进程日志与 `[server]` 前缀行，**恒聚焦**——`↑↓` / `jk` / `PgUp/PgDn` / `Home/End` 直接滚动历史，`Tab` 切到 `UA events`，`x` 清空当前页签，滚回最新后恢复自动跟随。首页 `e` / `Esc` 不退出焦点（切页用 F1/F2/F3）。日志默认保留最近 20 条（`config/active.toml` 的 `[tui].log_lines` 可调，最小 1）。
- Controls 单行：`F1-3 switch · ↑↓/jk scroll · Tab log/events · x clear · S security · q quit`。

### F2 Views（组服务端 View）

用于把地址空间里的对象/点位配置成标准 OPC UA Server View，写回 `points.toml` 的 `[[views]]`：

- 顶部 `Server · Views [F2]`：与首页同样的连接/运行摘要（compact 规则一致）。
- 主区域三列：
  - `Nodes · Objects`：完整 Objects 节点树（不是当前 View 子树）；对象/点位前的 `[x]` / `[ ]` 表示是否已加入当前草稿 View，`Space` 加入/移出选中节点（对象按对象配置 ID 写入，F3 会展开其子树；Method/Group 不可加入）。
  - `Views`：View 草稿列表，标题显示 `已保存/未保存 *`；`n` 新建（输入 View 名称，≤64 字符、不可与节点或已有 View 重名），`[` / `]` 切换当前草稿 View，`x` 从草稿删除当前 View。
  - `View details`：当前草稿 View 的 ID、Display、Description、保存状态、最近错误/成功提示与成员 ID 列表。
- `s` 校验并把整份 View 草稿写回 `--points` 对应的 `points.toml`（按 View ID 增量更新/追加/删除 `[[views]]`，保留其他配置与注释，写前校验、生成 `points.toml.bak`、原子替换、写后再次校验，失败不改文件并保留草稿）；写盘后需**重启 Server**，View 才会出现在 `Root -> Views -> <View>`（当前 Views 变更无自动热重载）；写回成功会提示“请重启服务端使 View 生效”，并自动把 F3 当前 View 切到刚保存的 View。
- `r` 从磁盘快照重新加载 View 草稿并丢弃未保存修改；`/` 过滤节点树，`Enter` 折叠对象。Server TUI 不使用 Client TUI 的 `g` Watch View / `1/2/3` 浏览方式；Watch View 仍仅在 Client TUI 保留。
- 底部只有一行 `Last: <最近一条日志>`（超宽截断并补 `…`）；Controls 两行（`Nav ↑↓/jk · Enter fold · / filter · Space add/remove node · [ ] switch View · F1 overview · F3 data` / `Act n new · x delete · s save points.toml · r reload · q quit`）。

### F3 View Data（单 View 数据页）

只展示当前选中的单个服务端 View 的节点树与实时数据，并在本页切换 View：

- 顶部 `Server · View Data [F3]`；左列标题显示 `Nodes · View '<display_name>'`。没有配置任何服务端 View 时退回 `Nodes · All points (no View)`（保持旧行为可用）。
- 节点树由完整 Objects 树按当前 View 的 `nodes` 配置 ID 合成：对象目标展开为它的子树（包含子对象、点位、方法），点位目标只显示该点位；并做去重与层级归一化。
- `Live values` 只订阅当前 View 范围内的点位（服务端 TUI 的订阅范围不再走 Watch View 分组）；切换 View 时先按新 View 重建订阅，成功后才更新 applied View，失败回滚到上次成功的 View 并记日志。
- `[` / `]` 在已保存的服务端 View 之间循环切换（本页内即可切 View）；节点树导航、`Enter` 折叠、`/` 过滤、`r` 读、`R` 读可见、`b` 批量读、`w` 写、`c` 调方法、`i` 打开 Point page、`p` 切发布间隔均保留；`1/2/3`、`g`、`v`、`X`、`A`、`o`、`Backspace` 在 Server TUI 的 F3 不生效。
- `Point details` 是选中节点的紧凑摘要（含 `StaleAfter` 生效阈值，标明 `server` 或 `client` 来源；末尾提示 `[i] Point page`），`i` 打开全屏 Point page 编辑 `points.toml` 字段；写盘后当前仅历史相关字段可能自动生效，其余字段需**重启 Server** 后反映到 UA 节点；外部改动的 `points.toml` 会在 TUI 重绘周期内刷新到页面快照，但不代表服务端已应用。
- 底部只有一行 `Last: <最近一条日志>`（有未读/丢弃 UA 事件时变黄并尾注 `Events: N unread · M dropped (F1)`）；Controls 两行（`Nav ↑↓/jk · Enter fold · [ ] View · / filter · F1/F2/F3 pages` / `Act r read · R visible · b batch · w write · c call · i point · q quit`）。

### 覆盖层与预检

- 启动前安全预检：证书/私钥/信任目录/用户配置有致命问题时停在预检页，`c` 可先建本地根 CA 并分发到信任目录，`i` 初始化（生成证书/用 CA 签发并写回当前 profile 的实例文件 `server_8840.toml` / `server_8841.toml`，留 `.bak`）、`Enter` 仍要继续、`q` 退出。运行中按 `S` 打开安全页：显示当前证书摘要（CN、签发者、到期日、指纹、SAN）、证书路径、信任目录（信任证书数量与最近到期日）、rejected 目录与被拒证书列表；`a` 输入待签发的 CSR 路径，按 `y` 用本地 CA 签发为 `<csr>.der`；`i` 输入外部 CA 已签发的证书/私钥路径，校验后回填并写回当前 profile 的实例文件；`↑↓` 选择、`t` 选择信任方式、`R` 轮换叶子证书、`y` 二次确认（信任/轮换/导入）、`n` 取消、`r` 刷新、`c` 写回 `rejected_dir` 默认路径、`Esc`/`S` 关闭。信任操作不会删除 rejected 原文件；轮换会先备份旧证书/私钥，有 `pki/ca` 时用现有 CA 签发，否则自签名。**两者写入后当前均需重启 Server 生效**，重启/轮换期间客户端会短暂断线并需重新验证信任。
- 80x24 已验证三页均不越界；120x40 已验证首页配置摘要/实例表/大幅日志、F2 组 View 三列与 F3 View Data 的 Nodes/Live values/Point details 完整显示；Point page 在 100x34 与小窗口（40x8）均不越界。

## 压力与长期运行测试

测试位于 `apps/opcua-server/tests/stress.rs`：自动生成 1,000/10,000 点的临时配置，用临时端口起停真实 server，不影响本地 8840/8841；静态点位显式放宽 `stale_after_ms` 为 7 天。

```sh
# 默认：1,000 点完整链路（启动、发现、批量读写、订阅初始值），并检查宽松耗时上限
cargo test -p opcua-server --test stress -- --nocapture

# 手动：10,000 点，只打印各阶段耗时
cargo test -p opcua-server --test stress stress_10000_points -- --ignored --nocapture --test-threads=1

# 手动：长时间运行，每秒批量读全部点并写一个点、回读校验值；默认 60s、1000 点
STRESS_SOAK_SECS=3600 cargo test -p opcua-server --test stress soak_read_write -- --ignored --nocapture --test-threads=1
```

参考基线（2026-12-25 本机 async-opcua debug 构建，仅供数量级对比）：1,000 点启动约 1.76s、发现约 1.05s、批量读写约 6–8ms、创建订阅约 12ms、初始值约 0.61s，测试总耗时约 3.5–4.3s；10,000 点发现约 39.9s、批量读约 76ms、写约 100ms、创建订阅约 143ms、初始值约 2.59s，测试总耗时 45.37s。已通过 30s Soak 冒烟（1000 点，30 轮读写，30.58s）与正式 1h Soak（1000 点，3603.36s、3540 轮、0 错误；CPU 平均 6.58%/峰值 13.93%，RSS 20 分钟后均值 29,572 KB 无持续增长；证据 `docs/T17-迁移后1小时Soak基线/`，报告 `docs/T17-迁移后1小时Soak基线.md`）。

24 小时混合 Soak 已恢复在 `apps/opcua-server/tests/soak_24h.rs`（`soak_24h_mixed`，`#[ignore]`），支持 `SOAK24_*` 环境变量与网络冻结、配置热更新、Server 重启三类故障注入；Windows 运行与证据归档见 `docs/T6.2-Windows-24小时Soak运行计划.md` 及 `scripts/run_soak_24h.ps1`。**24h 正式测试不在 macOS 本机执行**；本机可用 `SOAK24_SECS=55 SOAK24_FAULT_INTERVAL_SECS=15 SOAK24_NETWORK_FAULT_SECS=5 SOAK24_READ_INTERVAL_SECS=1 SOAK24_WRITE_INTERVAL_SECS=2 cargo test -p opcua-server --test soak_24h soak_24h_mixed -- --ignored --nocapture --test-threads=1` 做短时冒烟（已通过，三类故障各 1 次，测试 62.22s）。

## 故障注入测试

`apps/opcua-server/tests/fault.rs` 默认随 `cargo test` 执行：

```sh
cargo test -p opcua-server --test fault -- --nocapture
```

覆盖：服务端晚于客户端启动（持续重试而非放弃）、运行中崩溃后自动重连并重建订阅、端口可连但不完成 OPC UA 握手时的超时与退避、半开连接（TCP 仍连着但不再转发）靠心跳发现并在解冻后恢复、两个客户端并发写共享点位与共享 `PointStore` 的一致性、约 6s 长时断线期间退避递增且重启后恢复订阅。整套用例约 70s。

连接层另有 `apps/opcua-server/tests/reconnect.rs`（重连状态机）与 `crates/comm-opcua/tests/server_diagnostics.rs`（诊断节点指标与会话计数，覆盖无客户端 0 → 单客户端 1 → 双客户端 2 → 断开回落 1 → 全部断开 0）两个独立测试目标。

## LDS 发现端到端测试

`crates/comm-opcua/tests/lds_discovery.rs` 默认随 `cargo test` 执行。使用 `comm_opcua::DiscoveryServer`（即 `opcua-lds` 的协议实现）作为真实 LDS，覆盖：

```sh
cargo test -p comm-opcua --test lds_discovery -- --nocapture
```

覆盖：FindServers 返回 LDS 自身；RegisterServer 注册→FindServers 查到→FindServersOnNetwork 查到→is_online=false 注销后消失；空 serverUri 被拒绝（BadServerUriInvalid）；真实 `start_server_instance` 启用 `discovery.lds` 后向独立 LDS 注册，停服后注销。自检 example：`cargo run -p comm-opcua --example lds_check -- opc.tcp://127.0.0.1:4840`。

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

服务端在 `urn:dtsp:opcua:lab` 命名空间下创建 `ServerDiagnostics` 对象（NodeId `server_diagnostics`），其下发布诊断变量：`server_session_count`（当前活跃会话总数，**包含读取端自身**；由 `ServerBuilder::diagnostics_enabled(true)` 启用并读取 async-opcua `ServerDiagnosticsSummary.CurrentSessionCount`，Server TUI 展示时再扣除本端监控连接）、`server_uptime_seconds`、`server_point_count`（业务点位数）、`server_simulation_updates`、`server_external_writes`、`server_write_rejects`、`server_method_calls`（成功执行的方法回调数）、`server_method_rejects`（被拒绝的方法回调数）、`server_event_triggers`（成功触发的事件数），按读取时的实时值返回（点位数随点位注册同步更新）。该对象子树不参与业务点位发现和订阅，需按固定 NodeId 读取。

Server TUI 三页顶部都是连接/运行摘要（F1 标题 `Server · Overview [F1]`，F2 标题 `Server · Views [F2]`，F3 标题 `Server · View Data [F3]`）：第一行显示实例 ID 与 endpoint，第二行是连接状态、`Sessions`、`Points` 与当前 Browse 方式，第三行是 Good/Uncertain/Bad/Stale 与最近更新时间。宽屏再追加 Uptime、Sim updates、Writes、Rejects 以及进程 CPU/RSS；终端高度不足 30 行时进入 compact，只保留前三行。`Sessions` 已扣除本 TUI 自身的监控连接，表示**其他客户端数量**；连接状态绿色表示存在外部客户端，仅有自身监控连接时为黄色。

`Server instances` 在 F1 首页：仅多实例时出现，第一行是 `--server` 选中的实例，下面每行汇总其他启用的 Server，由独立的后台监控连接更新状态；`Cli` 同样扣除了该监控连接自身。单实例时与顶部摘要重复，不显示该面板。F3 View Data 右列整列是 `Point details`（实例表已移到首页或隐藏），显示当前选中节点的类型、质量、时间戳和元数据；按 `i` 打开全屏 Point page，详情见后文「重要边界」与快捷键表的点位页一行。F2 右列是 `View details`（当前 View 草稿字段与成员列表）。

`Server log` 接入子进程 stdout/stderr（前缀 `[server]`）并过滤周期性的 `[Source:*] ... revision=` 数据源更新行（频率由点位 `interval_ms` 决定），写入、错误和安全相关日志保留。日志缓冲默认保留最近 20 条（`config/active.toml` 的 `[tui].log_lines`，默认 20；超出丢弃最旧一条，0 按 1 处理）。F1 首页日志占满主体、恒聚焦：长日志按面板显示宽度预折行（中文按 2 列宽），从最新一条向上填满面板，最新日志不会被挤出可视区，`↑↓`/`PgUp/PgDn`/`Home/End` 按日志条目滚动历史，滚到最新后恢复自动跟随，`x` 清空当前页签，`Tab` 在 `Server log` 与 `UA events` 之间切换，`e`/`Esc` 不退出焦点。F2/F3 不画日志面板，只在 Controls 上方显示一行 `Last: <最近一条日志>`；有未读/丢弃 UA 事件时该行变黄并尾注 `Events: N unread · M dropped (F1)`，完整日志按 `F1` 回首页看。会话列表尚未接入事件区。

关闭窗口、`Ctrl-C`、`kill`（SIGTERM）都会走正常退出流程，向服务端发送 `CloseSession`；`kill -9` 无法拦截，服务端会保留该会话直到超时。

Server TUI 的 Point page（`i`）是监控界面里唯一会写本地文件的功能：它直接改启动参数 `--points`（缺省由 `active.toml` / profile 解析出的 `points.toml`），不经过 OPC UA 写服务，而是走 `comm_points::update_point_field` 的就地 TOML 写回（写前校验、`.bak` 备份、原子替换、写后重新解析并校验，失败回滚并保留编辑输入）。TUI 只做字段级编辑；点位增删属于工程操作，直接编辑 `points.toml` 并重启服务端完成（`comm_points::add_double_point` / `delete_point` 保留为库函数供测试/脚本使用，不挂在按键上）。因此 `i` 页面上的 `access` / `read_roles` / `write_roles` / `simulation` / `limits` 等修改**需重启 Server 后才会反映到 UA 节点**，页面顶部不会立即变；历史字段（`history`/`sample_interval_ms`/`deadband`）写回提示“历史配置约 1 秒内自动热更新”，其它字段提示“请重启服务端使该变更生效”，并以 Server log 的 `[History]` 行为准。
