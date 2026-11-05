# OPC UA Lab

基于 Rust + [open62541](https://github.com/open62541/open62541) 绑定的 OPC UA 实验工程，包含一个多实例 Server、一个 Client，以及两个 Ratatui 终端调试端。用于验证 DTSP 项目在 OPC UA 协议侧的点位模型、安全通道与连接可靠性，并作为协议行为的可复现实验环境。

> 这是一个**实验工程**，不是工业级通信组件。当前能力边界与距工业版本的差距见 [docs/成熟度与演进路线.md](docs/成熟度与演进路线.md)。

## 能做什么

| 方向 | 能力 |
| --- | --- |
| Server | 多实例（默认 8840 / 8841 同进程共享 `PointStore`）；`Basic256Sha256 + SignAndEncrypt` 安全通道；用户名密码 + 角色（`operator` / `viewer`）节点级授权；点位从 `config/points.toml` 启动注册；`server.toml` / `points.toml` / 证书目录变化自动热重载；`ServerDiagnostics` 诊断节点 |
| Client | `connect_checked` 建连、`resolve_namespace` 运行时解析命名空间索引、批量读写、Browse、订阅（含契约式 `PointUpdate`）、心跳判活 + 指数退避重连 |
| TUI | `opcua-server-tui`：以 OPC UA 客户端身份监控服务端状态；`opcua-client-tui`：浏览 / 读写 / 订阅 / 过滤的调试端 |
| 测试 | 压测（1k / 10k 点位）、故障注入、与 asyncua 的互操作性脚本 |

## 仓库结构

```
crates/
  comm-config/   配置模型与加载（server / client / points）
  comm-core/     与协议无关的核心：点位、事件、存储、身份
  comm-opcua/    OPC UA 协议适配（server / client 两端）
  comm-tui/      终端界面公共实现（状态、树、视图、输入、运行时）
  comm-mqtt/     MQTT 方向（暂未纳入 workspace）
apps/
  opcua-client-tui/   客户端调试端
  opcua-server-tui/   服务端监控端
opcua-server/   服务端可执行入口
opcua-client/   客户端可执行入口
config/         server.toml / client.toml / points.toml（证书在 config/pki，不入库）
scripts/        开发证书生成、服务端证书轮换、asyncua 互操作脚本
docs/           设计、说明与演进文档（见下方索引）
```

分层原则：`comm-opcua` 不依赖仿真业务模块，只通过 `comm-core` 的点位接口交互；协议层只接收自己的配置段，不接收应用级配置。

## 快速开始

首次运行需要生成本地开发证书（根 CA + 服务端/客户端证书与信任目录，写入 `config/pki`，已被 git 忽略）：

```sh
./scripts/gen-dev-certs.sh
```

启动服务端（同时拉起 `opcua-main` 8840 与 `opcua-secondary` 8841）：

```sh
cargo run -p opcua-server
```

另开终端跑客户端，或直接上调试端：

```sh
cargo run -p opcua-client                 # 连接 config/client.toml 中的第一个客户端
cargo run -p opcua-server-tui             # 服务端监控 TUI
cargo run -p opcua-client-tui             # 客户端调试 TUI
```

默认账号在 `config/server.toml` 中：`operator`（可读写）/ `viewer`（只读），角色与 `points.toml` 的访问权限配合生效。

## 构建与验证

```sh
cargo fmt --all -- --check
cargo check --workspace
cargo test --workspace                                   # 目前 88 passed / 4 ignored
cargo clippy --workspace --all-targets -- -D warnings
```

压力、故障注入与互操作测试的跑法与判据见 [docs/TUI-使用与测试.md](docs/TUI-使用与测试.md)。

## 文档

| 文档 | 内容 |
| --- | --- |
| [docs/点位配置说明.md](docs/点位配置说明.md) | `points.toml` 的对象层级、字段含义、权限与限值、点位到 NodeId 的映射 |
| [docs/TUI-使用与测试.md](docs/TUI-使用与测试.md) | 两个 TUI 的构建、运行、快捷键、边界说明，以及压测 / 故障注入 / 互操作测试 |
| [docs/安全配置与多实例.md](docs/安全配置与多实例.md) | 证书与信任目录、CRL、证书轮换、角色授权、写入与会话审计、多实例与配置热重载范围 |
| [docs/OPC-UA-工程架构与通信流程设计.md](docs/OPC-UA-工程架构与通信流程设计.md) | 六层架构、Server / Client 端到端时序、生命周期图、目标架构与现状的映射 |
| [docs/OPC-UA-客户端连接路线-工程使用说明.md](docs/OPC-UA-客户端连接路线-工程使用说明.md) | 从发现到取数的七步工程路线：协议动作、本工程对应接口、失败态 |
| [docs/成熟度与演进路线.md](docs/成熟度与演进路线.md) | 当前成熟度评估、距工业版本最关键的 8 项工作、实施顺序与架构调整建议 |
| [docs/Rust-Workspace-迁移对照表.md](docs/Rust-Workspace-迁移对照表.md) | DTSP 旧工程到本 workspace 的模块迁移对照与接口约定 |
| [docs/README.md](docs/README.md) | docs 目录索引与阅读顺序 |

## 设计约定

- 点表是唯一事实来源：加点只改 `points.toml`，代码里不写死 NodeId；
- NodeId 的稳定身份是 **namespace URI + 标识符**，`ns` 索引只是运行时下标，必须运行时解析；
- 链路断开、权限不足、值越界要分开上报，不能都退化成一句“读不到”；
- 活性判定用独立心跳，不能拿“有没有新数据”当在线判据。
