# DTSP OPC UA 工程架构与通信流程设计

> 定位：这是 **DTSP 目标通信架构**的设计稿，用于指导 PPT 第二部分「工程使用流程」的重构，**不代表 opcua-lab 当前代码结构已经全部实现**。
> 目的：从工业软件使用者视角，讲清 OPC UA 从配置到数据交换的完整过程，避免继续堆协议概念而缺业务主线。

---

## 0. 设计前提

**DTSP 同时具备 OPC UA Server 和 OPC UA Client 两种能力。**

| 角色 | 职责 |
| --- | --- |
| Server | 把 DTSP 内部仿真数据发布给外部系统 |
| Client | 连接外部 OPC UA Server，把外部设备数据接入 DTSP |
| 内部通信数据模型 | 统一管理本地与远程点位，不让 OPC UA 协议直接侵入仿真业务层 |

三条不可混淆的边界：

1. **OPC UA Server 不一定是独立程序**，可以嵌在 DTSP 内部；
2. **DTSP 也可以是 Client**，主动连别的设备或工业软件；
3. 因此 OPC UA 不是单向数据传输，而是 **支持双向通信的 Client / Server 架构**。

---

## 1. 完整工程架构

### 1.1 总体架构图（六层）

```mermaid
flowchart TB
    subgraph L1["一、外部工业系统"]
        PLC["PLC / DCS"]
        SCADA["SCADA / HMI"]
        EXT["第三方 OPC UA Server"]
    end

    subgraph L2["二、OPC UA 通信层"]
        SRV["OPC UA Server（DTSP 数据发布端）<br/>Endpoint / SecureChannel / Session<br/>Address Space / DataSource<br/>Subscription / MonitoredItem"]
        CLI["OPC UA Client（DTSP 数据接入端）<br/>Connection Manager<br/>Browse / Namespace 解析<br/>Read / Write API<br/>Subscription Manager"]
    end

    subgraph L3["三、通信管理层"]
        CM["Connection Manager<br/>Endpoint / 证书 / 认证"]
        PR["Point Registry<br/>本地点位 ↔ 远程节点映射"]
        RT["Communication Router<br/>通信任务分发 / 数据路由"]
        DG["Diagnostics<br/>连接状态 / 错误 / 日志 / 统计"]
    end

    subgraph L4["四、内部统一数据模型"]
        PS["PointStore<br/>统一点位存储"]
        PM["Point Metadata<br/>类型 / 权限 / 范围 / 单位"]
        PST["PointState<br/>Value / Quality / Timestamp / Revision"]
        EV["RuntimeEvent<br/>PointChanged / QualityChanged"]
        CFG["Communication Config<br/>连接配置 / 点位配置 / 安全配置"]
    end

    subgraph L5["五、DTSP 仿真业务层"]
        UI["DTSP 用户界面"]
        SIM["仿真计算引擎"]
        MOD["工艺模型 / 设备模型"]
    end

    subgraph L6["六、基础设施"]
        O62541["open62541 Rust Binding"]
        TK["Tokio Runtime"]
        CERT["证书 / 信任列表 / 安全策略"]
        FS["配置文件 / 持久化"]
    end

    L1 <-->|"OPC UA 协议"| L2
    L2 <--> L3
    L3 <--> L4
    L4 <--> L5
    L6 -.->|"运行支撑"| L2
    L6 -.->|"运行支撑"| L3
```

### 1.1b 六层图与当前 workspace 的落点

上图是 **DTSP 目标架构**。当前 `opcua-lab` 已经落地的部分与还没落地的层，对照如下：

| 层 | 当前对应 | 状态 |
| --- | --- | --- |
| L1 外部工业系统 | 真实 PLC / DCS / 第三方 Server | 由现场提供，本仓库只用 asyncua 做互操作验证 |
| L2 OPC UA 通信层 | `opcua-server` / `opcua-client`（薄入口）+ `comm-opcua::server` / `comm-opcua::client` | 已实现 |
| L3 通信管理层 | 仅部分：`Client` 侧的连接/映射（`client/run.rs`、`node_mapping.rs`）与 `server/reload.rs` 的重载循环 | **没有独立的 Connection Manager / Router**，`Point Registry` 只有 OPC UA 侧映射，跨协议层缺失 |
| L4 统一数据模型 | `comm-core`（PointStore / Point Metadata / RuntimeEvent / 数据源 trait）+ `comm-points`（点位配置 DTO）+ `comm-config`（应用配置 DTO） | 已实现（`PointState` 即 PointStore 内的值+质量+时间戳+revision） |
| L5 DTSP 仿真业务层 | 外部 DTSP 工程 | 不在本仓库 |
| L6 基础设施 | `open62541` 0.12 + `mbedtls`、Tokio、`config/pki` 证书、TOML 配置 | 已实现 |

依赖方向（单向、无环，`cargo tree` 可复核）：

```text
comm-points ─→ comm-core ─┐
comm-config ──────────────┼→ comm-opcua → comm-tui → apps/opcua-*-tui
                          │          ↑
comm-modbus / comm-simulation / comm-mqtt（数据源与桥接，不依赖 comm-opcua）
                          ↑
              opcua-server / opcua-client（薄入口，只依赖各配置/协议/数据源 crate）
```

`comm-points` 与 `comm-config` 不依赖任何内部 crate；`comm-core` 只依赖 `comm-points`；`comm-modbus` / `comm-simulation` / `comm-mqtt` 只依赖 `comm-core`（及所需配置 DTO），不反向依赖 `comm-opcua`；`comm-opcua` 依赖 `comm-config` + `comm-points` + `comm-core`；`comm-tui` 才引入 `ratatui` 与 open62541。

### 1.2 两条数据通路

**通路 A：DTSP 向外发布数据**

```text
PointValueSource（comm-simulation 的 SimulationSource / 正式采集）
    ↓  PointUpdateSink::send
PointStore
    ↓  DataSource 读回调
OPC UA Variable
    ↓
OPC UA Server
    ↓
外部 OPC UA Client
```

示例：数据源算出 `Temperature = 35.0` → `sink.send` 写入 PointStore → 外部系统 Read 得到 35.0，或通过 Subscription 在下一个采样/发布周期收到变化通知。

当前实现中，数据源实现 `PointValueSource::run(&mut self, context, sink)`，自己控制采集和发送节奏；生命周期只消费 sink 并写 `PointStore`，不再固定 20ms 轮询。模拟器内部保留 20ms tick，但真正发送频率由点位 `interval_ms` 决定（默认 1s，可配 20ms）。OPC UA 订阅通知仍由 sampling interval / publishing interval 控制，不是每条数据立即发网络包。

**通路 B：DTSP 从外部获取数据**

```text
外部 OPC UA Server
    ↓
DTSP OPC UA Client
    ↓
Browse / Read / Subscription
    ↓
数据类型与质量转换
    ↓
通信管理层
    ↓
PointStore
    ↓
DTSP 仿真计算
```

示例：外部 PLC 提供压力变量 → DTSP 订阅到变化 → 转成内部统一点位格式 → 交给仿真引擎。

### 1.3 各层职责

| 层次 | 核心职责 | 主要设计内容 |
| --- | --- | --- |
| 外部工业系统 | 数据提供与消费 | PLC、SCADA、其他 UA 系统 |
| OPC UA 通信层 | 实现标准协议 | Server、Client、Browse、Read、Write、Subscription |
| 通信管理层 | 统一管理通信任务 | 配置、映射、路由、诊断 |
| 内部数据模型 | 统一点位语义 | Value、Quality、Timestamp、Metadata |
| 仿真业务层 | 消费与产生数据 | 工艺计算、设备模型、UI |
| 基础设施层 | 提供运行支撑 | open62541、Tokio、证书、配置 |

### 1.4 架构约束

**`comm-opcua` 不应直接依赖 DTSP 仿真业务模块。** 通信层只通过统一的点位接口与业务层交互；将来增加 MQTT、Modbus TCP 等协议时，不需要改动仿真业务核心。

---

## 2. Server 端工程流程

### 2.1 七步流程（DTSP 把仿真数据发布出去）

| 步骤 | 动作 | 产出 |
| --- | --- | --- |
| 1 | 读取通信配置（`server_8840.toml` 等实例文件，`extends` 时合并 `server_common.toml`） | 监听地址/端口、安全策略、证书、身份认证，如 `opc.tcp://0.0.0.0:8840` |
| 2 | 建立数据模型（`points.toml`） | 设备/对象/变量、数据类型、初始值、访问权限 |
| 3 | 建立地址空间 | Object / Variable 节点、NodeId、Reference 关系 |
| 4 | 建立数据存储与映射 | OPC UA Variable ↔ DTSP 内部变量（读→内部数据，写→更新接口） |
| 5 | 启动 OPC UA Server | 初始化协议栈、监听端口、开放 Endpoint |
| 6 | 处理外部请求 | Browse / Read / Write / Call / Subscription，含权限与数据校验 |
| 7 | 持续运行维护 | 连接、会话、订阅、数据质量、诊断信息 |

> **第 3、4 步是重点**：地址空间（结构）与数据源（值）是两个层面。节点只描述数据结构，不意味着每个节点都存一份业务数据；真正的值在 PointStore，Variable 通过 DataSource 回调访问。

**示例点位表**（与当前 `config/points.toml` 一致，全部挂在 `Process` 下）

| 变量 | 初始值 | 数据类型 | 访问权限 | 备注 |
| --- | --- | --- | --- | --- |
| `Temperature` | 25.0 | Double | 读写 | 配 `read_roles` / `write_roles`，`limits` 25–100 |
| `Pressure` | 1.2 | Double | 只读 | 启用增量模拟（1.2–2.0，步长 0.01） |
| `FlowRate` | 100.0 | Double | 只读 | — |
| `ValveOpening` | 50.0 | Double | 读写 | `limits` 0–100 |
| `PumpRunning` | false | Boolean | 读写 | — |
| `BatchCount` | 0 | Int32 | 读写 | — |
| `ProductName` | "DTSP" | String | 读写 | — |

**地址空间 vs 数据源**

```text
OPC UA 地址空间（结构）
└── Objects
    └── Process
        ├── Temperature   NodeId: ns=<运行时索引>;s=Temperature   DataType: Double
        ├── Pressure      NodeId: ns=<运行时索引>;s=Pressure      DataType: Double
        ├── FlowRate      NodeId: ns=<运行时索引>;s=FlowRate      DataType: Double
        └── …（其余点位同层）

PointStore（值，仅示意三个）
├── Temperature  value: 25.0  quality: Good  timestamp: …  revision: 1
├── Pressure     value: 1.2
└── FlowRate     value: 100.0
```

`ns` 是运行时索引，由 `NamespaceArray`（`i=2255`）里 `namespace_uri` 的位置决定，不能写死在文档或数据库里——具体规则见 [点位配置说明.md](./点位配置说明.md) 第 7 节。

### 2.2 启动与初始化时序

```mermaid
sequenceDiagram
    autonumber
    participant APP as DTSP Application
    participant CFG as Config Loader
    participant PS as PointStore
    participant AS as Address Space
    participant SRV as OPC UA Server
    participant DS as DataSource
    participant EXT as External UA Client

    APP->>CFG: load server_8840.toml (extends server_common.toml) / points.toml
    CFG->>SRV: ServerConfig + PointsConfig
    SRV->>PS: register metadata + initial values
    Note over PS: PointStore initialized
    SRV->>SRV: create ServerBuilder
    SRV->>AS: create Namespace（URI / index）
    loop 每个已配置点位
        SRV->>AS: create Object / Variable
        SRV->>AS: assign NodeId + References
        SRV->>DS: bind point id
    end
    SRV->>DS: register point mapping
    SRV->>SRV: configure Endpoint / Security / Authentication
    SRV->>SRV: start server（listening）
    EXT->>SRV: connect to Endpoint
    EXT->>SRV: GetEndpoints / select Endpoint
    SRV-->>EXT: Endpoint descriptions
    EXT->>SRV: OpenSecureChannel
    SRV-->>EXT: SecureChannel established
    EXT->>SRV: CreateSession / ActivateSession
    SRV-->>EXT: Session activated
    EXT->>AS: Browse ObjectsFolder
    AS-->>EXT: Object / Variable nodes
    EXT->>SRV: Read Temperature
    SRV->>DS: onRead(NodeId)
    DS->>PS: get(point)
    PS-->>DS: Value + Quality + Timestamp
    SRV-->>EXT: DataValue / ReadResponse
```

> 静态配置地址直连时不要求先调 `FindServers`；上图通过 GetEndpoints 展示端点选择。实际协议握手还含 UA TCP 的 HEL/ACK、OpenSecureChannel 等底层过程。

### 2.3 读写与订阅时序

```mermaid
sequenceDiagram
    autonumber
    participant SIM as DTSP Simulation Engine
    participant PS as PointStore
    participant DS as DataSource
    participant SRV as OPC UA Server
    participant EXT as External UA Client

    rect rgb(240,248,255)
    Note over SIM,EXT: 场景一：内部仿真更新
    SIM->>PS: update(Temperature, 35.0)
    PS->>PS: update value / timestamp / revision
    PS-->>SIM: success
    end

    rect rgb(245,255,245)
    Note over SIM,EXT: 场景二：外部读取
    EXT->>SRV: Read(Temperature NodeId)
    SRV->>DS: onRead(NodeId)
    DS->>PS: get(Temperature)
    PS-->>DS: PointState
    DS-->>SRV: DataValue
    SRV-->>EXT: ReadResponse(35.0, Good, Timestamp)
    end

    rect rgb(255,250,240)
    Note over SIM,EXT: 场景三/四：建立订阅并推送变化
    EXT->>SRV: CreateSubscription
    SRV-->>EXT: SubscriptionId
    EXT->>SRV: CreateMonitoredItems(Temperature)
    SRV-->>EXT: MonitoredItemId
    SIM->>PS: update(Temperature, 36.5)
    PS->>PS: update revision and publish event
    PS-->>SRV: PointChanged event
    SRV->>EXT: PublishResponse(DataChangeNotification, 36.5)
    end

    rect rgb(255,240,245)
    Note over SIM,EXT: 场景五：外部写入
    EXT->>SRV: Write(Temperature, 40.0)
    SRV->>DS: onWrite(NodeId, Variant)
    DS->>PS: write_external(Temperature, 40.0)
    PS->>PS: validate permission / range / type
    PS-->>DS: Success 或 PointError
    DS-->>SRV: Good 或 Bad StatusCode
    SRV-->>EXT: WriteResponse
    end
```

**三个关键工程概念**

1. 内部仿真更新不应绕过 PointStore；
2. 外部 Write 必须执行权限、范围、类型校验；
3. Subscription 不是把内部事件直接发给客户端，仍要经过 MonitoredItem 的采样、队列与 Publish 机制。

---

## 3. Client 端工程流程

### 3.1 九步流程

| 步骤 | 动作 |
| --- | --- |
| 1 | 配置目标服务器：`opc.tcp://192.168.1.100:4840`、超时、安全策略、认证 |
| 2 | 发现服务器与 Endpoint（LDS / mDNS / 静态地址）→ GetEndpoints |
| 3 | 建立安全通道 SecureChannel |
| 4 | 创建并激活 Session（OpenSession / ActivateSession） |
| 5 | 浏览地址空间 Browse（从 ObjectsFolder 逐层） |
| 6 | 定位目标节点（NodeId 或 BrowsePath，解析 Namespace URI） |
| 7 | 读取或写入（Read / Write） |
| 8 | 建立订阅（Subscription + MonitoredItem） |
| 9 | 断线恢复与资源释放 |

**三个概念对照**

| 概念 | 作用 | 类比 |
| --- | --- | --- |
| SecureChannel | 提供安全通信通道 | 安全的通信线路 |
| Session | 维护客户端与服务端的逻辑会话 | 登录后的工作会话 |
| Subscription | 持续接收指定数据变化 | 数据监控任务 |

> SecureChannel 与 Session 是不同层次的机制，**不能把一条 TCP 连接等同于一个 Session**。

### 3.2 连接与节点发现时序

```mermaid
sequenceDiagram
    autonumber
    participant APP as DTSP Application
    participant CFG as Config Loader
    participant CM as Connection Manager
    participant PR as Point Registry
    participant SRV as External OPC UA Server

    APP->>CFG: load client.toml
    CFG->>CM: Endpoint / Security / Auth / Reliability
    CM->>CM: create connection
    CM->>SRV: connect to Endpoint URL
    SRV-->>CM: TCP accepted
    CM->>SRV: GetEndpoints
    SRV-->>CM: Endpoint descriptions
    CM->>CM: select SecurityPolicy / MessageSecurityMode
    CM->>CM: validate server certificate and trust
    CM->>SRV: OpenSecureChannel
    SRV-->>CM: SecureChannel established
    CM->>SRV: CreateSession
    SRV-->>CM: Session information
    CM->>SRV: ActivateSession(AuthenticationToken)
    SRV-->>CM: Session activated
    CM->>SRV: Read NamespaceArray
    SRV-->>CM: Namespace URI list
    loop 递归 Browse
        CM->>SRV: Browse ObjectsFolder
        SRV-->>CM: References / Child nodes
        CM->>SRV: Browse next Object
        SRV-->>CM: Child Objects / Variables
    end
    CM->>PR: register discovered nodes
    CM->>PR: resolve Namespace URI to index
    PR-->>APP: 可用远程点位（remote NodeId 映射）
```

**两个容易混淆的点**

1. Browse 只是发现地址空间节点，**不代表所有发现的节点都要接入 DTSP**；
2. Point Registry 是 DTSP 自己的工程管理机制，**不是 OPC UA 标准服务**。外部 Server 有 1000 个节点，DTSP 可能只需要其中 20 个，必须有筛选与映射。

### 3.3 订阅、映射与业务更新时序

```mermaid
sequenceDiagram
    autonumber
    participant SRV as External OPC UA Server
    participant CLI as OPC UA Client
    participant RT as Communication Router
    participant PS as DTSP PointStore
    participant SIM as DTSP Simulation Engine

    rect rgb(240,248,255)
    Note over SRV,SIM: 初始化远程点位映射
    SIM->>RT: request external point mapping
    RT->>RT: register remote NodeId
    RT->>RT: validate DataType / AccessLevel
    RT-->>SIM: mapping registered
    end

    rect rgb(245,255,245)
    Note over SRV,SIM: 建立订阅并接收变化
    CLI->>SRV: CreateSubscription
    SRV-->>CLI: SubscriptionId
    CLI->>SRV: CreateMonitoredItems
    SRV-->>CLI: MonitoredItemIds
    SRV->>CLI: monitor source value
    SRV->>CLI: PublishResponse / DataChangeNotification
    CLI->>CLI: decode Variant
    CLI->>CLI: parse StatusCode and Timestamp
    CLI->>RT: RemotePointUpdate
    RT->>RT: resolve remote-to-local mapping
    RT->>PS: update local point
    PS->>PS: update value / quality / timestamp / revision
    PS-->>SIM: PointChanged event
    SIM->>PS: read updated point
    PS-->>SIM: Local PointState
    end

    rect rgb(255,250,240)
    Note over SRV,SIM: DTSP 主动写入外部设备
    SIM->>PS: write remote point value
    PS->>RT: Write(NodeId, Value)
    RT->>CLI: WriteRequest
    CLI->>SRV: Write(NodeId, Value)
    SRV->>SRV: validate access and value
    SRV-->>CLI: WriteResponse(StatusCode)
    CLI-->>RT: result
    RT-->>SIM: write result
    end
```

### 3.4 断线重连与订阅恢复时序

```mermaid
sequenceDiagram
    autonumber
    participant SIM as DTSP Engine
    participant PS as PointStore
    participant SUB as Subscription Manager
    participant REL as Reliability Manager
    participant CM as Connection Manager
    participant SRV as OPC UA Server

    Note over REL: Connected / Session Active
    SUB->>SRV: Publish 通知正常
    REL->>SRV: Heartbeat / Service Request
    SRV-->>REL: request timeout
    REL->>REL: Connected → Degraded
    REL->>REL: failure count increment
    REL->>REL: threshold exceeded
    CM->>SRV: Disconnect / Reconnect（指数退避）
    SRV-->>CM: connection accepted
    CM->>SRV: Re-establish SecureChannel
    SRV-->>CM: SecureChannel established
    CM->>SRV: CreateSession / ActivateSession
    SRV-->>CM: Session activated

    alt 原 Session 可恢复
        SUB->>SRV: TransferSubscriptions
        SRV-->>SUB: Subscription transferred
    else Session 已失效
        SUB->>SRV: CreateSubscription
        SRV-->>SUB: New SubscriptionId
        SUB->>SRV: Recreate MonitoredItems
        SRV-->>SUB: New MonitoredItemIds
    end

    SUB->>SUB: Resume Publish requests
    SRV-->>SUB: Notifications
    SUB->>PS: update values and quality
    PS->>PS: refresh timestamps / revisions
    REL->>SIM: Publish restored state（Reconnecting → Connected）
```

> `TransferSubscriptions` 不是所有重连场景都能成功：取决于原 Session、服务端保留的订阅状态、订阅有效期与服务端能力；无法恢复时必须重建订阅与监控项。重连后不能直接认为数据恢复，应先处理数据质量与新鲜度，必要时重新 Read 当前值再恢复业务计算。

---

## 4. 完整工程运行生命周期

```mermaid
flowchart TB
    START([DTSP 启动]) --> CFG[加载通信配置]
    CFG --> PS0[初始化内部 PointStore]

    PS0 --> SRVB[Server 分支]
    PS0 --> CLIB[Client 分支]

    subgraph SERVER["Server 侧"]
        SRVB --> AS[构建地址空间<br/>Object / Variable / NodeId]
        AS --> DS[绑定 DataSource]
        DS --> EP[启动 Server Endpoint]
        EP --> WAIT[等待外部客户端请求]
        WAIT --> RQ{请求类型}
        RQ -->|Read| RD[读取 PointStore]
        RQ -->|Write| WR[校验并更新 PointStore]
        RQ -->|Subscribe| MON[监控点位变化并 Publish]
        RD --> RET[返回 DataValue]
        WR --> RET2[返回 StatusCode]
        MON --> PUSH[推送 DataChangeNotification]
    end

    subgraph CLIENT["Client 侧"]
        CLIB --> CON[连接远程 Server]
        CON --> SC[安全通道与 Session]
        SC --> BR[Browse 地址空间]
        BR --> MAP[节点映射与点位注册]
        MAP --> SUBX[Read / Subscription]
        SUBX --> RECV[接收远程数据]
        RECV --> DEC[解析值 / 质量 / 时间戳]
        DEC --> UPS[更新本地 PointStore]
    end

    UPS --> BIZ[DTSP 内部业务]
    PUSH --> BIZ
    BIZ --> CHK{通信是否正常}
    CHK -->|正常| LOOP([持续运行])
    CHK -->|异常| RETRY[断线检测与状态转换<br/>退避重连 / 恢复 Session 与 Subscription]
    RETRY --> LOOP
```

---

## 5. 与 opcua-lab 当前实现的对应关系

> 上面的图是 **DTSP 目标通信架构**，不代表 opcua-lab 已全部实现。分三阶段看待：

| 模块 | 当前基础 | 后续建设方向 |
| --- | --- | --- |
| comm-config | 应用配置模型 + 加载 + 校验（连接、安全、启动、项目） | — |
| comm-points | 点位配置：points.toml 模型、加载与校验（点位/对象、Methods、Events、Views、自定义类型、History） | — |
| comm-simulation | 模拟与静态数据源实现（SimulationSource / StaticSource） | 更多数据源按需新增独立 crate |
| comm-core | PointStore、Point Metadata、`ExternalIdentity` / `RemotePointMapping` | 远程点位身份的持久化；跨协议注册表 |
| comm-opcua / server | 地址空间、权限、安全、诊断、热重载、推送式数据源（`server/` 9 个模块文件 + 集成测试） | 更细粒度的热更新（不重建 UA_Server）；多数据源并行注入 |
| comm-opcua / data_source | 读写桥接、质量与时间戳映射；`PointValueSource` 推送入口；服务端按点位/数据源/全局阈值以本地单调接收时间判定陈旧（`FreshnessPolicy` + 共享策略表，Read/Subscription 生效） | 断线期间 Bad/Stale 语义细化；高频源批量合并 |
| comm-opcua / client | 连接、浏览、批量读写、映射订阅、`GetEndpoints`、局域网扫描、mDNS 浏览（`client/` 7 个文件）、LDS 查询与注册（`lds.rs`） | — |
| Subscription | `SubscriptionOptions` 全参数暴露、`start_mapped`、`modify_intervals`、`modify_deadband`/`modify_item_deadband`（运行期改/清 DataChangeFilter 与失败回滚）、运行中诊断统计 | 项目级显式跨会话 `TransferSubscriptions` 入口已移除（由 async-opcua 内部会话重激活处理）；`ModifyMonitoredItems` 不刷新 EURange，非 Percent 创建后切 Percent 受上游限制 |
| reliability | 状态机、心跳、退避重连（`managed.rs` + `client/run.rs`） | 重连期间的写入队列策略 |
| Communication Router | **未实现** | 多协议统一数据路由 |
| Point Registry | 映射表基座已下沉到 `comm-core::PointRegistry` | 元数据/当前值/持久化、跨协议接线 |
| Diagnostics | `server/diagnostics.rs`（8 个指标节点：会话/运行时长/点位数/仿真更新/外部写入/写入拒绝/方法调用与方法拒绝/事件触发）+ `client/diagnostics.rs` 统一读取口径 | 审计日志仍为文本，未并入指标快照 |

**四个概念不能混为一谈**

| 组件 | 职责 |
| --- | --- |
| opcua-server | 向外部系统提供 DTSP 数据 |
| opcua-client | 从外部系统获取数据 |
| PointStore | 管理内部点位数据 |
| comm-opcua | 负责 OPC UA 协议与内部数据之间的转换 |

---

## 6. 远程点位映射设计（独立身份）

远程点位与本地点位必须有**独立身份标识**，不能直接把外部 NodeId 当作内部点位 ID：

- 不同 Server 可能存在相同 NodeId；
- Server 的 Namespace 索引可能变化；
- 一个本地业务点位可能关联不同来源的数据；
- 未来接入 MQTT、Modbus 等也需统一映射。

```text
DTSP 本地点位
  local_id: process.temperature
  value: 35.0

外部 OPC UA 节点
  endpoint: opc.tcp://192.168.1.100:4840
  namespace_uri: urn:factory:line1
  node_identifier: Temperature

映射关系
  local_id  ↔  remote_endpoint + remote_namespace_uri + remote_node_id
```

当前 OPC UA 侧已经按上面的思路落地（见 `comm-core/src/identity/` 与 `comm-opcua/src/node_mapping.rs`）：

- `ExternalIdentity`：`endpoint` + 可选 `namespace_uri` + 规范化 `identifier`；
- `RemotePointMapping`：`local_id` ↔ `ExternalIdentity`；
- `PointRegistry`：双向索引（已下沉到 `comm-core`），插入时拒绝“一个外部节点映射到两个点位”和“一个点位映射到两个外部节点”；
- `SubscriptionSession::start_mapped`：只传 NodeId，由映射表反查本地点位，未映射直接报错。

**跨协议 Point Registry 只完成了基座**：映射表已下沉到 `comm-core::PointRegistry`，可供各协议复用；数据类型、当前值、质量码、时间戳等元数据、跨 MQTT / Modbus 的实际接线、以及映射表持久化仍未做。当前映射表只活在进程内存里，随会话重建。

---

## 7. 这些图在 PPT 中的落地情况

本文档最初是讲师用幻灯片《OPC UA 通信协议与 opcua-lab 实现》第二部分的底稿。该幻灯片已定稿（32 页），本节的图对应关系保留作追溯：

| PPT 位置 | 使用图 | 目的 |
| --- | --- | --- |
| 工程使用开篇 | 总体架构图 | 建立整体认识 |
| Server 工程使用 | Server 启动时序图 | 理解数据如何发布 |
| Server 数据交互 | Server 读写订阅时序图 | 理解数据如何流动 |
| Client 工程使用 | Client 连接与浏览时序图 | 理解如何接入外部设备 |
| Client 数据接入 | Client 订阅映射时序图 | 理解外部数据如何进入 DTSP |
| 可靠性设计 | 重连恢复时序图 | 理解工业通信异常处理 |
| 工程总结 | 生命周期流程图 | 串联整个工程 |

落地的页以七步连接路线为骨架（发现 → 端点 → 证书 → 会话 → 定位 → 通讯 → 重连），对应关系见 [OPC-UA-客户端连接路线-工程使用说明.md](./OPC-UA-客户端连接路线-工程使用说明.md)。

核心建议不变：先把这套架构确立为 DTSP 的 OPC UA 目标架构，再逐步对照 opcua-lab 实现；学习时不停留在 `AsyncClient`、`ServerBuilder`、`Browse`、`Read` 等 API 表面，而要理解每个 API 在工业通信系统中的职责。

---

## 8. 协议表述校正清单（重构 PPT 时一并处理）

| 现有表述 | 准确说法 |
| --- | --- |
| UA 与 DA「编码层没区别」 | 骨架相似、语义不同：都走类型化字节流，但 UA 用 NodeId / DataType 描述类型，支持结构体、枚举、自定义类型，内置 StatusCode 与时间戳；DA 只有 VARTYPE + VARIANT |
| 把「MethodType」当节点类 | 标准 NodeClass 只有 8 种：Object / Variable / Method / ObjectType / VariableType / ReferenceType / DataType / View，**没有 MethodType**；Method 是 NodeClass = Method 的节点，调用走 Call 服务 |
| 服务器发现是必经步骤 | 非必需：已知地址可静态直连，`FindServers` 只在「不知道有哪些服务器」时使用 |

---

## 9. 当前的剩余事项

原先列的三步（固化“工程使用总纲”与“生命周期图”、做 PPT 页级映射、把架构落成 Rust 模块设计）前两步已随幻灯片定稿完成，第三步在 `opcua-lab` 中已落地（`comm-core` / `comm-opcua` 分离 + 模块拆分，见 [Rust-Workspace-迁移对照表.md](./Rust-Workspace-迁移对照表.md)）。

现在这套设计真正缺的是：

1. **L3 通信管理层**：`Connection Manager` / `Communication Router` 还没有独立模块，目前由 `client/run.rs`、`managed.rs` 各自承担一部分编排；
2. **跨协议 Point Registry**：映射表基座已在 `comm-core`，但只覆盖映射关系，元数据/当前值与持久化未做；
3. **服务器发现**：`GetEndpoints`、局域网探测、mDNS 与 LDS（`FindServers` / `FindServersOnNetwork` 查询、`RegisterServer` 周期注册/注销）均已实现；标准 LDS 由独立进程 `apps/opcua-lds`（`config/lds.toml`，协议服务在 `crates/comm-opcua/src/discovery_server/`，基于 async-opcua 公开类型）提供，Server 通过 `LdsRegistration` 自动注册/注销，Client TUI 按 `l` 查询。mDNS 基于 `mdns-sd` 实现：Server 启动时为 `discovery.mdns.enabled` 的连接注册 `_opcua-tcp._tcp.local.`（句柄挂 `RunningServer`，Drop/停服时注销），Client TUI 按 `m` 浏览并逐台 `GetEndpoints`；多播被容器/防火墙拦截时失败只打日志，可改用独立 LDS 或局域网扫描。
