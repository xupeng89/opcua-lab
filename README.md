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

## 设计约定

- 点表是唯一事实来源：加点只改 `points.toml`，代码里不写死 NodeId；
- NodeId 的稳定身份是 **namespace URI + 标识符**，`ns` 索引只是运行时下标，必须运行时解析；
- 链路断开、权限不足、值越界要分开上报，不能都退化成一句“读不到”；
- 活性判定用独立心跳，不能拿“有没有新数据”当在线判据。

## 文档

用法、配置、安全、架构与演进说明都在 [docs/](docs/README.md)。
