# OPC UA Lab

基于 Rust + [async-opcua 0.20.1](https://github.com/freeopcua/async-opcua) + Tokio 的 OPC UA 实验工程（已于 2026-12-23 从 open62541 全面迁移）：一个可多实例运行的 Server、一个 Client，以及两个 Ratatui 终端调试端。用于验证 DTSP 项目在 OPC UA 协议侧的点位模型、安全通道与连接可靠性。迁移说明见 [docs/migration/08-final-migration-report.md](docs/migration/08-final-migration-report.md)。

这是一个**实验工程**，不是工业级通信组件。能力边界、已实现项与剩余差距见 [docs/成熟度与演进路线.md](docs/成熟度与演进路线.md)。

## 技术栈

- Rust 2024 edition，Cargo workspace 多 crate
- `async-opcua` 0.20.1（`features = ["all"]`，lib 名 `opcua`）纯 Rust 协议栈 + Tokio 异步运行时（不再需要 C/CMake/mbedTLS）
- 配置全部走 TOML（`config/server_common.toml` + `server_8840.toml` / `server_8841.toml`、`client.toml`、`points.toml`）
- 界面为 Ratatui 终端

## 仓库结构

```
crates/
  comm-config/     应用配置模型、加载与校验（连接、安全、启动、项目）
  comm-points/     点位配置：points.toml 模型、加载与校验（点位/对象、Methods、Events、Views、自定义类型、History）
  comm-core/       与协议无关的核心：点位、事件、存储、身份、数据源 trait
  comm-simulation/ 模拟与静态点位数据源（SimulationSource / StaticSource）
  comm-opcua/      OPC UA 适配：server 与 client 两端、节点映射、可靠性、安全
  comm-tui/        终端界面公共实现
  comm-mqtt/       MQTT 桥接：点位值 ↔ MQTT（上下行、合并节流）
  comm-modbus/     Modbus TCP 采集：寄存器批量轮询、异常降 Bad
apps/
  opcua-server/       服务端入口
  opcua-client/       客户端入口
  opcua-client-tui/   客户端调试端
  opcua-server-tui/   服务端监控端
  opcua-lds/          独立标准 LDS（DiscoveryServer，独立配置 config/lds.toml）
config/         server / client / lds / points 配置，证书在 config/pki（不入库）
scripts/        开发证书、证书轮换、互操作脚本
docs/           设计、操作与演进文档
ppt-work/       演示说明的ppt
```

分层原则：`comm-opcua` 不依赖 DTSP 仿真业务模块，只通过统一的数据源接口与 `comm-core` 的点位存储交互；`comm-simulation` 的 `SimulationSource` 仅用于本地演示，由 `apps/opcua-server` 启动时注入，正式采集通过 `PointValueSource` 注入。协议层只接收自己的配置段，不接收应用级配置。

## 快速开始（本机）

以下命令都在**仓库根目录**执行；配置路径是相对路径，换目录会找不到 `config/*.toml`。

### 1. 准备环境

- Rust stable（2024 edition）与 Cargo
- `openssl`（生成开发证书与后续 DER 转换）
- macOS / Linux 终端；TUI 需要能正常使用 ANSI 终端的 shell

### 2. 首次运行前生成开发证书

仓库**不会在启动时自动生成密钥**，Server/Client 启动只加载已配置的证书。首次运行或重新生成 CA 后执行：

```sh
./scripts/gen-dev-certs.sh            # 重建 CA，签发 client + server（8840）+ server_secondary（8841）
./scripts/gen-dev-certs.sh --keep-ca  # 保留现有 CA，只重签默认证书（已建立的 CA 信任不失效）
# 只签指定证书：名字和 SAN 都由参数传入，可一次传多组
./scripts/gen-dev-certs.sh --keep-ca server_secondary "IP:172.17.2.162,URI:urn:dtsp:opcua:server:secondary"
```

- 8840 实例用 `server.der` / `server.key`，SAN = `IP:172.17.2.162` + `URI:urn:dtsp:opcua:server:main`（证书名 `server` 固定在 Rust 的 `security/{initialize,import,rotate,precheck}.rs` 里，不要改）；
- 8841 实例用 `server_secondary.der` / `server_secondary.key`，SAN = `IP:172.17.2.162` + `URI:urn:dtsp:opcua:server:secondary`；
- 服务端证书**不能带 `localhost` / `127.0.0.1`**（CTT 会判 `Using a localhost as Hostname ... is not allowed`）；endpoint 换 IP 时把新 IP 加进脚本 `default_servers` 的 SAN 重签；
- 不带 `--keep-ca` 会重建 CA 并清空 `trust-client/`、`trust-server/`，已建立信任的客户端（CTT/UaExpert）要重新信任。

也可以用应用内命令完成最小 PKI：先建本地根 CA，再由它签发服务端叶子（应用内命令一次只处理 profile 指向的那份实例配置：`secure_8840` 写回 `server_8840.toml`，`secure_8841` 写回 `server_8841.toml`；首次初始化建议直接用上面的脚本一次签两张）：

```sh
cargo run -p opcua-server -- --profile secure_8840 --init-ca       # pki/ca + 分发到 trust-server/trust-client
cargo run -p opcua-server -- --profile secure_8840 --init-security # 有 CA 时 CA 签发，无 CA 时自签名
# 外部 CA：先导出 CSR，签发后回填证书与私钥
cargo run -p opcua-server -- --profile secure_8840 --csr server-csr
cargo run -p opcua-server -- --profile secure_8840 --import-cert pki/server-signed.der --import-key pki/server-csr.key
# 本地 CA 代签 CSR（请求方保留私钥；默认输出 <csr>.der，可加 --sign-out 指定）
cargo run -p opcua-server -- --profile secure_8840 --sign-csr pki/server-csr.csr --sign-out pki/server-signed.der
# 目录式自动审批：把 CSR 投进 config/pki/csr-inbox/，自动校验身份后签发（--watch 常驻轮询，默认 2s）
cargo run -p opcua-server -- --profile secure_8840 --approve-csrs
cargo run -p opcua-server -- --profile secure_8840 --approve-csrs --watch --interval 2
# 只做安全预检，不启动 Server；列出信任证书，有错误时退出码非 0
cargo run -p opcua-server -- --profile secure_8840 --check-security
# 被拒的客户端证书（rejected_dir）：无 TUI 也能查看并提升信任
cargo run -p opcua-server -- --profile secure_8840 --list-rejected
cargo run -p opcua-server -- --profile secure_8840 --trust config/pki/rejected/<文件>.der --trust-mode auto
# 显式路径：在命令后加 --config config/server_8840.toml --points config/points.toml
```

`--approve-csrs` 只接受能匹配到配置（`server_8840.toml` / `server_8841.toml`，用 `--profile` 或 `--config` 指定）已登记安全连接（stem 等于连接 id 或 ApplicationURI 唯一匹配）的 CSR：校验自签、SAN/URI/endpoint 主机、禁止 `CA:TRUE` 请求、RSA ≥ 2048 / EC ≥ P-256、目标证书未过期（`--force` 可覆盖），通过即用本地 CA 签发到 `config/pki/csr-issued/<stem>.der`，原件归档到 `csr-processed/`，被拒的移到 `csr-rejected/` 并写 `.reason`；每次动作追加 `csr-audit.log`。签发结果若对应本机 `pki/<stem>.key`，会自动回填该连接的证书路径并写回配置（含备份）。
初始化成功后会把证书/私钥/信任目录/`rejected_dir` 路径写回对应实例配置 `server_8840.toml` / `server_8841.toml`（只改目标连接的 security 段，原文件留 `.bak`）。外部 CA 签发后的 `--import-cert` 会校验 Application URI、endpoint SAN、有效期、证书/私钥匹配和 CA 标记，写入前备份旧证书/私钥，失败自动恢复。Server TUI 启动时也会做安全预检：证书缺失时停在预检页，按 `i` 调用同一初始化服务；运行中按 `S` 打开安全页，查看证书信息与信任证书到期摘要、按 `a` 用本地 CA 代签 CSR、按 `i` 回填外部 CA 已签发的证书/私钥（校验 URI/SAN/密钥匹配并备份旧文件）、把 rejected 目录里的被拒证书提升为信任 CA/叶子证书（两步确认，不删原文件），或按 `R` 轮换叶子证书（有根 CA 时信任链不变，旧证书/私钥自动备份）。

输出到 `config/pki/`（已被 `.gitignore` 忽略，不要入库）：

```
config/pki/
  ca/ca.der, ca/ca.key, ca/ca.pem      开发根 CA（ca.pem 是本机 LibreSSL 签发用的 PEM 副本）
  server.der/.key                      8840 / opcua-main 的服务端证书/私钥
  server_secondary.der/.key            8841 / opcua-secondary 的服务端证书/私钥
  client.der/.key                      客户端证书/私钥（SAN 含 localhost、127.0.0.1、172.17.2.162）
  trust-client/                        客户端信任目录（根 CA）
  trust-server/                        服务端信任目录（根 CA + 已信任的客户端证书，如 CTT 的 ctt_appT）
```
目录式审批队列使用同一 `pki/` 下的 `csr-inbox/`（待审 CSR）、`csr-issued/`（签发结果）、`csr-processed/`、`csr-rejected/`（含 `.reason`）与 `csr-audit.log`（每次签发/拒绝追加一行）。

服务端证书 SAN 只包含局域网 IP 与对应的 Application URI（只有客户端证书保留 `localhost` / `127.0.0.1`）。`gen-dev-certs.sh` 默认重建 CA 并清空信任目录，已经建立信任的客户端需要重新信任，保留 CA 用 `--keep-ca`。只换某一张服务端叶子证书（CA 与信任目录不动）用：

```sh
./scripts/rotate-server-cert.sh                              # 默认 config/pki + server（8840）
./scripts/rotate-server-cert.sh config/pki server_secondary  # 轮换 8841 的 server_secondary.der
```

服务端约 1 秒内自动重载新证书，客户端不用改信任目录。脚本不生成 CRL；配置了 `crl_list` 时按 [docs/安全配置与多实例.md](docs/安全配置与多实例.md) 用 `openssl ca -gencrl` 生成并转 DER。

证书、私钥、信任目录在 `config/server_common.toml`（公共默认值）与 `config/server_8840.toml` / `server_8841.toml`（各实例证书路径）、`config/client.toml` 的 `[connections.opcua.security]` 中配置；`certificate` 支持 DER/PEM，`private_key` 支持 DER/PEM，`trust_list` 目录内的信任证书必须是 DER。

### 3. 构建

服务端监控端会拉起**同目录**的 `opcua-server` 可执行文件，所以先构建它，再构建两个 TUI：

```sh
cargo build -p opcua-server -p opcua-client-tui -p opcua-server-tui
```

### 4. 启动 Server 与 Client

终端 A：启动服务端监控端（同时拉起 `opcua-server` 子进程，退出时停止子进程）：

```sh
cargo run -p opcua-server-tui
```

启动入口是 `config/active.toml`：里面的 `profile` 决定用哪套 `server` + `points`，路径相对 `config/`。仓库默认是 `profile = "secure_8840"`（首次运行先执行 `./scripts/gen-dev-certs.sh`）；本机无安全联调时传 `--profile no_security`。

- `secure_8840` 配置档：`config/server_8840.toml` + `config/points.toml`，`opcua-main` → `8840`，`Basic256Sha256 / SignAndEncrypt`，用户名 `operator` / `operator-secret`、`viewer` / `viewer-secret`。
- `secure_8841` 配置档：`config/server_8841.toml` + `config/points.toml`，`opcua-secondary` → `8841`，同一套安全策略与账号。两份实例配置的公共部分（命名空间、安全策略/模式、信任目录、用户、mDNS、外部 LDS 注册）来自 `config/server_common.toml`（`extends = "server_common.toml"`）。
- `no_security` 配置档：`config/server-no-security.toml` + `config/points-no-security.toml`，`None/None` + 匿名。endpoint 默认 `opc.tcp://0.0.0.0:8850`（本机可连 `127.0.0.1:8850`，避开安全档的 8840/8841）；`lds_server.enabled` 关闭，服务发现走 mDNS 或独立 `opcua-lds`（点表去掉了 `read_roles/write_roles` 和 `[[methods]]`，因为无用户时点表不能带角色，否则启动会报“点位配置了 read_roles/write_roles，但未配置 security.users”）。

不改文件，临时切换配置档：

```sh
cargo run -p opcua-server-tui -- --profile secure_8840
cargo run -p opcua-server-tui -- --profile secure_8841
cargo run -p opcua-server-tui -- --profile no_security
```

一个进程只加载一份 server 配置，8840 与 8841 要各自启动一个终端/进程（各自独立的点位存储）。

配置文件关系：

```
config/active.toml              启动入口：profile → server 文件 + points 文件；[tui].log_lines 日志保留条数（默认 20）
config/server_common.toml       安全档公共配置：[application] + [defaults.opcua]
config/server_8840.toml         8840 实例：extends = "server_common.toml"，只写 id / endpoint / application_uri / 证书路径
config/server_8841.toml         8841 实例：同上，证书 server_secondary
config/server-no-security.toml  8850 无安全档（独立完整配置，不继承公共配置）
config/lds.toml                 独立 LDS（opcua-lds）专用配置：应用标识、监听 0.0.0.0:4840、注册表 TTL/容量
```

继承规则：子文件同名字段覆盖公共默认值；表逐层合并，数组（`users`）整体替换；只支持一层继承，公共配置里不能写 `[[connections]]`；热重载只监听入口文件（`server_8840.toml` / `server_8841.toml`），改 `server_common.toml` 后需重启进程。

`no_security` 的业务端点使用 `8850`，与安全档的 `8840/8841` 错开。async-opcua 0.20.1 服务端不提供内嵌 LDS Server（`lds_server.enabled` 必须保持 `false`，开启会被启动预检拒绝），标准发现改为独立进程 `opcua-lds`：它按 `config/lds.toml` 监听 `0.0.0.0:4840`，提供 `RegisterServer` / `RegisterServer2` / `FindServers` / `FindServersOnNetwork` / `GetEndpoints`（SecurityPolicy None、匿名）。`server_common.toml`、`server-no-security.toml` 与 `client.toml` 的 `discovery.lds.enabled` 默认均为 `true`，指向 `opc.tcp://127.0.0.1:4840`：启动 LDS 后 Server 自动注册并按 30s 周期刷新、停服注销，Client TUI 按 `l` 可发现；LDS 未启动时只打失败日志，不影响业务服务。

`--config` / `--points` 仍保留为直接指定文件的逃生口，但不要和 `--profile` 混用；两个都给出时不会读取 `active.toml`。TUI 会把解析后的实际路径同时用于自身和它拉起的 `opcua-server` 子进程。UaExpert 直连 `no_security` 端点时，Endpoint 写 `opc.tcp://127.0.0.1:8850`（跨机改成 Server 的局域网 IP），安全策略选 `None / None`、认证选 `Anonymous`；发现优先用 mDNS，或启动独立 `opcua-lds` 后通过 LDS 发现。

安全配置跨机使用时，除改 `endpoint` 外，还必须把局域网 IP 加进 `scripts/gen-dev-certs.sh` 的 server SAN 并重新生成证书，否则 UaExpert 会报证书主机名不匹配。

安全档的两份实例配置分别提供：`config/server_8840.toml` → `opcua-main` @ `opc.tcp://127.0.0.1:8840`，`config/server_8841.toml` → `opcua-secondary` @ `opc.tcp://127.0.0.1:8841`，公共默认值在 `config/server_common.toml`。启动 8841：

```sh
cargo run -p opcua-server-tui -- --profile secure_8841
```

`--server <id>` 用于在包含多条连接的配置里指定主面板监控对象（拆分后的单连接配置可不传）。

Server TUI 顶部 `Server overview` 汇总实例/端点、连接状态、会话数、点位数与质量统计；宽屏追加 uptime 与进程 CPU/RSS，终端高度不足 30 行时自动进入 compact。右侧 `Server instances` 列出本进程拉起的其他启用实例（拆分后每个进程只有当前一个实例），底部默认 `Server log`（`e` 聚焦，`Tab` 切换 `UA events`；默认保留最近 20 条，可在 `config/active.toml` 的 `[tui].log_lines` 调整；聚焦后 `↑↓` / `PgUp` / `PgDn` / `Home` / `End` 滚动查看历史、`x` 清空）。

数据源可选（`--source` 会透传给 `opcua-server` 子进程）：

```sh
# 默认 simulation：按 points.toml 的 [points.simulation] 自动递增
cargo run -p opcua-server-tui -- --source simulation

# static：点位保持初始值，只随外部写入变化（对接正式采集前联调）
cargo run -p opcua-server-tui -- --source static

# 也可以直接跑服务端二进制
cargo run -p opcua-server -- --source static
```

需要标准 LDS 发现（Server 注册 + 客户端 TUI 按 `l` 查询）时，另开一个终端启动独立 LDS（端口 4840，配置独立于业务 Server）：

```sh
cargo run -p opcua-lds -- --config config/lds.toml

# 带 TUI 启动：实时显示当前已注册的服务（q / Esc / Ctrl-C 退出）
cargo run -p opcua-lds -- --config config/lds.toml --tui

# 编译后直接运行（等价）
./target/debug/opcua-lds --config config/lds.toml --tui
```

- `--tui` 在启动 LDS 的同进程内打开只读监控界面：顶部显示端点、已注册数量 / 容量、TTL 与清理周期，表格按注册顺序列出 `#`（record_id）、名称、类型、Server URI、Discovery URL 与最近刷新时间（每 0.5s 自动刷新，`r` 立即刷新）；不带 `--tui` 时仍是纯日志模式。

终端 B：启动客户端调试端：

```sh
# 同时启动 client.toml 里所有启用的 Client 连接（默认 8840 + 8841）
cargo run -p opcua-client-tui

# 只启动指定连接，便于单 Server 调试；其余配置连接进入 standby
cargo run -p opcua-client-tui -- --connection opcua-client-main
cargo run -p opcua-client-tui -- --connection opcua-client-secondary

# 节点树从 Views 文件夹（i=87）起浏览，用来选某个 View；--root 也支持 i=<n> / s=<名称>
cargo run -p opcua-client-tui -- --root views
```

节点树根可以在运行中切换：`o` 把选中的对象/View 设为浏览根，`Backspace` 回到上一个根（详见 `docs/TUI-使用与测试.md`）。

服务端自定义 View 写在点表的 `[[views]]` 中，启动后出现在标准 `Views` 文件夹下（UaExpert：`Address Space -> Root -> Views -> DataAccess`）。View 只是地址空间组织，不是订阅：UaExpert 的 `Data Access View` 面板需要把变量拖进去才会持续刷新；只在 `Attributes` 面板选中点位时，值只读一次，不会自动变化。点表示例和字段说明见 `docs/点位配置说明.md`。

如果不想用 Server TUI，也可以直接跑无界面的 Server：

```sh
cargo run -p opcua-server
```

但不要同时手动启动 `opcua-server` 和 Server TUI：两者默认都走 `secure_8840`，会同时监听 8840 导致后启动的失败；8841 同理，`secure_8841` 只跑一份。

### 5. 客户端常用操作

| 按键                                  | 作用                                                                |
| ------------------------------------- | ------------------------------------------------------------------- |
| `[` / `]`                             | 在多 Server 标签间切换（输入模式下不拦截）                          |
| `N`                                   | 从 standby 添加下一个配置连接并切换（`--connection` 时尤其有用）  |
| `C`                                   | 关闭当前 Server 标签，连接回到 standby；状态保留在项目文件中       |
| `↑↓` / `j k`、`Home/End`、`PgUp/PgDn` | 在节点树/列表中选择、跳转                                           |
| `Enter` / 空格                        | 展开/折叠节点；Watch View 组名 `[组名]` 也可折叠                    |
| `/`                                   | 过滤节点，`Enter` 应用，`Esc` 清除                                  |
| `r`                                   | 读取选中点位                                                        |
| `R`                                   | 批量读取当前视图里的全部点位，日志给 good/bad 汇总                  |
| `p`                                   | 循环发布间隔（100/250/500/1000/2000/5000ms），重建订阅后生效        |
| `s`                                   | 打开订阅管理面板：过滤/仅失败、暂停/恢复/移除单个监控项、查看诊断   |
| `b`                                   | 打开批量读取面板：空格勾选、`a` 全选、`n` 清空、`Enter` 读取勾选点位 |
| `w`                                   | 输入写入值，`Enter` 后按 `y` 确认提交，其他键取消                   |
| `d`                                   | 扫描 `discovery.scan` 配置的网段，结果进 Discovery 面板             |
| `Tab`                                 | 打开/收起 Discovery 设备列表（有设备时）                            |
| `↑↓` + `Enter`（Discovery）           | 选中设备后断开当前会话并按该端点重连；列表保留                      |
| `a`                                   | 手动添加 `host:port`，落到 `Manual` 组；设备列表随项目保存          |
| `m`                                   | mDNS 浏览 `_opcua-tcp._tcp.local.` 并做 `GetEndpoints`              |
| `l`                                   | LDS 查询：向 `discovery.lds.url` 发 FindServers 并做 `GetEndpoints` |
| `1` / `2` / `3`                       | 浏览方式：Objects / Views / Watch（Watch 打开监听视图面板）        |
| `g`                                   | 打开 Watch Views 面板；没有命名视图时先新建                          |
| `Space`（Watch 面板）                 | 把当前点位或整棵子树加入/移出当前 Watch View                        |
| `n` / `x`（Watch 面板）               | 新建 / 删除 Watch View                                              |
| `Enter`（Watch 面板）                 | 应用订阅范围（不重连）                                              |
| `v`                                   | 切换“Watch 视图 / 完整 Browse 树”（先应用 Watch 范围）              |
| `X` / `A`                             | 清空当前监听集合 / 恢复 All points                                  |
| `S`                                   | 保存当前项目到 `config/client_project.toml`                         |
| `q` / `Ctrl-C`                        | 退出全部 Server 会话；退出前自动保存当前项目                        |

点位监听视图（Watch View）流程：

1. 连接后默认订阅**全部点位**，指标行显示 `Scope All points`。
2. 按 `g` 打开 Watch Views 面板；没有命名视图时先输入视图名，进入勾选模式。
3. 在节点树选中点位或对象，按 `Space` 加入当前 Watch View；对象会连同整棵子树变量一起加入。
4. 再按 `g` 回到面板：`Space` 启用/停用视图，`Enter` 应用；首行 `All points` 与命名视图互斥，多个启用视图取并集。
5. 应用成功后节点树自动切到 `[视图名]` + 视图内点位，指标行显示 `Scope Watch: n/m (k pts)`（服务器缺部分点位时显示 `实际/配置 pts`）；`v` 可切回完整树，Live values 始终只显示订阅范围内的点位。应用失败会回滚到上次成功范围。命名 Watch View、启停状态和当前选择会保存到项目文件，重启后恢复。
6. 按 `X` 清空当前 Server 的监听集合，进入 `Scope Empty (0 pts)`；连接、Browse 树和命名 Watch View 定义都保留，可继续按 `g` 选点，或按 `A` 恢复 All points。按 `3` 可重新打开 Watch 面板。
7. `1` / `2` / `3` 分别切到 Objects、服务端 Views、客户端 Watch 三种浏览方式；每个 Server 标签各自维护自己的 Watch 状态。

不指定 `--connection` 时，Client TUI 会同时启动 `client.toml` 中所有启用的 Client 连接；每个 Server 有独立的会话、订阅、Watch View 和重连状态，顶部标签用 `[` / `]` 切换，后台 Server 继续收值。

按 `K` 打开当前 Server 标签的证书页：查看证书摘要；`g` 生成客户端证书（有本地 CA 时 CA 签发）、`e` 导出 CSR、`a` 用本地 CA 代签 CSR、`i` 导入已有证书/私钥（校验密钥匹配、Application URI 与有效期）、`[` / `]` 切换多证书组、`s` 通过 GetEndpoints 读取并展示服务端证书（校验 endpoint SAN，显示到期日与信任状态）、`u` 或 `t` 信任服务端证书/CA；动作需 `y` 二次确认，路径写回 `client.toml`，已有证书先备份。

### 5.1 当前项目保存

Client TUI 默认读写 `config/client_project.toml`，按 `S` 保存，`q` / `Ctrl-C` 退出前也会保存。项目文件只保存工作区状态：激活的 Server 标签、每个连接的方式/浏览根、Watch View 及点位/启停状态；连接端点、安全策略、证书和密码仍以 `client.toml` 为准，不会复制到项目文件。

```sh
# 使用另一个项目文件
cargo run -p opcua-client-tui -- --project config/lab-a.toml
```

项目文件不存在时使用默认工作区；文件解析失败会显示在顶部状态行并继续启动，不会覆盖坏文件。

### 6. 打包可执行文件（release）

仓库不提交二进制，也没有安装器；发布版需要自己构建。`opcua-server` 与 `opcua-server-tui` 必须放在**同一目录**，因为 Server TUI 会拉起同目录的 `opcua-server`；需要标准 LDS 发现时把 `opcua-lds` 一并构建分发：

```sh
cargo build --release -p opcua-server -p opcua-server-tui -p opcua-client-tui -p opcua-lds
```

产物在 `target/release/`：

```
opcua-server(.exe)        服务端
opcua-server-tui(.exe)    服务端监控端
opcua-client-tui(.exe)    客户端调试端
opcua-lds(.exe)           独立标准 LDS（可选，默认配置 config/lds.toml）
```

分发目录建议：

```
opcua-lab-release/
  opcua-server(.exe)
  opcua-server-tui(.exe)
  opcua-client-tui(.exe)
  opcua-lds(.exe)
  config/
    active.toml
    server_common.toml
    server_8840.toml
    server_8841.toml
    server-no-security.toml
    client.toml
    lds.toml
    points.toml
    points-no-security.toml
    pki/                开发证书，仅实验环境随包分发
```

运行时必须在发布目录内（配置是相对路径）：

```sh
./opcua-lds --config config/lds.toml   # 可选：需要 LDS 发现时先启动
./opcua-server-tui
./opcua-client-tui
```

发布前可在构建机上跑一次启动冒烟（Unix；需要 `bash` 与 `python3`）：

```sh
./scripts/release_smoke.sh target/release
```

脚本用临时配置和空闲端口启动 release `opcua-server`，确认 TCP 可连接、日志无 panic、SIGTERM 正常退出，并确认两个 TUI 二进制参数解析入口可运行；不依赖本机 `config/`。CI 的 `release` job 在 ubuntu-22.04（glibc 2.35）上执行同一脚本，详见 [CI 与性能基准](docs/CI-与性能基准.md)。

### 7. Windows 说明

**Ratatui 不是 Unix-only**：它本身只是终端渲染库，配 `crossterm` 后端在 Windows 10/11 上可用，Server/Client TUI 都能跑。`tokio::signal` 的 HUP/TERM 处理已用 `#[cfg(unix)]` 隔离，Windows 走 `Ctrl-C` 分支。

Windows 上真正的门槛是**编译 open62541/mbedTLS**，不是 TUI：

- Rust 使用 MSVC toolchain（`x86_64-pc-windows-msvc`）
- 安装 Visual Studio Build Tools，勾选“使用 C++ 的桌面开发”和 Windows SDK
- 安装 CMake 并加入 `PATH`；`open62541-sys` 会用 CMake 编译内置 open62541 + mbedTLS
- 建议在 Windows Terminal 里运行；老版控制台请先 `chcp 65001`，否则中文/边框可能异常
- 证书脚本是 bash：用 Git Bash / WSL 执行 `./scripts/gen-dev-certs.sh`，或把已生成的 `config/pki` 一起复制过去（仅实验环境）
- mDNS 首次运行会被 Windows 防火墙询问，需允许专用网络；否则只能扫描发现或手动添加端点
- 不能把 macOS/Linux 的二进制直接复制到 Windows；也不建议从 macOS 交叉编译（open62541 的 CMake/C 依赖很容易失败），优先在 Windows 本机或 CI 构建
- CI 已有 `windows` job 验证 `windows-latest`（MSVC）下全 workspace/all-targets 编译与核心 crate 单测；该 job 尚未实跑，完整集成测试、证书脚本与发布包冒烟仍以 Unix 为先，详见 [CI 与性能基准](docs/CI-与性能基准.md)

### 8. 验证与测试

```sh
# 全量单测 + 集成测试
cargo test --workspace

# 静态检查
cargo clippy --workspace --all-targets

# mDNS 自检（另开终端；期望看到 first ...ms / window ...）
cargo run -p comm-opcua --example mdns_check
```

可选：故障注入约 70s，压力测试生成临时 1,000/10,000 点配置、不碰本地 8840/8841，命令见 [docs/TUI-使用与测试.md](docs/TUI-使用与测试.md)。

- [CI 与性能基准](docs/CI-与性能基准.md)：流水线结构、基准怎么跑、本机基线数字
- [T8.2 升级与回滚指引](docs/T8.2-升级与回滚指引.md)：open62541 依赖升级回归清单、配置变更校验、热重载失败判读与备份回滚操作
- [MQTT 桥接](docs/MQTT-桥接.md)：topic/payload 约定、合并节流、断线重连、接入方式
- [Modbus TCP 采集](docs/Modbus-TCP-采集.md)：地址映射、批量合并、失败降级、数据类型对照

### 9. 常见问题

- **启动报端口被占 / Server TUI 子进程退出**：TUI 启动前已做端口预检，会直接告诉你「哪个端口、被哪个 PID 占着、用什么命令清掉」，按提示 `kill <PID>`（无效再 `kill -9`）或 `pkill -f target/debug/opcua-server` 即可。手动排查用 `lsof -nP -iTCP:8840 -sTCP:LISTEN`（8841 同理）。open62541 允许 `SO_REUSEPORT` 共存，但客户端可能连到另一个实例，必须清掉旧进程。
- **终端直接关掉后仍占端口**：已做三层防护，正常情况下不会留下孤儿——
    1. TUI 退出时先发 `SIGTERM`，2 秒内不退才 `SIGKILL`（`request_graceful_shutdown`）；
    2. Server 侧监听 `SIGINT` / `SIGTERM` / `SIGHUP`（Ctrl-C、`kill`、终端关闭都能触发），置取消标志后关监听、注销 mDNS/LDS 注册；
    3. Server 侧还有孤儿看门狗：每秒核对父进程 PID，父进程没了（`PPID` 变成 1）就自己收尾，覆盖「TUI 被 `kill -9` / 崩溃」这种 `Drop` 来不及执行的场景。
    4. 日志写入用 `comm_core::log_out!` / `log_err!` 而不是 `println!`：stdout 管道被关掉时丢弃而不是 panic（`println!` 写失败会 panic，实测会把退出拖到 8 秒以上，改掉后 0.7 秒释放端口、1.7 秒退出）。
       仍残留旧实例时，清理命令同上一条。信号自检（仅 Unix）：`cargo run -p comm-opcua --example signal_check`，启动后 `kill -TERM <pid>`，10 秒内应打印收到的信号名（`blocked=1` 说明信号被当前 shell 屏蔽，换终端验证）；Windows 没有 SIGTERM/SIGHUP 语义，该示例仅打印提示。
- **切换到发现服务器后连接失败**：TUI 只切换端点 URL，不切换安全配置。目标只公布 `None` 时，先把 `security_policy` / `security_mode` 改成 `None` 并删除 `[connections.opcua.security]` 段。
- **mDNS 看不到服务**：多播常被容器/防火墙拦截，失败只记日志、不阻断 Server；跨机演示还要把 Server `endpoint` 从 `127.0.0.1` 改成 `0.0.0.0` 或具体网卡 IP。
- **证书启动报错**：确认已跑过 `gen-dev-certs.sh`、配置路径指向 `config/pki` 下的 DER 文件；`accept_all = true` 只适合实验环境，未配 `trust_list` 又未显式 `accept_all` 时服务端会拒绝启动。
- **证书 SAN/URI 不匹配**：客户端导入的证书必须包含当前连接 `application_uri` 的 URI SAN；信任服务端证书前，服务端证书的 DNS/IP SAN 必须覆盖 `endpoint` 主机。报错时重签证书或改用与 SAN 一致的主机名/IP，不要手工跳过校验。
- **Server TUI 报找不到 `opcua-server`**：先执行 `cargo build -p opcua-server`，不要只 `cargo run -p opcua-server-tui`。

## 已实现能力（摘要）

- **Server**：同一配置内多实例共享 `PointStore`（拆成 `server_8840.toml` / `server_8841.toml` 后是两个进程、各自一份点位存储）、单端点多 Namespace（对象/点位/View 按 URI 归属，方法随父对象，诊断固定主 ns）、安全通道与角色授权、诊断节点、写入/会话审计、点位配置热重载；
- **可替换点位数据源**：`comm-core::source` 定义推送式 `PointValueSource`，数据源自己控制节奏，通过 `PointUpdateSink::send` 交给生命周期写入 `PointStore`；`comm-simulation` 提供默认 `SimulationSource`（内部按 20ms tick 检查、按点位 `interval_ms` 推送，默认 1s，可配 20ms）与不产数的 `StaticSource`，由 `apps/opcua-server` 启动时注入，入口已打通：`opcua-server --source simulation|static`（Server TUI 同名参数透传）；正式采集用 `CollectorSource` 适配器骨架（采集线程 `handle.publish`，按点位合并最新值后转发）或自实现 trait，经 `run_server_with_source` 注入，地址空间、订阅、诊断与热重载全部复用；
- **Client**：连接状态机 + 心跳判活 + 指数退避、递归 Browse（多 Namespace 发现与别名前缀）、类型化读写、批处理、订阅重建；
- **数据质量**：`FreshnessPolicy`（`reliability.stale_after_ms`）把陈旧值降为 `Uncertain`，断线置 `Bad` 并清空值，三条断线路径统一处理；
- **端点发现**：`GetEndpoints` 封装 + 按安全策略/模式筛选排序，`connect_with_discovery` 发现失败即报错（不回退直连）；
- **标准 mDNS 发现（B 路线）**：引 `mdns-sd`，Server 启动时按 `discovery.mdns.enabled` 把自身注册成 `_opcua-tcp._tcp.local.`（实例名 `<application>-<端口>@<网卡>` + `xxx.local.` + 本机地址（IPv4 优先，双栈同时宣告）+ 端口），注册与协议栈解耦（基于 `mdns-sd`，TXT 带 Part 12 约定的 `path=/` 与 `application`），UaExpert 等标准客户端也能看到；Client TUI 按 `m` 浏览同一服务类型 → 解析出 `host:port`（IPv6 自动补方括号）→ 逐台 `GetEndpoints`，结果并入同一份分组设备列表（`mDNS · <实例名>` 标注）。浏览结果分 `first_match`（第一条匹配耗时）与 `window`（配置窗口），摘要形如 `first 12ms / window 3.0s`；`d` 与 `m` 可并行跑，面板按实际在跑的任务显示状态行。多播在容器/防火墙里可能被拦，失败只打日志、不阻断 Server 启动；自检：`cargo run -p comm-opcua --example mdns_check`；
- **标准 LDS 发现**：独立进程 `apps/opcua-lds`（配置 `config/lds.toml`）实现标准 DiscoveryServer，协议服务在 `crates/comm-opcua/src/discovery_server/`（复用 `opcua::core`/`opcua::types` 公开类型手工封装 OPC UA TCP，None/匿名，支持 `RegisterServer`/`RegisterServer2`/`FindServers`/`FindServersOnNetwork`/`GetEndpoints`，注册表带 TTL 清理与容量淘汰）。Client TUI 按 `l` 向 `discovery.lds.url`（缺省 `opc.tcp://127.0.0.1:4840`）发 `FindServers` → 逐台 `GetEndpoints` → 按安全策略并入同一份设备列表（`LDS · <名称>` 标注，与 `d`/`m` 可并行）；Server 侧 `discovery.lds.enabled = true` 时 `LdsRegistration` 任务立即注册并按 `register_interval_secs`（缺省 30s）周期刷新，注册信息取 `application_uri` 与 endpoint（通配地址自动换本机真实地址），停服时取消任务并发送 `is_online=false` 注销。仅 `applicationType = DiscoveryServer` 的对端接受注册；LDS 不可达只打失败日志并重试，不影响主服务。自检：`cargo run -p comm-opcua --example lds_check -- opc.tcp://<lds>:4840`；端到端测试 `crates/comm-opcua/tests/lds_discovery.rs`（真实 Server 注册/查询/注销 + 独立 LDS 自身用例）；

- **局域网探测发现**：`discovery.scan` 配网段后，`client/scan.rs` 并发探端口（默认 4840/4841）+ 对命中主机 `GetEndpoints`，Client TUI 按 `d` 触发并显示 `Discovery: ... → N server(s)`；不需要对方广播，因此能发现任意厂商 Server（没有 LDS 时的兜底发现方式）；
- **发现结果直接切换 + 分组**：客户端 TUI 里按 `d` 才扫描（示例配置 `cidr = "127.0.0.1/32"` 本机演示、`ports = [4840, 4841, 8840, 8841]`、超时 200ms），扫描中/有设备时才出现独立 Discovery 面板；设备按**安全策略（设备类型）**分组，组标题带台数，多设备时窗口滚动且选中项居中。`↑/↓` 选、`Enter` 断开当前会话并按该端点重连（只收起面板，设备列表保留，再按 `Tab` 可重新打开）、`Esc`/`Tab` 回到节点树、`d` 重扫、`a` 手动添加 `host:port`（固定落 `Manual` 组，重扫不覆盖；发现结果与手动设备随 `client_project.toml` 保存，下次启动直接回到列表，不必重扫）。切换只改端点 URL，安全设置仍取 `security` 段——若目标服务器只公布 `None` 策略，需要先把 `security_policy/security_mode` 改成 `None`；
- **订阅可观测性**：`SubscriptionSnapshot`（监控项数、通知数、Bad 通知数、最后通知时间），TUI 单行展示；
- **当前项目与 Watch View**：连上后默认订阅全部点位；按 `g` 打开 Watch Views 面板（没有视图时先输入视图名，节点树 `Space` 把当前节点/整棵子树勾进视图 → 再按 `g` 回到面板 `Enter` 应用）。面板首行 `All points` 与命名视图互斥，多个启用视图取并集；应用时只重建订阅范围（不重连），节点树自动切到 Watch 视图（`[视图名]` 顶层 + 视图内点位），`v` 可在 Watch 视图/完整 Browse 树之间切换；Live values 只显示订阅范围内的点位（视图头不占行，切回完整树时未订阅点位也不出现）；应用失败自动回滚到上次成功范围，界面与订阅保持一致；切换 Server 后视图内缺失的点位会打日志（`Watch view points not on this server`），`Scope` 显示实际/配置数（如 `1/2 pts`）；取消订阅的点位值会被清掉。`S` 或退出时保存当前项目到 `config/client_project.toml`，下次启动恢复激活标签、浏览方式和各连接的 Watch View；连接凭据仍只在 `client.toml`；
- **点位元数据**：`description` / `point_kind`（telemetry/setpoint/status/command）/ `io_type`（ai/ao/di/do）/ `engineering_unit` 写进地址空间——open62541 0.12 的封装不能直接写 `Description` 属性，因此统一用标准 `HasProperty` 子节点承载（`Description`、`PointKind`、`IoType`、`EngineeringUnits`，NodeId 约定 `<点位id>.__meta.<属性名>`），UaExpert 可见；客户端 `read_point_metadata()` 按 `HasProperty` 浏览发现并读值，TUI `Details` 面板展示 `Kind` / `IoType` / `Unit` / `Description` / `Namespace`（`ns` 索引来自运行时按 URI 解析，配置里不存）；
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
