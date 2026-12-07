# 单 Server 多 Namespace 支持 — 需求规格

> 本文可直接交给实现方（人或 Agent）执行，不需要额外上下文。所有文件路径、结构体与函数名均对应本仓库当前代码。

## 1. 背景与目标

OPC UA 允许一台 Server 的 `NamespaceArray` 里登记多个自定义 URI（ns=0 固定为标准命名空间，ns=1 及以上为应用自定义）。当前工程只支持一个自定义命名空间，配置模型与注册逻辑都按单值实现：

- `crates/comm-config/src/model.rs`：`OpcuaConfig.namespace_uri: String`（约 144 行）
- `crates/comm-config/src/validator.rs`：只校验该字段非空（约 167 行）
- `crates/comm-opcua/src/server/address_space.rs:104`：`let ns = server.add_namespace(&opcua.namespace_uri);` 只调用一次，其后所有对象、点位、方法、视图、诊断节点都使用这同一个 `ns`
- 客户端 `crates/comm-opcua/src/client/connection.rs:95` 的 `resolve_namespace(client, uri)` 只解析单个 URI，`browse_objects` / `browse_tree` 只扫描单个 ns

目标：让一个 Server 端点可以同时对外提供多个命名空间，节点可按配置归属到不同命名空间；客户端能解析并发现多个命名空间，且断线重连后不依赖旧索引。

## 2. 术语

| 术语 | 含义 |
| --- | --- |
| 主命名空间 | `namespace_uris` 的第一项。缺省归属、缺省解析都用它，保证旧配置行为不变 |
| 命名空间别名 | 客户端侧用于拼接发现键的短名，如 `lab`。来自显式配置，缺省取 URI 末段 |
| 发现键 | 客户端 Browse 后拼出的层级路径字符串，当前形如 `Process.Temperature`；多命名空间时形如 `lab#Process.Temperature` |
| 点位 ID | `points.toml` 里的 `id`，是 `PointStore`、历史库、MQTT topic 的唯一键，**全局唯一，不随命名空间变化** |

## 3. 范围

**包含**

1. 配置模型支持多个 Namespace URI（兼容旧的单值写法）。
2. 节点级配置声明所属命名空间（对象、点位、视图）。
3. 服务端按命名空间注册节点，并做启动期校验。
4. 客户端解析多个 URI、多命名空间发现，发现键带别名前缀。
5. 相关文档与示例配置同步更新。

**不包含**

1. 跨命名空间挂载父子关系（父对象在 A ns、子节点在 B ns）。第一期明确不支持，配置直接报错。
2. 跨命名空间引用（View 引用其他 ns 的节点）。同样报错，不做隐式跨 ns 引用。
3. 按命名空间隔离权限（角色授权仍按点位维度，不新增 ns 维度）。
4. 按命名空间切分 `PointStore`、历史库表结构或 MQTT topic。
5. 修改 PPT 相关目录（`ppt-work/`）与文档演示稿。

## 4. 配置设计

### 4.1 server.toml：声明端点暴露哪些命名空间

```toml
[connections.opcua]
endpoint = "opc.tcp://0.0.0.0:8840"
application_uri = "urn:dtsp:opcua:server"
namespace_uris = ["urn:dtsp:opcua:lab", "urn:dtsp:opcua:process"]
```

兼容规则（必须实现）：

- 旧写法 `namespace_uri = "urn:dtsp:opcua:lab"` 仍然有效，等价于 `namespace_uris = ["urn:dtsp:opcua:lab"]`。
- `namespace_uri` 与 `namespace_uris` 同时出现 → 校验失败，报错文案指出二者互斥。
- 数组为空、含空串、含重复项 → 校验失败。

参考实现（`crates/comm-config/src/model.rs`）：

```rust
#[serde(untagged)]
enum OneOrMany { One(String), Many(Vec<String>) }

fn de_namespaces<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Vec<String>, D::Error> {
    Ok(match OneOrMany::deserialize(d)? {
        OneOrMany::One(s) => vec![s],
        OneOrMany::Many(v) => v,
    })
}
```

`OpcuaConfig` 上保留字段名 `namespace_uri` 会与 `deny_unknown_fields` 冲突时，改为：

```rust
#[serde(default, rename = "namespace_uris", alias = "namespace_uri", deserialize_with = "de_namespaces")]
pub namespace_uris: Vec<String>,
```

同时提供只读访问器 `fn primary_namespace(&self) -> &str`，返回首项，供缺省逻辑使用，避免调用点各自取 `[0]`。

### 4.2 points.toml：节点声明归属哪个命名空间

```toml
[[objects]]
id = "Machine"
namespace = "urn:dtsp:opcua:lab"   # 可选，缺省取主命名空间
browse_name = "Machine"
display_name = "设备"

[[points]]
id = "Temperature"
namespace = "urn:dtsp:opcua:lab"   # 可选，缺省取主命名空间
parent = "Machine"
browse_name = "Temperature"
display_name = "Temperature"
data_type = "double"
access = "read_write"
```

规则：

1. `namespace` 填 **URI 字符串**，不接受数字索引（索引是会话期运行时下标，写入配置必然漂移）。
2. `ObjectConfig`、`PointConfig`、`ViewConfig` 各新增 `#[serde(default)] pub namespace: Option<String>`。
3. 缺省取 `namespace_uris[0]`，旧配置一字不改仍可运行。
4. `parent` 必须与子节点同属一个命名空间，否则启动校验失败。
5. 点位/对象的 URI 若不在该端点的 `namespace_uris` 中：该端点跳过该节点，打印一条 warning（含节点 ID、端点 ID、期望 URI），**不阻断启动**。这样一份 points.toml 可被多个端点按不同子集暴露。

### 4.3 client.toml：声明要解析的命名空间与别名

```toml
[connections.opcua]
endpoint = "opc.tcp://127.0.0.1:8840"
application_uri = "urn:dtsp:opcua:client"
namespace_uris = ["urn:dtsp:opcua:lab", "urn:dtsp:opcua:process"]
namespace_aliases = { "urn:dtsp:opcua:lab" = "lab", "urn:dtsp:opcua:process" = "proc" }
```

规则：

1. 旧写法 `namespace_uri` 同样兼容，等价单元素数组。
2. `namespace_aliases` 可省略；省略时取 URI 最后一段（`urn:dtsp:opcua:lab` → `lab`）。
3. 别名重复、别名含 `#`、为空 → 校验失败（`#` 是发现键分隔符）。
4. **只有 `namespace_uris.len() > 1` 时发现键才加 `别名#` 前缀**；单命名空间保持 `Process.Temperature` 原格式，不得改变现有 UI、订阅标签与历史库行为。

## 5. 服务端实现要点

### 5.1 注册（`crates/comm-opcua/src/server/address_space.rs`）

```rust
// 原：let ns = server.add_namespace(&opcua.namespace_uri);
let ns_list: Vec<u16> = opcua.namespace_uris.iter()
    .map(|uri| server.add_namespace(uri))
    .collect();

// 节点注册时按 URI 选索引
let resolve_ns = |uri: Option<&str>| -> Option<u16> {
    match uri {
        None => Some(ns_list[0]),
        Some(u) => opcua.namespace_uris.iter().position(|x| x == u).map(|i| ns_list[i]),
    }
};
```

改造范围（按现有代码顺序）：

1. 诊断节点（`ServerDiagnostics` 及指标节点）：固定挂在主命名空间。
2. 对象层级循环（约 193 行起，`points.objects` 的 pending 处理）：`requested_new_node_id`、`QualifiedName::new(ns, ...)` 都改用该对象自己的 ns。
3. 点位变量注册：同上；`parent` 解析仍在同一 ns 内查找 `objects` map，需要把 map 键改为 `(uri, id)` 或启动期先校验同 ns 约束后沿用 `id`。
4. 方法节点（`server/methods.rs` 的 `ua::NodeId::string(ns, ...)`）：改为按方法所属点位/对象的 ns。
5. 视图（`address_space.rs:366` 附近 `points.views`）：按 View 自己的 ns 注册；`nodes` 引用的目标必须同 ns，否则启动校验失败。
6. 事件源（`event_source_ids`）：按点位 ns 生成 EventNotifier，不改变语义。

### 5.2 启动校验（`crates/comm-config/src/validator.rs`）

必须新增并逐条报错（错误文案需包含端点 ID + 节点 ID）：

1. `namespace_uris` 非空、无空串、无重复。
2. `namespace_uri` 与 `namespace_uris` 互斥。
3. 节点 `namespace` 必须是合法 URI 形态（非空、不含 `#`）。
4. `parent` 与子节点同 ns。
5. 视图 `nodes` 引用目标与视图同 ns。
6. `namespace` 若在该端点列表之外：warning 而非 error（见 4.2 第 5 条）。
7. 点位 ID 仍全局唯一（保持现有校验），多命名空间不引入复合主键。

## 6. 客户端实现要点

1. `resolve_namespace` → 保留单 URI 版本，新增 `resolve_namespaces(client, uris: &[String]) -> Result<Vec<u16>>`，一次读 `ns=0;i=2255` 后批量按 URI 查下标；任一 URI 缺失 → 报错并列出缺失 URI（不要静默跳过，否则点位会凭空消失）。
2. `browse_objects` / `browse_tree` 增加多 ns 版本：对每个 ns 分别递归（仍用 `MAX_BROWSE_DEPTH` 与 `MAX_BROWSE_NODES` 上限），合并结果；发现键按 4.3 规则加别名前缀。
3. `NodeMapper` / `ExternalIdentity`：由单 `namespace_uri` 扩展为「ns 索引 → URI」映射，反查时按节点实际 ns 命中；`comm_core::PointRegistry` 的映射表键不变（仍按点位 ID）。
4. 断线重连：`resolve_namespaces` 必须重跑，禁止沿用旧索引（现有一处已做，扩展后保持不变）。
5. 订阅标签、TUI 树名沿用发现键；单 ns 场景字符串保持原样。

## 7. 下游影响与约束

1. **点位 ID 全局唯一**：`PointStore`、历史库、MQTT topic 都按 `point_id` 单键索引（`crates/comm-mqtt/src/topic.rs` 还要求 ID 不含 `/`、`+`、`#`）。因此发现键**不得**回写为点位 ID，MQTT 仍用 `point_id`，发现键只用于展示与匹配。
2. **历史库**：本期不改表结构；点位 ID 唯一即可继续工作。
3. **TUI / UI**：单 ns 无变化；多 ns 后树里会出现 `lab#...`、`proc#...` 两个前缀，需确认折叠与过滤逻辑（`crates/comm-tui/src/state.rs`）不会把 `#` 当特殊字符处理。
4. **诊断节点**：固定主命名空间，避免监控端按端点查指标时找不到。
5. **LDS / mDNS**：与本需求无关，不修改。

## 8. 兼容与迁移

1. 只写 `namespace_uri` 的旧配置：行为、`NamespaceArray`、节点分布、发现键全部保持现状。
2. `config/server.toml`、`config/server-no-security.toml`、`config/client.toml` 增加注释说明新字段，默认示例保持单 ns。
3. 文档更新：`docs/点位配置说明.md`（新增 `namespace` 字段说明与示例）、`docs/成熟度与演进路线.md`（能力表补一行“多命名空间”）。
4. 不修改已有数据文件、不迁移历史库。

## 9. 测试与验收标准

必须新增/修改测试，全部通过才算完成：

| 编号 | 场景 | 期望 |
| --- | --- | --- |
| T1 | 旧配置（仅 `namespace_uri`）启动 | NamespaceArray、节点数量、节点 NodeId 与改动前完全一致 |
| T2 | 双 ns 配置 + 两个对象分别归属 | 服务端 NamespaceArray 含两个 URI；节点落在各自索引下；UaExpert Browse 可见两个子树 |
| T3 | 点位 `namespace` 指向端点未声明的 URI | 该点位在该端点不出现，日志一条 warning，进程正常启动 |
| T4 | `parent` 跨 ns | 启动失败，错误文案包含两端点位 ID 与 URI |
| T5 | `namespace_uri` 与 `namespace_uris` 同时出现 | 启动失败，提示互斥 |
| T6 | `namespace_uris` 含重复/空串 | 启动失败 |
| T7 | 客户端双 ns 发现 | 发现键为 `lab#Process.Temperature`、`proc#...`，无前缀丢失、无同名覆盖 |
| T8 | 客户端单 ns 发现 | 发现键仍为 `Process.Temperature` |
| T9 | 客户端配置的 URI 服务端不存在 | 明确报错列出缺失 URI，不静默降级 |
| T10 | 服务端重启后 ns 索引变化（调换 `namespace_uris` 顺序） | 客户端重连后重新解析成功，点位映射正确 |
| T11 | 订阅与写入回归 | 多 ns 下订阅推送、写入、历史记录、MQTT 上行 topic 全部正常 |
| T12 | 视图同 ns 引用、跨 ns 引用 | 前者正常注册；后者启动失败 |

命令：

```bash
cargo test -p comm-config
cargo test -p comm-opcua
cargo test -p comm-tui
cargo test --workspace
```

## 10. 实施步骤（可分三次提交，各自可独立通过测试）

**P1 · 服务端多命名空间**

1. `comm-config`：`namespace_uris` 字段 + 兼容反序列化 + `primary_namespace()`。
2. `comm-config`：`ObjectConfig` / `PointConfig` / `ViewConfig` 增加 `namespace`。
3. `validator`：第 5.2 节 1–5 条校验 + 第 4 条 warning 通道。
4. `address_space` / `methods` / views：按节点 ns 注册。
5. 测试：T1–T6、T12（服务端）。

**P2 · 客户端多命名空间发现**

1. `resolve_namespaces`。
2. `browse_objects` / `browse_tree` 多 ns 版本 + 发现键别名规则。
3. `NodeMapper` ns→URI 映射。
4. 测试：T7–T10。

**P3 · 下游一致性**

1. 订阅标签、TUI 树、事件源在多 ns 下的表现核对。
2. 测试：T11。
3. 文档与示例配置更新。

## 11. 风险与回滚

| 风险 | 处理 |
| --- | --- |
| 发现键格式变化破坏既有 UI 或组态 | 只在 `namespace_uris.len() > 1` 时加前缀；单 ns 路径零变化 |
| 点位 ID 跨 ns 撞名导致历史/ MQTT 串数据 | 保持 ID 全局唯一校验，禁止用发现键替换 point_id |
| 客户端沿用旧 ns 索引导致读写错点 | 重连必重解析；`resolve_namespaces` 失败即报错，不降级 |
| 服务端注册顺序变化导致索引漂移 | 所有 NodeId 只在运行期按 URI 解析，不持久化索引 |
| 改动面过大 | 严格按 P1/P2/P3 分段，每段独立可编译、可测、可回滚 |

## 12. 交付要求

1. 不执行 `git commit` / `git push`，只改代码与配置，提交由仓库所有者执行。
2. 每个阶段结束时贴出实际运行的测试命令与结果。
3. 不修改 `ppt-work/` 及演示文档相关文件。
4. 新增代码遵循仓库既有风格：模块内文件通过同目录 `index` 聚合导出，外部只引用目录；文件命名使用下划线 snake_case；对接层尽量下沉，不在调用点重复拼装 NodeId。
