# OPC UA Lab — Point 点位配置说明

本文说明 `config/points.toml` 中点位（Point）的定义、访问权限、模拟数据，以及点位在 `PointStore` 与 OPC UA 之间的映射。

> 本文针对当前实验阶段：OPC UA 数值变量使用 `Double`；命名空间索引在 Client 示例中暂用 `ns=2`。具体字段结构以仓库中的 `comm-config/src/model.rs`、`comm-config/src/points.rs` 和 `config/points.toml` 为准。

## 1. 点位是什么

Point 是通信层和仿真引擎共享的最小数据单元。每个点位有稳定的 `id`、显示名称、初始值、读写权限，以及可选的模拟更新配置。运行时，`PointStore` 保存点位当前值、质量、时间戳和修订号（`revision`）。

## 2. 配置示例

以下示例展示主要字段及其含义。请对照项目现有 `points.toml` 的对象表头与字段命名调整，不要直接覆盖已能运行的配置。

```toml
# 示例：数组表形式，具体以项目现有配置模型为准
[[objects]]
id = "Process"
browse_name = "Process"
display_name = "工艺过程"

[[points]]
id = "Temperature"
parent = "Process"
browse_name = "Temperature"
display_name = "温度"
initial_value = 25.0
access = "read_write"

[points.simulation]
enabled = true
interval_ms = 1000
step = 0.5
min = 25.0
max = 40.0

# 工艺写入限值，与仿真区间独立。
[points.limits]
min = 25.0
max = 100.0

[[points]]
id = "Pressure"
parent = "Process"
browse_name = "Pressure"
display_name = "压力"
initial_value = 1.2
access = "read_only"

[points.simulation]
enabled = true
interval_ms = 1000
step = 0.01
min = 1.2
max = 2.0

[[points]]
id = "FlowRate"
parent = "Process"
browse_name = "FlowRate"
display_name = "流量"
initial_value = 100.0
access = "read_only"

[points.simulation]
enabled = true
interval_ms = 1000
step = 2.0
min = 100.0
max = 150.0

[[points]]
id = "ValveOpening"
parent = "Process"
browse_name = "ValveOpening"
display_name = "阀门开度"
initial_value = 50.0
access = "read_write"

[points.simulation]
enabled = false
interval_ms = 1000
step = 1.0
min = 0.0
max = 100.0

[points.limits]
min = 0.0
max = 100.0
```

对象支持任意层级（缺失 `parent` 时挂在标准 ObjectsFolder 下）：

```toml
[[objects]]
id = "Line1"
parent = "Process"          # 成为 Process 的子对象
browse_name = "Line1"
display_name = "产线 1"

[[points]]
id = "Line1_Temperature"
parent = "Line1"            # 点位可挂在任意层级对象上
browse_name = "Temperature"
display_name = "产线 1 温度"
initial_value = 24.0
access = "read_only"
```

启动时会校验对象父级：父对象必须已定义，且不允许出现父子环。客户端从 ObjectsFolder 递归发现点位，订阅标签使用层级路径（如 `Process.Line1.Temperature`），避免不同分支的同名点位互相覆盖。

## 3. 字段说明

| 字段                     | 含义                                        | 示例 / 注意事项                      |
| ------------------------ | ------------------------------------------- | ------------------------------------ |
| `id`                     | 点位唯一标识；当前用于 OPC UA String NodeId | `Temperature` → `ns=2;s=Temperature` |
| `parent`                 | 所属对象的 ID                               | `Process`；必须对应已创建的 Object   |
| `browse_name`            | OPC UA BrowseName                           | `Temperature`                        |
| `display_name`           | 用户界面显示名称                            | `温度`                               |
| `initial_value`          | Server 启动时注册到 PointStore 的初始数值   | `25.0`                               |
| `access`                 | 外部客户端写入权限                          | `read_only` 或 `read_write`          |
| `simulation.enabled`     | 是否启用周期模拟更新                        | `true` / `false`                     |
| `simulation.interval_ms` | 模拟更新间隔，单位毫秒                      | `1000`                               |
| `simulation.step`        | 每次模拟更新的增量                          | `0.5`                                |
| `simulation.min`         | 模拟回绕下界                                | `25.0`                               |
| `simulation.max`         | 模拟回绕上界                                | `40.0`                               |
| `limits.min`             | 外部写入下界（仅 `Double`）                 | `25.0`                               |
| `limits.max`             | 外部写入上界（仅 `Double`）                 | `100.0`                              |

### 权限与范围

- `read_only`：Client 可读取和订阅，但不允许写入。拒绝时可能返回 `BadUserAccessDenied`（节点访问级别检查）或 `BadNotWritable`（DataSource / PointStore 校验）。
- `read_write`：Client 可读、订阅和写入；仍需通过类型和数值范围校验。
- 当前 `PointStore::write_external()` 使用注册的 `PointMetadata` 检查 `writable`、`min`、`max`。Server 启动时必须为每个点位调用 `register_metadata()`。
- `limits` 与 `simulation` 独立：`limits` 决定外部写入范围，`simulation.min/max` 只控制模拟回绕。未配置 `limits` 时回退到 `simulation` 的 `min/max`，兼容旧配置。
- `limits` 当前只支持 `Double`；`min > max` 会在启动校验时报错，`min == max` 可作为固定设定值。
- `simulation.enabled = false` 只关闭自动模拟，不会自动禁止外部 Client Write；能否写入仍由 `access` 和元数据决定。

## 4. 当前实验点位

| Point ID       | 初始值 | 访问权限     | 模拟增量 | 模拟范围 | 写入范围 |
| -------------- | -----: | ------------ | -------: | -------- | -------- |
| `Temperature`  |   25.0 | `read_write` |     +0.5 | 25–40    | 25–100   |
| `Pressure`     |    1.2 | `read_only`  |    +0.01 | 1.2–2.0  | -        |
| `FlowRate`     |  100.0 | `read_only`  |     +2.0 | 100–150  | -        |
| `ValveOpening` |   50.0 | `read_write` |     +1.0 | 0–100    | 0–100    |

模拟器达到 `max` 以上时，当前实验逻辑会把数值重置到 `min`；这属于演示用的循环模拟，不是通用物理模型。

## 5. 数据流与运行规则

```text
内部仿真计算
    └── PointStore::update(id, value)
               ├── 更新 value / timestamp / revision
               └── 发布 RuntimeEvent::PointChanged

OPC UA Client Write
    └── PointDataSource::write()
               └── PointStore::write_external(id, value)
                          ├── 检查写入权限
                          ├── 检查 Double / 数值范围
                          └── 调用 update() 并发布变化

OPC UA Client Read
    └── PointDataSource::read()
               └── PointStore::get(id)
```

- `update()` 是内部更新入口；`write_external()` 是外部协议写入入口，两者用途不同。
- 每次成功更新会递增 `revision`；拒绝写入不应修改当前值或修订号。
- OPC UA Subscription 由 Client 建立；通知是否按预期持续触发，还应结合 Server 的 DataSource 采样机制进行运行验证。
- 目前示例 Client 使用固定命名空间索引 `2`；生产实现应根据 `namespace_uri` 查询 `NamespaceArray`，避免假设索引永远不变。

## 6. 运行与验证

在仓库根目录执行：

```bash
cargo fmt --all
cargo test -p comm-core
cargo check -p comm-opcua
```

分别打开两个终端：

```bash
cargo run -p opcua-server
```

```bash
cargo run -p opcua-client
```

外部写入测试建议：

| 写入                   | 预期                                    |
| ---------------------- | --------------------------------------- |
| `Temperature = 35.0`   | 成功，读取返回 35.0（模拟未抢先更新时） |
| `Temperature = 50.0`   | 成功（limits 25–100）                   |
| `Temperature = 110.0`  | 拒绝，`BadOutOfRange`                   |
| `Pressure = 1.5`       | 拒绝，只读                              |
| `ValveOpening = 75.0`  | 成功                                    |
| `ValveOpening = 150.0` | 拒绝，`BadOutOfRange`                   |

为了稳定验证写入后的值，建议先把参与测试的点位设为 `simulation.enabled = false`，重启 Server 后再执行 Client 测试。

## 7. 后续扩展建议

当前实验已支持 `Boolean`、`Int32`、`Int64`、`Double`、`String` 的配置与 UA Variant 转换；`limits` 与 `simulation` 已分离。写入审计已记录用户名/角色/会话/点位/值/结果；未来可增加单位、工程量程、客户端 IP 级来源和更细的权限审计，以及 Namespace URI 的动态解析。

# OPC UA Ratatui TUI（第一版）

依赖已经验证的 `crates/comm-opcua/src/client_api.rs`，不覆盖已有 Server/Client。

1. 解压后将 `opcua-tui/` 文件夹复制到 `opcua-lab/` 根目录。
2. 在根目录 `Cargo.toml` 的 `[workspace] members` 中加入 `"opcua-tui"`（如果 members 为 `"opcua-*"` 通配符则无需添加）。
3. 启动现有 Server：`cargo run -p opcua-server`。
4. 新终端执行 `cargo run -p opcua-tui`。

操作：`↑/↓` 或 `j/k` 选择节点；`Enter`/空格折叠或展开对象节点；`/` 输入过滤条件（大小写不敏感）；`r` 读取；`w` 输入写入值，`Enter` 后按 `y` 确认；`Esc` 取消；`q` 退出。

目前 endpoint 和 namespace URI 位于 `apps/opcua-client-tui/src/main.rs` 的两个常量，默认与实验环境一致。断线后按指数退避重连（1s 起步、倍数 2、上限 30s，见 `reliability::RetryPolicy`），订阅由 `client_api::SubscriptionSession` 管理，每次连接重建并在会话结束时自动清理监控项任务。

注意：尚未在用户的完整 Cargo workspace 中编译和运行验证。首次 `cargo check -p opcua-tui` 如有版本/API 差异，请提供编译错误。

# OPC UA 双 TUI（分包版）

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
# 默认监控第一个启用的 Server（opcua-main / 8840）
cargo run -p opcua-server-tui

# 主面板切到 8841；8840 仍由同一子进程提供，并在汇总行显示状态
cargo run -p opcua-server-tui -- --server opcua-secondary
```

另开终端启动客户端 TUI；`--connection` 选择 `config/client.toml` 中启用的 Client 连接：

```sh
# 默认第一个启用的 Client（opcua-client / 8840）
cargo run -p opcua-client-tui

# 连接 8841
cargo run -p opcua-client-tui -- --connection opcua-client-secondary
```

不要在启动服务端 TUI 前再运行占用 8840/8841 端口的 `opcua-server`。Server TUI 依赖与它位于同一目录的已构建 server 可执行文件。

## 压力与长期运行测试

测试位于 `opcua-server/tests/stress.rs`：自动生成 1,000/10,000 点的临时配置，用临时端口起停真实 server，不影响本地 8840/8841。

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

## 安全配置（实验版）

支持的安全策略：`Basic256Sha256`、`Aes128_Sha256_RsaOaep`、`Aes256_Sha256_RsaPss`；安全模式：`Sign`、`SignAndEncrypt`。仓库默认配置已启用 `Basic256Sha256 / SignAndEncrypt` + 用户名密码。

1. **首次运行前**生成开发用根 CA、CA 签发的服务端/客户端证书与信任目录（仅本地实验，`config/pki` 已被 git 忽略）：

   ```sh
   ./scripts/gen-dev-certs.sh
   ```

2. 服务端与客户端的证书、私钥、信任目录路径在 `config/server.toml`、`config/client.toml` 的 `[connections.opcua.security]` 中配置。服务端用 `trust_list` 校验客户端证书；客户端用 `trust_list` 校验服务端证书。
3. 用户名密码必须与安全策略同时启用（不支持明文通道上的令牌）。如需回到本地无加密模式，把 `security_policy` / `security_mode` 改为 `None` 并删除 `[connections.opcua.security]` 段。
4. `accept_all = true` 会跳过客户端证书校验，仅限实验环境；未配置 `trust_list` 又未显式 `accept_all` 时，服务端启动报错。
5. 吊销：服务端可选配置 `crl_list` 指向 DER CRL 目录。加载 CRL 后，签发者不被任何 CRL 覆盖的证书会按“吊销状态未知”拒绝；CRL 只在 Server 启动时加载，更新后需要重启。用 `openssl ca -gencrl` 生成 PEM 后，转成 DER 放入该目录：

   ```sh
   openssl ca -config <ca.cnf> -gencrl -out crl.pem
   openssl crl -in crl.pem -outform der -out config/pki/crl-server/crl.der
   ```

6. **证书轮换**（保留根 CA，只换服务端叶子证书）：

   ```sh
   ./scripts/rotate-server-cert.sh            # 默认 config/pki
   ./scripts/rotate-server-cert.sh <PKI_DIR>  # 临时目录或测试环境
   ```

   脚本会备份旧 `server.key`/`server.der`（`*.bak.<timestamp>`），用现有 CA 重新签发并校验新证书与私钥匹配。客户端 `trust_list` 不变；服务端每 200ms 检查证书/私钥以及信任/CRL 目录，写入后约 1 秒内自动重建 UA_Server，客户端短暂断线后自动重连。回滚时把备份文件改回原名即可，无需手动重启。该脚本不轮换根 CA；更换根 CA 需重新执行 `gen-dev-certs.sh` 并同步双方信任目录，服务端会自动重载，客户端需重启以重新读取信任目录。

### 角色与节点级授权

服务端可在 `[connections.opcua.security]` 下用 `[[connections.opcua.security.users]]` 配置多用户：

```toml
[[connections.opcua.security.users]]
username = "operator"
password = "operator-secret"
role = "operator"
```

- `role = "admin"` 为内置全权限角色；单用户 `username`/`password` 也按 admin 处理。
- 点位可在 `points.toml` 中配置 `read_roles` / `write_roles`；缺省表示所有已登录用户可读写，`Some([])` 表示除 admin 外都不可操作。
- 角色规则只对已配置 `security.users` 的服务端生效；点位引用了未配置的角色会在启动时报错。
- 客户端发现点位时会过滤掉当前用户不可读的节点，避免订阅因权限失败整体重连。
- 无读权限的点位也不能被直接 Browse，读取 BrowseName/DisplayName 等属性会返回 `BadUserAccessDenied`；`access = "read_only"` 对所有人仍然禁写。

### 写入审计

每次到达点位写入回调的外部写入都会向服务端 stdout 输出一行（Server TUI 的 Events 区会以 `[server]` 前缀显示）：

```text
[WriteAudit] ts=<unix_ms> user=<username|anonymous> role=<role|-> session=<session NodeId|-> point=<point id> value=<value> result=accepted|rejected [error=<status>]
```

- 用户名和角色来自登录会话；未配置用户或匿名访问时为 `anonymous` / `-`。
- `session` 是 OPC UA Session 的 NodeId，可用于关联同一次连接；**open62541 公开 API 不提供客户端 IP，因此审计不记录来源 IP**。
- 被访问控制提前拒绝的写入不会进入 `DataSource::write`，因此不产生审计行；审计覆盖到达写入回调的尝试，包括范围、类型和只读拒绝。
- 审计行与写入计数使用同一口径：`result=accepted|rejected` 与 `server_external_writes` / `server_write_rejects` 对应。

### 会话审计

登录成功、登录被拒和会话关闭都会向服务端 stdout 输出一行（Server TUI 的 Events 区以 `[server]` 前缀显示）：

```text
[SessionAudit] event=login user=<username> role=<role> ts=<unix_ms>
[SessionAudit] event=login-rejected user=<username|-> role=<role|-> ts=<unix_ms> reason=<unknown-user|bad-password|invalid-token>
[SessionAudit] event=logout user=<username> role=<role> ts=<unix_ms> session=<session NodeId>
```

- 成功登录与登出可按 `user` 和 `role` 关联；`logout` 的 `session` 与 `[WriteAudit]` 中的 `session` 是同一个 Session NodeId。
- 登录失败不会建立会话，因此没有 `session` 字段；可据此统计异常登录尝试。
- `close_session` 只在会话正常释放时触发；服务端进程被强制结束或客户端未走正常断开流程时，可能没有对应的 `logout` 行。
- 审计只写 stdout，不写入 OPC UA 地址空间，也不做持久化；需要长期留档时应由外部日志采集接管 stdout。

当前限制：证书校验使用 mbedtls memory store，信任目录应放根 CA（客户端 `config/pki/trust-client`，服务端 `config/pki/trust-server`）。证书轮换提供手动脚本（`scripts/rotate-server-cert.sh`），服务端自动监听 `security.certificate` / `security.private_key` 以及 `trust_list` / `crl_list` 目录，变更后重建 UA_Server 生效。客户端信任目录变更仍需重启客户端。重建时会话与订阅短暂中断，由客户端重连机制恢复。open62541 不提供过滤 Browse 结果的回调，因此父对象 Browse 仍会列出受限节点的 NodeId/BrowseName；可阻止的是直接 Browse、属性读取和 TranslateBrowsePaths 泄露。节点级授权与证书信任列表通过覆盖 open62541 默认访问控制回调/扩展点实现，属于实验性封装。

### 多 Server 实例与配置生效范围

同一个 `opcua-server` 进程会启动所有 `role = "server"` 且 `enabled = true` 的 OPC UA 连接；端点必须不同，启动校验会拒绝重复端点。

```toml
[[connections]]
id = "server-a"
protocol = "opcua"
role = "server"
enabled = true

[connections.opcua]
endpoint = "opc.tcp://127.0.0.1:4840"
application_uri = "urn:dtsp:opcua:server-a"
namespace_uri = "urn:dtsp:opcua:lab"
security_policy = "None"
security_mode = "None"

[[connections]]
id = "server-b"
protocol = "opcua"
role = "server"
enabled = true

[connections.opcua]
endpoint = "opc.tcp://127.0.0.1:4841"
application_uri = "urn:dtsp:opcua:server-b"
namespace_uri = "urn:dtsp:opcua:lab"
security_policy = "None"
security_mode = "None"
```

每个实例有独立的端点、会话数统计和访问控制；所有实例共享同一个 `PointStore`，任一实例的写入对其他实例的读取/订阅立即可见。不同实例可以配置不同的安全策略与用户。

配置生效范围：

- **自动热重载**：`server.toml` 的端点、命名空间、安全策略、证书/信任目录路径、用户/角色与连接增删；服务端证书/私钥文件、`trust_list` / `crl_list` 目录；`points.toml` 的点位定义与模拟参数。文件变化后约 1 秒内重建 UA_Server，期间会话与订阅短暂中断，客户端自动重连。
- **点位热重载限制**：新增/删除点位、修改模拟启停/步长/间隔/边界均生效；已有点位保留当前值。已有点位的 `data_type` 变化会被拒绝并继续使用旧配置，需重启进程。
- **配置拒绝**：`server.toml` 或 `points.toml` 解析/校验失败时保留上一份可用配置，进程继续运行，等待下次文件变化。
- **Server TUI 限制**：监控端连接使用的用户名/密码在启动时读取；在 `server.toml` 中修改用户后，Server TUI 需重启才能用新凭据登录。

```sh
# 运行中直接编辑，无需重启 Server
vim config/server.toml
vim config/points.toml
```

日志：

```text
[ConfigReload] 检测到 server.toml 变更，正在重载服务端配置
[ConfigReload] server.toml 已重载，Server 已重启
[ConfigReload] 拒绝 server.toml 变更: ...；继续使用旧配置
[ConfigReload] 检测到 points.toml 变更，正在重载点位配置
[ConfigReload] 点位配置已重载，Server 已重启
[ConfigReload] 拒绝 points.toml 变更: ...；继续使用旧配置
```

从目前 `opcua-lab` 的实现来看，你已经完成了 OPC UA 通信原型 + 双 TUI 调试工具的基础架构。

但距离真正能够用于 DTSP 工业现场的 OPC UA 通信组件，还有一段距离。

我建议把目标分成两个：

- 工业级 OPC UA 调试工具：类似 UaExpert，重点是连接、浏览、读写、订阅、诊断。
- 工业级 OPC UA 通信引擎：能够长期运行，安全可靠地与 PLC、DCS、SCADA 和其他 OPC UA 系统交换数据。

后者要求明显更高。

## 一、当前成熟度评估

整体成熟度（工程估计）

## 55%–65%

这是基于目前已展示功能的粗略评估，不是 OPC Foundation 认证结果，也不是经过测试的成熟度评分。

| 能力                                      | 当前状态       | 工业要求               |
| ----------------------------------------- | -------------- | ---------------------- |
| OPC UA Server                             | 基础可用       | 长期稳定运行           |
| OPC UA Client                             | 基础可用       | 多连接、自动恢复       |
| Browse / Read / Write                     | 已验证         | 批量操作、错误隔离     |
| Subscription                              | 已验证         | 丢失恢复、队列管理     |
| Boolean / Int32 / Int64 / Double / String | 已实现基础支持 | 完整类型体系           |
| Namespace / NodeId                        | 动态发现       | 动态模型与持久化       |
| 服务器发现                                | 未实现（仅静态 endpoint 直连） | LDS / LDS-ME 注册查询、mDNS 自动发现 |
| 点位注册（配置→节点+PointStore 元数据）  | 启动时一次性注册              | 运行时热注册/热更新、动态 NodeId 管理 |
| 客户端获取（Browse→定位→读写）           | 基础（递归发现+路径订阅）     | 浏览过滤、错误隔离、增量发现/缓存 |
| PointStore                                | 已实现         | 并发、质量、时间戳     |
| Client TUI                                | 基础版本       | 工业调试体验           |
| Server TUI                                | 基础版本       | 真实服务端状态监控     |
| 安全认证                                  | 加密+双向链校验+角色/浏览授权+CRL+证书/信任目录热重载 | 客户端证书信任自动更新 |
| 自动化测试                                | 部分手工验证   | 集成、压力、故障测试   |
| 工业部署                                  | 尚未验证       | 可观测、可恢复、可维护 |

## 二、距离工业版本最关键的 8 项工作

1\. 安全机制

P0 · 必须

已支持 `Basic256Sha256` + `SignAndEncrypt` + 用户名密码登录，客户端与服务端均可用根 CA 做证书链/有效期校验，服务端支持 CRL 吊销检查，并按用户角色控制点位读写与浏览。证书轮换已提供手动脚本，服务端检测到证书/私钥/信任目录/CRL 变化后自动重建 UA_Server；还缺客户端信任目录热更新与完整的 Browse 结果过滤（open62541 上游限制）。

2\. 连接与会话管理

P0 · 必须

当前已有心跳和基础重连，但还需要处理 Session 失效、SecureChannel 更新、Subscription 恢复、网络抖动、多客户端并发，以及 Server 真实会话数量和连接状态统计。**服务器发现机制尚未实现**：客户端目前靠配置文件里的静态 endpoint 直连（如 `opc.tcp://127.0.0.1:8840`），未支持通过 LDS / LDS-ME（默认端口 4840）做 `RegisterServer` / `FindServers` 注册查询，也未支持基于 mDNS 的 `_opcua-tcp._tcp` 本地网络自动发现。下一步如要支持"先发现再连接"，需要补发现服务器注册/查询与端点过滤，再接 `GetEndpoints` 选 Endpoint 后建会话。

3\. 点位模型与数据质量

P0 · 必须

现有 `PointStore` 已有 Value、Quality、Timestamp、Revision，但还需要把 OPC UA 的 `StatusCode`、SourceTimestamp、ServerTimestamp 与内部状态正确映射，处理通信中断后的 Bad/Stale 数据，避免将旧值当成实时值。

**点位注册链路（配置 → 节点 → 值）**：启动时按 `points.toml` 注册，运行中修改文件会重建地址空间并热重载点位定义。仍需完善：
- **更细粒度的热更新**：当前通过重建 UA_Server 生效，订阅会短暂中断；后续可考虑仅增删节点而不重建整个 Server，以及 NodeId 的动态分配与回收管理。
- **配置驱动的模型生成**：由配置更完整地自动生成对象层级、类型（ObjectType/VariableType）、NodeId 策略与命名空间映射，减少手写绑定。
- **注册一致性**：地址空间节点与 PointStore 点位 id 的映射校验，避免节点存在但值缺失（或反之）的错位。

**客户端获取链路（Browse → 定位 → 读写）未完善**：客户端现在从 `ObjectsFolder` 递归发现点位、用层级路径订阅，但工业场景还需要：
- **浏览过滤与错误隔离**：单节点 Browse/读取失败不拖垮整棵树的发现与订阅（open62541 上游限制：父对象 Browse 仍会列出受限节点的 NodeId/BrowseName）。
- **增量发现与缓存**：大量点位下只拉取增量变化、缓存节点树，而不是每次全量递归；订阅前先校验节点可达与权限。
- **定位方式补全**：`TranslateBrowsePathsToNodeIds`（路径解析）目前未作为主路径，需与 Browse + NodeId 直用形成统一入口。

4\. 订阅可靠性

P0 · 必须

需要完善 PublishingInterval、SamplingInterval、QueueSize、KeepAlive、Lifetime、丢包检测、序列号处理及重连后的重新订阅。部分能力由底层 open62541 实现，但上层仍需验证和管理。

5\. 性能与资源控制

P1 · 重要

需要测试 1,000、10,000 甚至更多点位的读写与订阅性能，重点关注 CPU、内存、事件队列、背压、刷新频率和长时间运行稳定性。TUI 刷新不应影响 OPC UA 通信线程。

6\. 配置驱动与动态模型

P1 · 重要

当前 TOML 配置已经有基础。下一步应支持多个 Server、多个连接、分层对象、点位映射、运行时配置校验，以及明确哪些配置可以热更新、哪些必须重启。

7\. 双 TUI 工业化

P1 · 重要

Client TUI 的树节点折叠、搜索、写入确认和数据质量显示已完成；剩余批量读取、订阅管理。Server TUI 需要真实 Session/Channel 统计、运行指标、内部 PointStore 读写、错误日志与状态诊断。

8\. 自动化测试与故障注入

P0 · 必须

建立 Rust 单元测试、Server/Client 集成测试、断线重连、异常值、权限、安全配置、并发写入和长时间运行测试。还需要用独立 OPC UA 客户端验证互操作性，而不是只让自己编写的 Client 与 Server 互测。

## 三、建议的实施顺序

我不建议立即做复杂的 OPC UA Methods、Events、Historical Access 或 PubSub。这些可以根据 DTSP 的实际业务需求决定，不必为了协议覆盖率而全部实现。

阶段 1

通信可靠性

连接状态机、会话恢复、订阅重建、数据质量与时间戳

优先

阶段 2

安全与权限

证书、加密、认证、节点级授权（加密、登录、角色/浏览授权、双向证书链校验、CRL 吊销检查、服务端证书/私钥/信任目录/CRL 热重载已完成；客户端信任目录热更新待做）

优先

阶段 3

工业数据模型

多连接、分层节点、批量读写、配置驱动（多连接、分层节点、批量读写、多 Server 实例已完成）

随后

阶段 4

双 TUI 完善

真实诊断信息、节点树、数据表、操作日志

并行

阶段 5

工程验收

压力、故障注入、互操作性、长期运行

交付前

## 四、针对 DTSP，我认为最重要的架构调整

未来 DTSP 的 Vue、Electron 或其他界面都不应该直接依赖 OPC UA 的底层实现。

建议维持下面的分层：

应用层

Client TUI · Server TUI · DTSP Electron · 自动化测试

通信服务 API

ConnectionManager · NodeService · SubscriptionManager

协议适配层

comm-opcua · 后续 Modbus TCP / MQTT

通信核心

comm-core · PointStore · Quality · RuntimeEvent

这样未来可以把 OPC UA、Modbus TCP、MQTT 接入同一个点位模型，而不用让 DTSP 的业务层分别处理三套通信协议。
