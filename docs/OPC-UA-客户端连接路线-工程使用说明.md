# OPC UA 客户端连接服务器：工程使用说明

本文回答一个问题：**一个 OPC UA 客户端从零到稳定取数，具体要走哪几步、每步在协议层发生什么、在本工程里对应哪段代码、哪里最容易失败。**

七步骨架参考知乎《OPC UA 客户端连接服务器全过程》一文的分解（发现 → 选 Endpoint → 安全策略 → 建连 → 找 Node → 数据通讯 → 重连），但做了三件事：

- 补齐每一步的**协议服务名与判据**（文章只给了步骤名）；
- 把每一步映射到 `opcua-lab` 的**真实接口**，可照着改配置或改代码；
- 校正文章里几处会误导工程判断的表述（见第 8 节）。

配套阅读：`docs/OPC-UA-工程架构与通信流程设计.md`（本工程的六层结构与全部时序图）。

---

## 1. 先建立一个整体图景

```mermaid
flowchart LR
    subgraph Field["现场层"]
        PLC["PLC / DCS / 仪表"]
        BUS["RS232/485 · 以太网 · CAN"]
    end

    subgraph Server["OPC UA Server"]
        ADDR["地址空间<br/>Objects / Variables"]
        SVC["服务端<br/>Browse · Read · Write · Subscribe"]
    end

    subgraph Client["OPC UA Client"]
        SESS["会话<br/>Session"]
        MAP["点位映射<br/>local_id ↔ NodeId"]
    end

    PLC --> BUS --> SVC
    SVC --- ADDR
    SESS -- "UA TCP（opc.tcp://host:port）" --> SVC
    MAP --- SESS
```

三个角色各自负责什么，是理解后面七步的前提：

| 角色 | 职责 | 关键认知 |
| --- | --- | --- |
| 现场设备 | 产生过程数据，用各自的总线/协议（Profinet、Modbus、CANopen 等）对外暴露 | 与 OPC UA 无关，由 Server 侧适配 |
| OPC UA Server | 把设备点位**翻译成地址空间里的节点**，并提供浏览/读/写/订阅 | 一个 URL 可对应多个 Endpoint；点位是否存在、可读可写由服务端决定 |
| OPC UA Client | 建会话、浏览命名空间、读写与订阅选定节点 | **客户端不"猜"节点，所有 NodeId 必须来自浏览或配置** |

一句话：**Server 决定"有什么"，Client 决定"取哪些"，中间靠 NodeId 对齐。** 七步流程本质上就是这句话的展开。

---

## 2. 跑通前置：本工程的最小启动路径

在讲协议步骤之前，先把可运行环境立起来，否则每一步都无法验证。

```bash
# 1. 生成本地开发证书（config/pki 不入库，首次必须执行）
./scripts/gen-dev-certs.sh

# 2. 启动 Server（默认 8840；8841 第二个实例另起一个进程：--profile secure_8841）
cargo run -p opcua-server

# 3. 另开终端启动 Client
cargo run -p opcua-client

# 也可以直接看界面
cargo run -p opcua-server-tui
cargo run -p opcua-client-tui -- --connection opcua-client-secondary
```

三份配置各自管一件事：

| 文件 | 管什么 | 关键字段 |
| --- | --- | --- |
| `config/server_8840.toml` / `server_8841.toml` + `config/server_common.toml` | Server 的 endpoint、安全策略、用户与角色 | 实例文件写 `endpoint`/`certificate`；公共配置 `[defaults.opcua]` 写 `namespace_uri`、`security_policy`、`security_mode`、`security.users` |
| `config/client.toml` | Client 连哪个 endpoint、用什么身份、订阅参数 | `endpoint`、`namespace_uri`、`subscription`、`reliability` |
| `config/points.toml` | 点表：有哪些点位、类型、初值、读写权限 | `id`、`parent`、`data_type`、`access`、`limits`、`simulation` |

**校验顺序**（工程里已经内置，改配置后必须过）：`validate_config` → `validate_points`。点位 `id` 重复、`parent` 指向不存在的对象、`data_type` 与 `initial_value` 不匹配，都在这一步被拦下，不会等到连接时才炸。

---

## 3. 七步连接路线

### 步骤一：发现可用的服务器

**协议上发生什么**

- `FindServers`：向一个已知的 Discovery Server 查询"这片网络里有哪些 Server"，返回 application name、application URI、discovery URL。
- `GetEndpoints`：对**某一个** Server 的 endpoint URL 调用，返回它支持的全部 Endpoint 描述（安全策略、安全模式、证书、用户令牌类型）。

**工程上要理解的一点**：`FindServers` 不是直连的必经步骤。绝大多数工程场景（包括本工程）是**运维知道地址，直接配 endpoint**，跳过发现。发现服务主要用于"客户端不知道服务器在哪"的现场调试，或者 UA 网关类的产品。

**本工程对应**

本工程**没有实现独立发现器**，endpoint 直接来自配置：

```toml
[connections.opcua]
endpoint = "opc.tcp://127.0.0.1:8840"
```

这是刻意的：DTSP 的拓扑是确定的（上位系统连已知的现场 Server），自动发现会引入"连到了不该连的服务器"的风险，且发现结果不可审计。

标准 LDS 由独立进程 **`opcua-lds`** 提供（`config/lds.toml`，默认 `opc.tcp://127.0.0.1:4840`，SecurityPolicy None / 匿名）：业务 Server 在 `discovery.lds.enabled = true` 时自动周期注册、停服注销，UaExpert 等客户端可通过它发现 Server。async-opcua 0.20.1 不提供内嵌 LDS Server，`lds_server.enabled` 保持 `false`（开启会被启动预检拒绝）。本工程的 Client 默认仍按 `client.toml` 的 endpoint 直连；需要目录发现时在 Client TUI 按 `l` 查询 `discovery.lds.url`。

**判据**：`opc.tcp://` 前缀必填，端口缺省 4840（本工程开发环境用 8840/8841 避开标准端口冲突）。这项校验在 `comm-config/src/validator.rs` 的 `validate_config()` 里，不合法直接 `bail`，启动阶段就会失败。

---

### 步骤二：选择合适的 Endpoint

**协议上发生什么**

一个 `opc.tcp://host:port` 背后往往是**一组** Endpoint。同一个 URL 会因为安全策略 × 安全模式的组合，返回多条记录，例如：

| securityPolicyUri | securityMode | 含义 |
| --- | --- | --- |
| `None` | `None` | 明文，无签名无加密，仅调试 |
| `Basic256Sha256` | `Sign` | 签名防篡改，不加密（数据仍可被看到） |
| `Basic256Sha256` | `SignAndEncrypt` | 签名 + 加密，生产环境标准选择 |
| `Aes128_Sha256_RsaOaep` | `SignAndEncrypt` | 更老的加密套件，兼容旧设备时才用 |

**选 Endpoint 其实是选三件事**：安全策略、安全模式、用户令牌类型（匿名 / 用户名密码 / 证书）。

**本工程对应**

配置里 `security_policy` + `security_mode` 两个字段就是对 Endpoint 的选择，不需要自己遍历 `GetEndpoints` 挑：

```toml
security_policy = "Basic256Sha256"
security_mode = "SignAndEncrypt"
```

`SecuritySettings::from_config()` 把配置翻译成连接参数，`connect_checked()` 用这组参数建连。所以"选错 Endpoint"在本工程表现为**建连阶段的 `BadSecurityPolicyRejected`**，而不是连接成功后发现数据不对。

**常见误判**：以为 `Sign` 就等于"安全"。`Sign` 只保证完整性，不保证机密性——工艺参数（温度、配方）在链路上仍是明文。生产环境一律 `SignAndEncrypt`。

---

### 步骤三：处理安全策略与证书

这是七步里**最容易卡住的一步**，也是文章讲得最细的一步。核心事实：OPC UA 的信任是**双向**的，两端都必须能沿着证书链走到一个自己认可的根 CA；至于“首次连接要不要人工介入”，取决于信任是怎么引导的——本工程用脚本把同一份根 CA 预置到两端，所以不需要人工介入。

**协议上发生什么（首次连接）**

```mermaid
sequenceDiagram
    participant C as Client
    participant S as Server
    C->>S: 建立 SecureChannel（携带 Client 证书）
    S->>S: 用 trust_list 里的根 CA 校验证书链与有效期
    alt 校验不通过
        S-->>C: BadCertificateUntrusted / BadSecurityChecksFailed
        Note over S: 会话不建立，证书不会被自动写盘
    end
    S-->>C: 返回 Server 证书（同一 SecureChannel）
    C->>C: 用本地 trust_list 里的根 CA 校验 Server 证书
    alt 校验不通过
        C->>C: 报证书不可信，连接中止
    end
    C->>S: 双向信任后 SecureChannel 建立成功
```

**一个常见误解要澄清**：UA 标准里的 PKI 目录布局（`certs/`、`private/`、`rejected/`、`crl/`）是**部分商用栈的实现方式**，不是协议强制。`rejected/` 那套“协议栈自动落盘、运维手工挪进信任目录”的流程，本工程**默认不启用，但已支持**：在服务端 `[connections.opcua.security]` 里配置 `rejected_dir` 即可，校验失败时按 `CN[指纹].der` 落盘，详见 `docs/安全配置与多实例.md` 第 6 条。

**本工程的实际证书布局**

`./scripts/gen-dev-certs.sh` 创建 CA 与信任目录：客户端 `trust-client/` 放根 CA（校验服务端链）；服务端 `trust-server/` 放根 CA + 客户端叶子证书（async-opcua 服务端按叶子指纹匹配）：

```text
config/pki/
├── ca/            ca.key + ca.der（本地根 CA，只用于签发开发证书）
├── server.der     server.key   服务端证书与私钥
├── client.der     client.key   客户端证书与私钥
├── trust-server/  服务端信任目录（根 CA + 客户端叶子证书；仅放 CA 不放行）
└── trust-client/  客户端信任目录（根 CA）
```

| 目录 / 文件 | 作用 | 由谁维护 |
| --- | --- | --- |
| `config/pki/ca/` | 本地根 CA（开发用），签发两端证书 | `gen-dev-certs.sh` |
| `config/pki/*.der` / `*.key` | 本端证书与私钥 | `gen-dev-certs.sh`，也可用 `rotate-server-cert.sh` 换 |
| `config/pki/trust-server/` | 服务端信任列表：客户端叶子证书必需，根 CA 可同时保留作审计 | 首次由脚本预置；被拒后可用 `--trust` 或安全页同时写入叶子与 CA |
| `config/pki/trust-client/` | 客户端信任列表，内容是服务端的根 CA | 首次由脚本预置 |

**所以首次连接不需要任何人工迁移证书**：脚本跑完即可连上。接入**第三方 Server / 真实 PLC**时：

- 让本工程 Client 信任外部 Server → 把对方根 CA 的 DER 放进 `config/pki/trust-client/`，客户端在下一轮重连时重新读盘，无需重启；
- 让本工程 Server 信任外部 Client → 把客户端叶子证书（以及可选的签发 CA）放进 `config/pki/trust-server/`，或用 `opcua-server --trust` / Server TUI 安全页 `t` 同时写入叶子与 CA，然后**重启 Server** 生效；当前无服务端证书/信任热重载。

客户端读取 `trust_list` 目录里的 DER 做链校验；`SecurityFileWatcher` 在运行中检测证书/私钥/信任目录变化后主动断开重连，下一轮建连重新读盘。

**配置项对照**（`[connections.opcua.security]`）

| 配置项 | 作用 | 生产建议 |
| --- | --- | --- |
| `certificate` / `private_key` | 本端证书与私钥，**必须是 DER**（PEM 会被拒绝，用 `openssl x509 -outform der` 转换） | 私钥权限收紧，禁止入库；`config/pki` 不入 git |
| `certificate_groups` / `active_certificate_group` | 客户端多证书组；每组一对证书/私钥，配置后优先于单证书字段，缺省启用第一组 | 多环境/多身份切换时使用；TUI 证书页 `[` / `]` 切换并写回 |
| `trust_list` | 信任目录：客户端放服务端根 CA；服务端按叶子指纹匹配，需放客户端叶子证书（可同时放 CA） | 服务端不要只放 CA；`--trust`/安全页会同时写入叶子与 CA |
| `crl_list` | 服务端专用：DER CRL 目录（当前 async-opcua 0.20.1 无校验注入点，不生效） | 有吊销需求时不能仅依赖本配置 |
| `accept_all` | 跳过客户端证书链校验 | **仅实验环境**。启用安全策略但没配 `trust_list` 时，启动会直接报错并要求显式设 `accept_all = true`；它不会“告警后放行” |
| `username` / `password` | 单用户凭据，**兼容旧配置，角色固定为 `admin`** | 生产环境改用 `users` 显式分配 `role` |

服务端证书/私钥/信任目录变更**需重启 Server 生效**（async-opcua 0.20.1 无运行时热轮换接口）；`rotate-server-cert.sh` 与 Server TUI 安全页 `R` 都会备份旧文件并提示重启。重启期间现有客户端会话与订阅会中断，客户端按重连流程恢复。

---

### 步骤四：建立正式连接

**协议上发生什么**

SecureChannel 通了不等于能用，还要建会话：

1. `CreateSession`：提交 application URI、会话名、超时、客户端证书；服务端返回 `SessionId`、`AuthenticationToken`、服务端支持的会话参数。
2. `ActivateSession`：提交用户令牌（匿名 / 用户名密码 / 证书），完成身份绑定。**这一步才决定"你能读什么"**。
3. 之后所有请求都带 `AuthenticationToken`。

会话是**有状态**的：`RevisedSessionTimeout` 决定服务端多久没收到请求就销毁会话。长连接必须有 keep-alive 流量，否则会话被服务端单方面回收，客户端还"以为"自己连着。

**本工程对应**

```rust
// security 由配置构建，不是 Default：缺证书 / 策略与模式不匹配都会在 from_config 报错
let security = SecuritySettings::from_config(&connection.opcua)?;
let client = connect_checked(endpoint, settings.connect_timeout, &security).await?;
```

- 建连超时：`[connections.opcua.reliability] connect_timeout_ms`（缺省 5000）。
- 身份：`security.username` / `password`（单用户）或 `security.users`（服务端多用户 + 角色）。
- **保活是自己做的**：`client/run.rs` 周期读 Server 标准节点 **`i=2259`（ServerState）**，连续失败达到 `max_heartbeat_failures`（缺省 2）先降级并进入恢复窗口，超过 `session_recovery_ms`（缺省 5s）仍未恢复才判定会话丢失。`i=2255`（NamespaceArray）只用于解析命名空间索引，不再承担心跳。

为什么用心跳而不是等订阅报错：订阅在链路半开（TCP 还在、对端已死）时**不会报错**，只会停止推送。只靠"没数据"判断断线，延迟不可控。这也是步骤七的伏笔。

---

### 步骤五：查找并定位 Node

**协议上发生什么**

- `Browse`：从某个节点出发，沿引用（`Organizes`、`HasComponent`）遍历子节点，返回 `BrowseName`、`NodeClass`、`TypeDefinition`。
- 定位一个点位最终要落到 **NodeId**，四种标识符形式：

| 形式 | 例子 | 说明 |
| --- | --- | --- |
| 数字 | `ns=2;i=1001` | 最常用，紧凑 |
| 字符串 | `ns=2;s=Process.Temperature` | 可读性好，但**可能含 `;`**，解析要按类型分支 |
| GUID | `ns=2;g=...` | 全局唯一，适合跨系统对齐 |
| 字节串 | `ns=2;b=...` | 少见 |

**最容易错的一点：`ns=` 后面是命名空间索引，不是命名空间 URI。**

索引由服务端 `NamespaceArray`（`i=2255`）里的位置决定，**同一套设备换个 Server 版本、重排一次命名空间，索引就会变**。所以工程上**必须持久化 URI，运行时把 URI 解析成索引**，绝不能把 `ns=2` 存进数据库。

**本工程对应**

```rust
resolve_namespace(client, "urn:dtsp:opcua:lab").await?   // 读 2255，得到 u16 索引
browse_objects(client, ns).await?                       // 返回 HashMap<层级路径, NodeId>
browse_tree(client, ns).await?                          // 完整树，带 NodeClass / data_type / access_level
```

点位身份的落法是 `node_mapping.rs`：

```rust
NodeMapper::new(endpoint, namespace_uri, ns)   // NodeId → ExternalIdentity{endpoint, uri, identifier}
mapping.insert(mapper.mapping("Temperature", &node_id)?)?   // local_id ↔ 外部身份，双向表
```

三个工程约束，都是踩过的坑：

1. **不用 `NodeId::to_string()` 做主键**：它走 `UA_NodeId_print`，ns≠0 时带 `ns=N;` 前缀，而字符串标识符本身就可能含 `;`，会切错。
2. **映射冲突直接报错**：一个点位映到两个节点、两个点位映到同一节点，`insert` 拒绝且不改已有内容——宁可起不来，也不要"值写到错误点位"。
3. **订阅只传 NodeId**：`start_mapped` 在建监控项**之前**把每个 NodeId 反查成 `local_id`，回调里不再查表，也不需要持有映射表的 `Arc`。

---

### 步骤六：数据通讯

文章按"一次性 / 批量 / 实时 / 无人工"把访问方式分成了四类，这个分法是对的，但**判据需要改写**（文章的表述有误导，见第 8 节）。工程上按"频率 × 数据量 × 实时性"三轴选：

| 方式 | 协议调用 | 适用 | 代价 | 本工程接口 |
| --- | --- | --- | --- | --- |
| 单点读 | `Read` | 调试、低频查询、一次性取值 | 每次一个往返 | `read_typed_value` |
| 批量读 | `Read`（多 NodeId 数组） | 低频轮询一批点位 | 一个往返取 N 个值 | `read_values(&[BatchReadItem])` |
| 写 | `Write` | 下发设定值、开关命令 | 需服务端授予写权限 | `write_typed_value` / `write_values` |
| 订阅 | `CreateSubscription` + `CreateMonitoredItems` + `Publish` | **高频、需变化通知**的点位 | 服务端持续采样，有 CPU/带宽开销 | `SubscriptionSession::start_mapped` |
| 方法调用 | `Call` | 需要服务端执行业务逻辑（配方切换、批量下装） | 依赖服务端实现，跨厂商支持不一 | **本工程未接入** |

**轮询 vs 订阅的判断依据**（这条要背下来）：

- 采样间隔 **> 1 s** 且点位少 → 轮询。实现简单，不占服务端订阅资源。
- 采样间隔 **≤ 1 s** 或需要"变化即通知" → 订阅。轮询在这个频率下会把链路和服务端都拖垮。
- 点位数量大（几百上千）→ 订阅 + 合理 `queue_size`，或分多个 Subscription；单订阅塞几千个监控项会有发布报文过大和内涝问题。

**本工程订阅参数**（`[connections.opcua.subscription]`）：

| 参数 | 缺省 | 影响 |
| --- | --- | --- |
| `publishing_interval_ms` | 500 | 服务端向客户端推报文的周期；越小越实时，越费带宽 |
| `sampling_interval_ms` | 跟随发布 | 服务端采样周期；**小于发布周期不会更实时**，只增加服务端负担 |
| `deadband` | 关闭 | 数值型标量点位的死区阈值；变化未超过该值不上报，状态码变化仍上报。数组/Boolean/String 自动跳过 |
| `deadband_type` | `absolute` | 死区类型：`absolute` 按绝对差值；`percent` 按点位 `EURange` 的 0–100 百分比（缺少有效 `EURange` 的数值点位自动回退为无过滤器） |
| `queue_size` | 1 | 单个监控项的缓存深度；丢数就靠它 |
| `discard_oldest` | true | 队列满时丢最旧（保留最新值，适合过程量） |
| `lifetime_count` | 10000 | 多少次发布无订阅者应答后销毁订阅 |
| `max_keep_alive_count` | 10 | 无数据时多少个发布周期发一次 KeepAlive；太小浪费带宽，太大不利于判活 |

写操作还有一个工程约束：**服务端拒绝 ≠ 客户端出错**。`access = "read_only"` 的点位、超出 `limits` 区间、角色无 `write_roles` 权限，都会返回 `BadNotWritable` / `BadOutOfRange` / `BadUserAccessDenied`，客户端要能区分"链路问题"和"业务拒绝"。

---

### 步骤七：断线重连

**为什么必须自己实现**

OPC UA 协议**不保证**客户端知道连接已断：

- TCP 半开：对端进程崩了但网络还在，socket 不报错，`Publish` 只是不再返回数据；
- 会话被服务端单方面销毁（`RevisedSessionTimeout` 到期）：客户端手里的 `AuthenticationToken` 瞬间失效；
- 订阅在链路中断时**不产生错误事件**，只是停止推送。

所以"没数据"不能当"还在连"。工程上必须有一个**独立的活性判据 + 明确的重连状态机**。

**本工程对应**

```mermaid
stateDiagram-v2
    [*] --> Idle
    Idle --> Connecting: 启动
    Connecting --> Connected: 建连成功
    Connecting --> Backoff: 失败
    Connected --> Backoff: 心跳连续失败 / 通道关闭
    Backoff --> Connecting: 退避到期
    Connected --> Stopped: Ctrl-C
    Backoff --> Stopped: Ctrl-C
```

- 活性判据：心跳读 `i=2259`（ServerState），连续 `max_heartbeat_failures` 次失败 → 进入恢复窗口。**不依赖业务数据到达**。
- 退避：`RetryPolicy` 指数退避，`initial_delay` 1 s、`multiplier` 2、`max_delay` 30 s，封顶避免雪崩式重连。
- 状态事件：进入恢复窗口发 `Recovering`（数据仍标 Bad）；窗口失败发 `Disconnected` 并退避；恢复成功补发 `Connected`。
- 事件：`run_managed_connection` 对外发 `ConnectionEvent`，TUI 与上层据此更新状态显示。
- **配置错误不重连**：配置里的点位在服务端找不到时返回 `SessionOutcome::Fatal`，直接结束而不是无限重试——重连解决不了"点表配错"。

**可靠性参数**（`[connections.opcua.reliability]`，缺省值即仓库默认）：

| 参数 | 缺省 | 作用 |
| --- | --- | --- |
| `connect_timeout_ms` | 5000 | 单次建连的超时 |
| `probe_timeout_ms` | 4000 | 连接后探测（读 2259 ServerState）的超时 |
| `heartbeat_interval_ms` | 3000 | 心跳周期 |
| `heartbeat_timeout_ms` | 2000 | 单次心跳的超时 |
| `max_heartbeat_failures` | 2 | 连续失败多少次进入恢复窗口 |
| `session_recovery_ms` | 5000 | 恢复窗口：等底层重连并重激活原会话 |

按默认值算，从链路坏掉到进入恢复窗口最多约 3 s × 2 次 + 2 s 超时 ≈ 8 s。窗口内客户端对象不销毁：open62541 自己重连后发 `ActivateSession` 复用原会话，服务端订阅与本地监控项都保留，链路恢复后不会出现重新订阅的数据空窗。窗口到期仍未恢复才退避重建。

一个容易忽略的细节：**会话真的失效后必须重新建订阅、重新建映射**，因为 `SessionId`、`SubscriptionId` 和命名空间索引都可能作废。`run_connected_session` 只在恢复窗口失败后才完整执行一次 `initialize_session`（解析命名空间 → 浏览 → 建映射 → 建订阅），避免旧 ID 泄漏到新会话；窗口内恢复则沿用原会话，不重建。

---

## 4. 一次完整连接的时序（把七步串起来）

```mermaid
sequenceDiagram
    participant C as Client
    participant S as Server
    Note over C: 步骤一/二：endpoint + security_policy 来自配置
    C->>S: 建立 TCP（opc.tcp://127.0.0.1:8840）
    C->>S: SecureChannel + Client 证书
    S-->>C: BadCertificateUntrusted（客户端叶子证书不在 trust-server）
    Note over C,S: 用 --trust/安全页写入叶子+CA 后重启 Server 再重连
    C->>S: CreateSession
    S-->>C: SessionId + AuthenticationToken
    C->>S: ActivateSession（operator / 密码）
    S-->>C: 会话激活
    Note over C: 步骤五：GetNamespaceArray(2255) → ns 索引
    C->>S: Browse（Objects 下逐层）
    S-->>C: BrowseName + NodeId
    Note over C: 建 local_id ↔ NodeId 映射
    C->>S: CreateSubscription
    C->>S: CreateMonitoredItems（NodeId 数组）
    S-->>C: Publish（按 publishing_interval 持续推送）
    Note over C: 步骤七：心跳读 2259（ServerState），连续失败 → 恢复窗口（会话重激活）→ 失败再退避重连
```

---

## 5. 配置项速查（改这几个就够）

| 你想做的事 | 改哪里 | 注意 |
| --- | --- | --- |
| 连另一台 Server | `client.toml` 的 `endpoint` | 端口要与对应实例配置一致（8840 / 8841 / 8850） |
| 换命名空间 | `namespace_uri` | 不要写 `ns=` 索引 |
| 关掉加密做调试 | `security_policy = "None"` + `security_mode = "None"` | 仅内网实验 |
| 证书校验不通过 | 见步骤三：开发环境重跑 `gen-dev-certs.sh`；客户端信任放根 CA 到 `trust-client/`，服务端信任放客户端叶子证书（可加 CA）到 `trust-server/` 并重启 Server | 不要用 `accept_all` 长期顶替 |
| 数据更新太慢 | 先调 `sampling_interval_ms`，再调 `publishing_interval_ms` | 采样小于发布没有意义 |
| 频繁误判断线 | 放宽 `max_heartbeat_failures` / 拉长 `heartbeat_timeout_ms` | 先确认网络抖动，不要靠重连掩盖 |
| 写入被拒 | 查 `points.toml` 的 `access`、`limits`、`write_roles` | 业务拒绝是设计而非故障 |
| 新增点位 | `points.toml` 加 `[[points]]` | 当前 async-opcua 迁移版需重启 Server 生效（仅历史字段、陈旧阈值与纯 DTSP 映射自动热更新） |
| 重启后跳过首次点位发现 | `client.toml` 的 `[connections.opcua] mapping_cache_path = "cache/client_mapping.json"` | 缓存 `point.id→NodeId`，启动加载、发现后写回；复用前仍按新 ns 索引重映射并批量校验有效性，文件缺失/损坏自动回退重新发现；多实例各配独立路径 |
| 让其他客户端发现本机 Server | Server 配置的 `[connections.opcua.lds_server]`（安全档公共项在 `server_common.toml` 的 `[defaults.opcua.lds_server]`，单实例覆盖写进 `server_8840.toml`） | 独立端口，不能与 `endpoint` 相同；配了 `discovery.lds` 则不再自动注入 |

---

## 6. 常见故障对照表

| 现象 / 状态码 | 最可能的原因 | 处理 |
| --- | --- | --- |
| `BadCertificateUntrusted` | 对端证书不被本端信任目录认可（服务端按客户端叶子指纹匹配，仅 CA 不够） | 客户端信任服务端：把根 CA 放进 `config/pki/trust-client/`；服务端信任客户端：把客户端叶子证书（可同时放 CA）放进 `config/pki/trust-server/` 或用 `--trust`/安全页提升，重启 Server 后重连 |
| `BadSecurityPolicyRejected` | 客户端策略与服务端 Endpoint 不匹配 | 对齐 `security_policy` 与 `mode` |
| `BadCertificateTimeInvalid` / `BadCertificateExpired` | 证书过期或设备时间不准 | 校时 + 重签 |
| `BadIdentityTokenRejected` | 用户名密码错 / 服务端未启用该用户 | 核对 `security.users` 与 `role` |
| `BadUserAccessDenied` | 角色无读/写权限 | 查 `points.toml` 的 `read_roles` / `write_roles` |
| `BadTimeout` | 网络慢或超时设置过小 | 调 `connect_timeout_ms` / `probe_timeout_ms` |
| 连上了但读不到数据 | 订阅建立失败或点位未映射 | 查 `start_mapped` 的解析报错，不要静默降级 |
| `BadNodeIdUnknown` | NodeId 不存在 / 命名空间索引变了 | 重新 `resolve_namespace`，确认 URI→索引 |
| `BadNotWritable` | 点位只读 | 改 `access = "read_write"`（需 Service 端配合） |
| `BadOutOfRange` | 写入值超出 `limits` | 核对工艺限值，不要放宽上限了事 |
| 长时间无数据但无错误 | 链路半开，会话被回收 | 依赖心跳判活，主动重连 |
| 重连后数据错位 | 复用了旧的 SubscriptionId / NodeId 映射 | 每轮重连重建映射与订阅 |

---

## 7. 七步与代码的对应表

| 步骤 | 协议动作 | 本工程实现位置 |
| --- | --- | --- |
| 一 发现 | `FindServers`（`lds.rs`，async-opcua Client；独立 `opcua-lds` 提供标准 LDS）/ `GetEndpoints` / 局域网扫描 / mDNS | `lds.rs`、`client/discovery.rs`、`client/scan.rs`、`mdns.rs`、`discovery_server/`、`apps/opcua-lds`；静态地址仍可直接配置 |
| 二 选 Endpoint | `GetEndpoints` + 安全策略/模式筛选 | `client/discovery.rs`、`SecuritySettings::from_config` |
| 三 证书 | SecureChannel 双向信任 | `security.rs`、`security/trust.rs`、`scripts/gen-dev-certs.sh`、`scripts/rotate-server-cert.sh`（服务端材料变更重启生效） |
| 四 建连 | `CreateSession` / `ActivateSession` | `client/connection.rs::connect_checked`（建连后读 `i=2259` ServerState 探测一次）、`client/run.rs::heartbeat_loop`（持续判活） |
| 五 找 Node | `GetNamespaceArray` / `Browse` | `resolve_namespace`、`browse_objects`、`browse_tree`、`node_mapping.rs` |
| 六 通讯 | `Read` / `Write` / `Subscribe` / `Call` | `client/read.rs`、`client/write.rs`、`client/subscription.rs::start_mapped`；`Call` 未接入 |
| 七 重连 | 自建状态机 | `reliability.rs`、`managed.rs`、`client/run.rs` |

---

## 8. 与参考文章的差异：三处需要校正的表述

工程文档不能照抄，以下三处如果直接沿用会影响判断：

1. **"对于少量数据的循环访问（循环间隔最长约为 5 秒），请使用订阅"** —— 因果反了。订阅适合**高频、需要变化通知**的场景；低频（秒级以上）轮询反而更省资源。正确的判据是"采样间隔 ≤ 1 s 或需要变化即通知 → 订阅"，不是"少量数据 → 订阅"。
2. **`RegisteredRead` / `RegisteredWrite`** —— 这是部分服务端提供的**优化特性**（先注册 NodeId 拿注册 ID，后续只发 ID 数组），不是 OPC UA 的标准必选服务，跨厂商支持差异很大（文中也提到 S7-1200 不支持）。工程上应默认用标准 `Read`/`Write` 批量接口，把 Registered 当作可选的性能优化，且必须做能力探测。
3. **"方法（methord）"** —— 拼写应为 `Method`，且它是**地址空间里的一个节点类型**（`NodeClass::Method`），不是"函数调用"这个动作本身；调用动作是 `Call` 服务。另外文中"如果持续的数据传输，并且没有手工参与，请使用这种方式"的表述把 Method 与订阅混为一谈：Method 适合**离散的业务动作**（配方切换、批次下装），不适合连续数据流。

---

## 9. 小结

七步拆开看每一步都不复杂，工程上真正难的是三件事：

- **身份对齐**：URI 与索引分离、NodeId 与 local_id 分离，且映射冲突要能拦住；
- **活性判定**：不能靠"有没有数据"，要有独立心跳与明确的重连状态机；
- **拒绝语义**：把"链路断了""权限不够""值越界"分清楚，不要让它们都表现为"读不到"。

这三点对应本工程的 `node_mapping.rs`、`reliability.rs`、`PointError` 三处设计，也是后续"工程实现"章节要展开的内容。
