# Modbus TCP 采集

`crates/comm-modbus` 把 PLC 寄存器接进统一点位模型：采集侧的 Modbus 轮询 → `PointStore` → OPC UA 对外提供，业务层不需要知道数据来自 PLC 还是模拟器。

## 分层位置

```
Modbus PLC ──► comm-modbus（协议 + 采集）
                  │  publish / sink
                  ▼
              comm-core（PointStore / 质量 / 事件）
                  ▲
                  │  同一套 PointValueSource / PointUpdateSink
              comm-opcua（对外 OPC UA）
```

关键约束：`comm-modbus` **只依赖 `comm-core`、`comm-points` 与 `comm-config`**，不依赖 `comm-opcua`。为此数据源抽象（`PointValueSource` / `PointUpdateSink` / `PointValueUpdate` / `SourceRuntimeContext` / `CollectorHandle`）已从 `comm-opcua` 上移到 `comm-core::source`——采集端为了共用一套 trait 去反向依赖 OPC UA 是不合理的。`comm_opcua::PointValueSource` 等旧路径仍然可用（re-export）。

## 配置

连接（加到当前实例文件 `config/server_8840.toml` / `config/server_8841.toml`，或 `config/server-no-security.toml`；仓库当前不再预置注释状态的示例，按下面字段加一条）：

```toml
[[connections]]
id = "plc-line-1"
protocol = "modbus_tcp"
role = "client"          # client = 采集端；server = 监听端（未实现）
enabled = true

[connections.modbus_tcp]
bind = "192.168.1.10:502"   # client 角色下是「从站地址」，省略端口按 502
unit_id = 1
poll_interval_ms = 200      # 可选，缺省 200
timeout_ms = 1000           # 可选，缺省 1000
```

点位（`config/points.toml`，示例见 `config/points-modbus-demo.toml`）：

```toml
[[points]]
id = "Plc.Pressure"
parent = "Plc"
browse_name = "Pressure"
display_name = "压力"
data_type = "double"
access = "read_only"

[points.modbus]
register = "holding"    # holding | input | coil | discrete，缺省 holding
address = 100           # 0 起算！手册里的 40001 对应 0
raw = "u16"             # u16 | i16 | u32 | i32 | f32 | bool，缺省按 data_type 推断
scale = 0.1             # 工程值 = 原始值 × scale + offset
offset = 0.0
word_order = "big"      # 32 位跨两寄存器时的高低位顺序
```

**地址 0 起算**是硬约定：现场手册常用 1 起算或 4xxxx 编号，混用是「值看起来正常但全错」的典型来源，所以配置里不提供任何自动偏移。

## 数据类型映射

| 点位 `data_type` | 缺省 `raw` | 说明 |
|---|---|---|
| `double` | `f32` | 2 个寄存器；整数寄存器 + 工程量要用 `raw = "u16"/"i16"` 加 `scale` |
| `int32` | `i32` | 2 个寄存器 |
| `enum` | `i32` | 2 个寄存器；值按 Int32 存取，可配 `raw = "u16"/"i16"/"i32"` 与 `scale/offset`，不能配 `f32` / `bool` |
| `boolean` | `bool` | 只能配 `coil` / `discrete` |
| `int64` | — | 需要 4 个寄存器，暂不支持（启动校验直接拒绝） |
| `string` / 数组 / `struct` | — | 不支持 |

启动校验会拦下所有「不可能正确」的组合（`bool` 落在寄存器区、`int32`/`enum` 配 `f32`、`scale = 0`、地址越界等），因为读回来的是「看起来正常的错值」，比读不到更难发现。

## 批量读与节流

两层节流别混：

1. **采集层**：`poll_interval_ms` 决定多久读一次从站；
2. **合并层**：`CollectorSource` / 生命周期按自己的节拍把值写进 `PointStore`。

同一从站、同一寄存器区、间隔 ≤ 16 个寄存器的点位会合并成一次读请求——500 个离散点位不会变成 500 条报文。合并后的块可能带空洞，解码时按各自地址算偏移。

## 失败处理

读失败（超时、断链、异常码）**不逐点位报错**：同一个块里的点位一起推 `Bad` 质量，值沿用上一次采集结果。

- 断链时 PLC 整片失败，逐条打日志只会把日志刷爆；
- 上层真正需要的信号是「值在，但已不可信」——`PointQuality::Bad` 会带到 OPC UA 的 `StatusCode`；
- 连接失败后客户端主动断开，下一轮重新建连，采集线程不退出，PLC 重启一次不影响进程。

`PointStore::update_with_quality` 是为这条路径新增的核心能力：值可以不变，质量必须能独立变化。

## 怎么跑

```sh
# 1. 在 config/server_8840.toml / server_8841.toml（或 server-no-security.toml）里加一条 modbus_tcp 连接，按现场改地址
# 2. 把要采集的点位写进 config/points.toml（参考 points-modbus-demo.toml）
cargo run -p opcua-server -- --source modbus
```

启动日志会打印采集计划：

```
[Source] Modbus 采集: plc-line-1 → 192.168.1.10:502（unit 1，周期 200ms）
[Modbus:plc-line-1] 采集计划: 4 个点位 / 2 个读块（跳过 12 个未配 modbus 的点位）
```

## 写回 PLC（设定值下发）

UA 客户端写入落到 `PointStore` 之后，由一条进程内队列交给 Modbus 采集线程下发：

```
UA Server（PointDataSource.write）
   │ 落库成功
   ▼
comm_core::WriteBackQueue（有界 256，满了丢最旧）
   │ 每轮采集前 drain
   ▼
comm-modbus（点位 → 绑定 → 寄存器/线圈编码 → FC05/FC06/FC15/FC16）
   ▼
PLC
```

- 队列由 `run_server_with_source` 创建，Server 与数据源共享同一个实例，热重载不重建；没有接入队列的数据源（simulation / static）不受影响。
- 只有 `write_external` 成功才入队：权限、量程、类型被拒的写入不会碰到 PLC。
- 下发顺序是「先写后读」：同轮采集读到的是 PLC 接受后的值，写失败则保留旧值并在日志里记 `回写 <point> 失败`。
- 编码是 `decode_binding` 的逆变换：`工程值 = 原始值 × scale + offset` 反算，`u16`/`i16`/`u32`/`i32`/`f32` 按 `word_order` 拆分；1 个字走 FC06，2 个字走 FC16。
- 线圈点位只接受布尔写入：单条走 FC05；同一轮里同从站、地址连续的多条合并成一次 FC15（最多 1968 位），地址断档或类型不符的那条留给下一轮按单条处理并记错误。
- discrete/input 是只读区，写入会记错误并丢弃该次请求。
- 不做量程裁剪：UA 侧的 `limits` 在 `PointStore` 已经拦过；Modbus 配置侧没有额外 min/max，越界值会原样下发。

## 测试

不依赖真实 PLC：测试内起一个假从站（真 TCP + 真 MBAP 报文），覆盖

- 保持寄存器读 + `scale` 换算、`f32` 双寄存器解码
- 线圈读成布尔
- 异常码（0x02 非法数据地址）→ 质量降 `Bad`、值不变；异常解除后回到 `Good`
- 从站彻底消失 → 仍降 `Bad` 且采集线程不退出
- 客户端写单寄存器 / 写多寄存器并读回校验
- 客户端写单线圈 / 写多线圈（FC05、FC0F 报文与位序）并读回校验
- UA 风格写入 → 回写队列 → 从站寄存器变化 → 下一轮采集读回（`ua_style_write_is_forwarded_to_the_slave`）
- UA 风格布尔写入 → 线圈 FC05 → 下一轮采集读回（`ua_style_coil_write_is_forwarded`）

```sh
cargo test -p comm-modbus
```

## 已知边界

- **不支持 Modbus 串口（RTU）**、不支持 FC23（读写复合）。
- **写多个线圈只在同一轮回写队列里合并**：跨轮写入各走一次 FC05，不做攒批。
- **单从站单连接**：一条连接对应一个 `unit_id` 缺省值；多点位可用 `[points.modbus].unit_id` 覆盖，但同一 TCP 连接上串行请求，不并发。
- **写回不做 Modbus 侧量程裁剪**：UA 的 `limits` 已在 `PointStore` 拦截，但 Modbus 绑定没有独立 min/max；需要时依赖 PLC 自身限幅。
