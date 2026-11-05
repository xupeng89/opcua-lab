# TUI 使用与测试

## OPC UA Ratatui TUI（第一版）

依赖已经验证的 `crates/comm-opcua/src/client_api.rs`，不覆盖已有 Server/Client。

1. 解压后将 `opcua-tui/` 文件夹复制到 `opcua-lab/` 根目录。
2. 在根目录 `Cargo.toml` 的 `[workspace] members` 中加入 `"opcua-tui"`（如果 members 为 `"opcua-*"` 通配符则无需添加）。
3. 启动现有 Server：`cargo run -p opcua-server`。
4. 新终端执行 `cargo run -p opcua-tui`。

操作：`↑/↓` 或 `j/k` 选择节点；`Enter`/空格折叠或展开对象节点；`/` 输入过滤条件（大小写不敏感）；`r` 读取；`w` 输入写入值，`Enter` 后按 `y` 确认；`Esc` 取消；`q` 退出。

目前 endpoint 和 namespace URI 位于 `apps/opcua-client-tui/src/main.rs` 的两个常量，默认与实验环境一致。断线后按指数退避重连（1s 起步、倍数 2、上限 30s，见 `reliability::RetryPolicy`），订阅由 `client_api::SubscriptionSession` 管理，每次连接重建并在会话结束时自动清理监控项任务。

注意：尚未在用户的完整 Cargo workspace 中编译和运行验证。首次 `cargo check -p opcua-tui` 如有版本/API 差异，请提供编译错误。

## OPC UA 双 TUI（分包版）

这是在已有 `opcua-lab` Rust Workspace 基础上添加的**源码补丁**，不是独立完整项目。不会覆盖原 `opcua-server`、`opcua-client`、`comm-opcua`。

## 文件结构

- `crates/comm-tui/src/state.rs`：状态模型和日志缓冲
- `crates/comm-tui/src/tree.rs`：BrowseNode 转树形条目
- `crates/comm-tui/src/view.rs`：Ratatui 界面、实时表格、节点详情、事件区
- `crates/comm-tui/src/input.rs`：键盘、输入模式、读写命令
- `crates/comm-tui/src/runtime.rs`：OPC UA 连接、订阅、心跳、重连、读写
- `crates/comm-tui/src/terminal.rs`：终端生命周期及清理
- `apps/opcua-client-tui/src/main.rs`：客户端入口
- `apps/opcua-server-tui/src/main.rs`：服务端启动及本地 OPC UA 监控入口

## 安装

将 `crates/comm-tui` 和两个 `apps/opcua-*-tui` 目录复制到 `opcua-lab` 同名位置。在根 `Cargo.toml` 的 `[workspace] members` 添加：

```toml
"crates/comm-tui",
"apps/opcua-client-tui",
"apps/opcua-server-tui",
```

要求已有 `crates/comm-opcua/src/client_api.rs` 及 `lib.rs` 中的 `pub mod client_api;`。

## 构建

```sh
cargo fmt --all
cargo build -p opcua-server -p opcua-client-tui -p opcua-server-tui
```

## 运行

服务端 TUI（会启动 `target/debug/opcua-server` 子进程，退出时停止该子进程）。子进程会启动**全部启用的 Server**（默认 `opcua-main` 8840 与 `opcua-secondary` 8841），`--server` 只决定标题栏主面板监控哪一个：

```sh
## 默认监控第一个启用的 Server（opcua-main / 8840）
cargo run -p opcua-server-tui

## 主面板切到 8841；8840 仍由同一子进程提供，并在汇总行显示状态
cargo run -p opcua-server-tui -- --server opcua-secondary
```

另开终端启动客户端 TUI；`--connection` 选择 `config/client.toml` 中启用的 Client 连接：

```sh
## 默认第一个启用的 Client（opcua-client / 8840）
cargo run -p opcua-client-tui

## 连接 8841
cargo run -p opcua-client-tui -- --connection opcua-client-secondary
```

不要在启动服务端 TUI 前再运行占用 8840/8841 端口的 `opcua-server`。Server TUI 依赖与它位于同一目录的已构建 server 可执行文件。

## 压力与长期运行测试

测试位于 `opcua-server/tests/stress.rs`：自动生成 1,000/10,000 点的临时配置，用临时端口起停真实 server，不影响本地 8840/8841。

```sh
## 默认：1,000 点完整链路（启动、发现、批量读写、订阅），并检查宽松耗时上限
cargo test -p opcua-server --test stress -- --nocapture

## 手动：10,000 点，只打印各阶段耗时
cargo test -p opcua-server --test stress stress_10000 -- --ignored --nocapture

## 手动：长时间运行，每秒批量读全部点并写一个点回读，默认 60s
STRESS_SOAK_SECS=3600 cargo test -p opcua-server --test stress soak -- --ignored --nocapture
```

参考基线（本机 debug 构建，仅供数量级对比）：1,000 点启动约 1.3s、发现约 0.15s、批量读写各 < 10ms、订阅初始值约 0.5s；10,000 点发现约 1.2s、批量读约 19ms、写约 32ms、订阅约 0.4s。

## 故障注入测试

`opcua-server/tests/fault.rs` 默认随 `cargo test` 执行：

```sh
cargo test -p opcua-server --test fault -- --nocapture
```

覆盖：服务端晚于客户端启动（持续重试而非放弃）、运行中崩溃后自动重连并重建订阅、端口可连但不完成 OPC UA 握手时的超时与退避、半开连接（TCP 仍连着但不再转发）靠心跳发现并在解冻后恢复、两个客户端并发写共享点位与共享 PointStore 的一致性、约 6s 长时断线期间退避递增且重启后恢复订阅。整套用例约 70s。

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

## 快捷键

`↑↓` / `j k` 选中节点；`Enter` 或空格折叠/展开选中的对象节点（`▾` 展开、`▸` 折叠）；`Home/End`、`PgUp/PgDn` 跳转；`/` 输入过滤条件（`Enter` 应用、`Esc` 清除）；`r` 读取；`w` 输入写入值，`Enter` 后按 `y` 确认提交，其他键取消；`Esc` 取消输入；`q` 或 `Ctrl-C` 退出。

节点列表与实时值表只渲染选中项附近的一屏（右表跟随选中行滚动），10k 点位下每帧成本与屏幕高度相关，而不是与点位总数相关；过滤生效时标题显示 `匹配数/总数`，并临时忽略折叠以显示全部匹配节点。折叠状态在重连后清空，避免节点下标变化后错位。空闲重绘周期为 500ms，键盘和数据更新仍即时刷新。连接区倒数第二行汇总监控客户端可观测指标：点位数、有值数、Good/Uncertain/Bad 分布、陈旧值、最近更新时间和重连次数。最后一行（Server TUI 且服务端暴露诊断节点时）显示服务端内部指标：运行秒数、业务点位数、仿真更新次数、外部写入成功/拒绝次数。

## 重要边界

服务端 TUI 通过**本地 OPC UA 监控客户端**访问 Server，读写均走正常 OPC UA 路径和权限校验；并不是直接调用服务端 PointStore。Server TUI 顶部 Connected 表示**监控连接正常**。服务端在 `urn:dtsp:opcua:lab` 命名空间下创建 `ServerDiagnostics` 对象（NodeId `server_diagnostics`），其下发布诊断变量：`server_session_count`（当前会话数）、`server_uptime_seconds`、`server_point_count`（业务点位数）、`server_simulation_updates`、`server_external_writes`、`server_write_rejects`，每秒刷新（点位数仅启动时写入）。该对象子树不参与业务点位发现和订阅，需按固定 NodeId 读取。标题栏显示的 `Sessions: N (other clients)` 已扣除本 TUI 自身的连接，表示**其他客户端数量**。Server TUI 的连接行绿色表示**存在外部客户端**；仅有自身监控连接时为黄色，客户端连上后变绿、断开后变黄（会话数另有约 3s 轮询周期）。Client TUI 的绿色只表示自身连接成功；`Connected (discovering)` 阶段传输层已连通，但点位发现/订阅尚未完成。

`Connections` 区第一行是 `--server` 选中的实例；下面每行汇总其他启用的 Server，由独立的后台监控连接更新状态。每个汇总行的会话数同样扣除了该监控连接自身。Server TUI 会把子进程 stdout/stderr 接入 Events 区（前缀 `[server]`），并过滤每秒一次的 `[Simulation]` 更新行；写入、错误和安全相关日志保留。会话列表仍未接入事件区。

关闭窗口、`Ctrl-C`、`kill`（SIGTERM）都会走正常退出流程，向服务端发送 `CloseSession`；`kill -9` 无法拦截，服务端会保留该会话直到超时（客户端默认请求 20 分钟）。
