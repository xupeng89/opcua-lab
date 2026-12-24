# docs —— OPC UA Lab 文档索引

本目录是 `opcua-lab` 的全部说明文档。根目录的 [README.md](../README.md) 只做项目介绍（定位、技术栈、仓库结构、设计约定），用法与设计细节都在这里。

文档按三个用途分类：**怎么用**（工程操作）、**怎么设计的**（协议与架构）、**做到哪一步了**（任务与演进）。

## 一、工程操作说明（怎么用）

| 文档 | 内容 |
| --- | --- |
| [服务端操作说明.md](./服务端操作说明.md) | `opcua-server` / `opcua-server-tui` 的构建、配置档选择、启动与停止、UaExpert 连接、LDS/mDNS 发现、日志观察、热重载与故障排查 |
| [点位配置说明.md](./点位配置说明.md) | `points.toml` 的对象层级与字段、必填项、类型与限值、`AccessLevel`/`UserAccessLevel` 角色授权、`engineering_range` 工程量程与 `write_limits` 写入限制（旧 `limits` 兼容迁移）、7 个现有点位、命名空间解析与节点映射、数据流规则、写入验证用例 |
| [TUI-使用与测试.md](./TUI-使用与测试.md) | `opcua-client-tui` / `opcua-server-tui` 的构建运行、`--connection` / `--server` 参数、快捷键、压测与故障注入、互操作测试的跑法 |
| [安全配置与多实例.md](./安全配置与多实例.md) | 证书与信任目录、CRL、证书轮换、废弃安全策略、用户与角色、节点级授权、写入/会话审计、多实例与配置热重载的实际行为 |
| [T8.2-升级与回滚指引.md](./T8.2-升级与回滚指引.md) | 当前 `async-opcua 0.20.1` 升级回归清单与影响面（安全、连接重连、结构类型、历史、LDS、TUI 边界），以及配置变更校验、当前生效方式（仅历史热更新，其它需重启）、备份与异常回滚操作 |

## 二、协议与架构（怎么设计的）

| 文档 | 内容 |
| --- | --- |
| [Point-领域模型设计.md](./Point-领域模型设计.md) | T9 点位领域模型：`PointIoType`/`PointDataType` 兼容矩阵、`AccessLevel`/`UserAccessLevel` 权限分层、`EngineeringUnit`/`EngineeringRange`/`WriteLimits` 领域类型、OPC UA `EUInformation`/`EURange` 映射、旧 `limits` 兼容规则与各模块职责 |
| [OPC-UA-工程架构与通信流程设计.md](./OPC-UA-工程架构与通信流程设计.md) | 六层目标架构及与当前 workspace 的落点、两条数据通路、Server 七步与 Client 九步流程及时序图、生命周期、远程点位映射、协议表述校正清单 |
| [DTSP-点位映射契约.md](./DTSP-点位映射契约.md) | DTSP 数据模型到 `PointValue` / `PointConfig` 的映射契约：映射表字段、15 个代表性点位、单位/枚举/数组/结构体规则、质量与源时间戳、写回入口；样例 `docs/dtsp_points_sample.toml` |
| [DTSP对接收敛目标.md](./DTSP对接收敛目标.md) | DTSP 对接收敛状态：配置/映射契约在 `crates/comm-points`（T10.1），值获取/写回/生命周期在 `crates/comm-simulation`（T10.2），应用接线/端到端测试/旧 crate 退役（T10.3）已完成；T10.4 真实 DTSP 手工验收待执行，含任务拆分 |
| [DTSP数据源适配器.md](./DTSP数据源适配器.md) | 当前 DTSP 适配器实现说明：`comm-simulation` 中的 `DtspSource` / `DtspHandle` / 写回线程 / generation / 校验边界，`apps/opcua-server` 接线、fake 端到端测试与真实 DTSP 手工验收清单 |
| [时间语义与陈旧判定.md](./时间语义与陈旧判定.md) | T4.1/T4.2/T4.3 时间语义与陈旧判定：`source_time` / `received_at` / OPC UA SourceTimestamp / ServerTimestamp 的职责边界，异常时间策略，质量与新鲜度状态转换表，点位/数据源/全局阈值优先级与服务端接入落点，以及时间边界自动化测试映射 |
| [OPC-UA-客户端连接路线-工程使用说明.md](./OPC-UA-客户端连接路线-工程使用说明.md) | 七步连接路线（发现 → 端点 → 证书 → 会话 → 定位 → 通讯 → 重连），每步给出协议动作、本工程对应代码、失败态与配置项 |

这两份同时是幻灯片《OPC UA 通信协议与 opcua-lab 实现》第二部分「工程使用」的文案底稿。前者讲**目标架构**，不等同于当前实现；后者讲**本工程的落地路线**，可直接对照代码。

## 三、任务与演进（做到哪一步了）

| 文档 | 内容 |
| --- | --- |
| [类型兼容矩阵.md](./类型兼容矩阵.md) | 类型兼容矩阵（含 IoType × DataType）：以 15 个 DTSP 契约样例为基线，列出配置解析、UA DataType、读写/订阅、History、MQTT/Modbus、客户端/TUI 的逐类型支持情况；嵌套结构、结构数组、Optional 字段与结构历史已更新为支持，`Union` 与类型成员嵌套对象/方法/可选成员仍待补齐 |
| [open62541-type-api-boundary-audit.md](./open62541-type-api-boundary-audit.md) | T5.3 open62541 类型与 API 边界审计：crate 依赖关系、关键类型传播路径、对外 API 泄漏与真实问题清单、无需处理的合理设计、最小化改造方案（A 可见性收紧 / B 客户端封装）及 async-opcua 替换影响分析 |
| [成熟度与演进路线.md](./成熟度与演进路线.md) | 2026-12-24 async-opcua 迁移后的能力现状（已实现/部分/未实现与实现位置）、真实剩余缺口（DTSP 收敛、Browse ACL、热更新、安全限制、类型/事件/Methods/订阅、迁移后工业验证）、建议实施顺序与分层架构建议 |
| [Rust-Workspace-迁移对照表.md](./Rust-Workspace-迁移对照表.md) | workspace 内部重构的迁移记录：已完成事项（含改动要点与验证方式）、剩余缺口、保留的设计决策、明确不做的事 |

## 阅读顺序

按目的选，不必按顺序通读：

- **刚接手这个仓库**：根 [README.md](../README.md) → [OPC-UA-工程架构与通信流程设计.md](./OPC-UA-工程架构与通信流程设计.md) 第 1 章（六层图与落点）→ [成熟度与演进路线.md](./成熟度与演进路线.md) 第 1 章（能力现状）；
- **要起服务 / 接 UaExpert**：先 [服务端操作说明.md](./服务端操作说明.md)，需要改点位时读 [点位配置说明.md](./点位配置说明.md)，涉及 TUI 细节时读 [TUI-使用与测试.md](./TUI-使用与测试.md)，涉及证书与账号时读 [安全配置与多实例.md](./安全配置与多实例.md)；
- **要接外部设备**：[OPC-UA-客户端连接路线-工程使用说明.md](./OPC-UA-客户端连接路线-工程使用说明.md)，配合 [点位配置说明.md](./点位配置说明.md) 第 7 节（命名空间解析与映射）；
- **要评估能不能用 / 下一步做什么**：[成熟度与演进路线.md](./成熟度与演进路线.md) → [Rust-Workspace-迁移对照表.md](./Rust-Workspace-迁移对照表.md) 的「剩余缺口」。

## 共同约定

- **所有功能状态以当前分支 `feat/reliability-hardening` 的实际代码为准**：文档里写“已实现”的条目，都能在 `crates/` 或测试里找到对应位置；没有实现对应物的一律标「未实现」或「部分」，不写目标态。迁移前 open62541 时代文档中的旧实现、旧测试路径与“已全部落地”表述不再作为当前能力证据。
- 远程点位与本地点位使用独立身份（`ExternalIdentity` + `PointRegistry`），不直接复用外部 NodeId。
- NodeId 的稳定身份是 **namespace URI + 标识符**，`ns` 索引只是运行时下标，必须运行时解析。
- 通信层（`comm-opcua`）不依赖 DTSP 仿真业务模块，只通过统一的数据源接口与 `comm-core` 的点位存储交互；`comm-simulation` 当前提供 `SimulationSource` / `StaticSource`，目标承接 DTSP 值源（配置/映射契约在 `comm-points`），由 `apps/opcua-server` 注入；正式采集统一通过 `PointValueSource` 注入。协议层只接收本协议配置段，不接收应用级配置。

## async-opcua 迁移文档（2026-12-23）

- [00 · async-opcua Crate 体系与依赖审计](migration/00-async-opcua-crate-architecture.md)
- [01 · 当前 Workspace 架构审计](migration/01-current-architecture-audit.md)
- [02 · async-opcua 能力审计](migration/02-async-opcua-capability-audit.md)
- [03 · 最小原型验证](migration/03-prototype-validation.md)
- [04 · 安全迁移](migration/04-security-migration.md)
- [05 · 迁移后新架构](migration/05-new-architecture.md)
- [06 · API 映射](migration/06-api-mapping.md)
- [07 · 测试报告](migration/07-test-report.md)
- [08 · 最终迁移报告](migration/08-final-migration-report.md)

