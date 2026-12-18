# MQTT 桥接

`crates/comm-mqtt` 把统一的点位模型接到 MQTT，与 `comm-opcua` 平级：协议层只认 `PointStore`，业务侧不关心数据最终走 OPC UA 还是 MQTT。

## 配置

在任意 Server 配置文件里加连接：安全档加到当前实例文件（`config/server_8840.toml` / `config/server_8841.toml`）的 `[[connections]]` 末尾（公共项也可以写在 `config/server_common.toml` 的 `[defaults.mqtt]`）；无安全档加到 `config/server-no-security.toml`。仓库当前不再预置注释状态的 MQTT/Modbus 示例，按下面字段自己加一条即可：

```toml
[[connections]]
id = "mqtt-publisher"
protocol = "mqtt"          # 由 ConnectionConfig 的 tag 决定
role = "both"              # publisher | subscriber | both
enabled = true

[connections.mqtt]
broker = "127.0.0.1"
port = 1883
client_id = "dtsp-server"
keep_alive_secs = 30
topic_prefix = "dtsp/process"
qos = 1
retain = false
flush_interval_ms = 200    # 可选，缺省 200；1..=60000

# 可选：CONNECT 鉴权（password 必须与 username 同时出现）
username = "dtsp"
password = "secret"

# 可选：TLS；不写这段就是明文 TCP
[connections.mqtt.tls]
ca_file = "certs/broker-ca.pem"          # 缺省用系统根证书
# client_cert_file = "certs/client.pem"  # 双向认证时与私钥成对出现
# client_key_file = "certs/client.key"
insecure_skip_verify = false             # 仅自签调试；生产不要开
```

角色语义：

| role | 行为 |
|---|---|
| `publisher` | 只上行（点位值 → MQTT） |
| `subscriber` | 只下行（MQTT → 写入 PointStore） |
| `both` | 双向，写入后会立刻把新值发回去形成闭环 |

`flush_interval_ms` 之外的必填字段由 `comm-config` 校验（broker 非空、端口非 0、QoS ≤ 2、KeepAlive > 0、client_id 非空、前缀无通配符）。鉴权与 TLS 还有两条硬约束：`password` 不能单独出现；`client_cert_file` 与 `client_key_file` 必须成对。

TLS 三种组合：只配 `ca_file`（单向认证，校验 broker）、再配客户端证书/私钥（双向认证）、`insecure_skip_verify = true`（跳过证书与握手签名校验，仅用于自签调试）。证书路径按进程工作目录解析，相对路径与 `cargo run` 的 cwd 一致。

## Topic 与 payload

| 方向 | Topic | Payload |
|---|---|---|
| 上行 | `<prefix>/points/<point_id>` | `{"value":1.5,"type":"double","quality":"good","ts_ms":1763500000000,"revision":42}` |
| 下行 | `<prefix>/set/<point_id>` | `{"value":1.5}`，也接受裸值 `1.5` / `true` / `hello`；结构点位为整值对象 `{"value":{"Kp":1.0,"Name":"pid-1"}}` |

两条约定不是装饰：

- **上下行分在不同子树**（`points` / `set`），订阅 `<prefix>/set/+` 时不会把上行值也收进来，避免自己发出去的又被自己写回来。
- **`point_id` 不允许含 `/`、`+`、`#`**。含 `/` 会把单层通配符打散成多层匹配，含通配符会让订阅语义被污染，构造 topic 时直接报错。

`type` 字段只在上行出现，作用是自描述：JSON 数字本身分不清 i32 / i64 / f64，外部系统（Node-RED、组态软件）靠它决定怎么解释 `value`。

**下行不信任 `type`**：目标类型一律以 `PointStore` 里的当前值为准。让外部系统声明类型会带来「声明错了也写成功」——比如把 `3.7` 写进 Int32 被静默截成 `3`，现场极难排查。类型对不上就报错并计 `rejected`。

结构点位的下行值是整值 JSON 对象（外层仍是 `{"value": ...}`），字段集合与类型必须与当前结构值一致：缺字段、未知字段、字段类型不符或整数越界都直接拒绝并计 `rejected`，不做部分字段合并；枚举字段按 Int32 数值填写。

## 节流与闭环

上行**不是一条事件一条消息**。`PointStore::update` 实测 65 ns/次（约 1500 万次/秒），逐条发 MQTT 会直接把网络和 broker 打满。桥接按 `flush_interval_ms`（缺省 200ms）在 `HashMap` 里合并，同一窗口内每个点位只发最终值——这正是 MQTT 的「最新值」语义。

首轮还会发一次全量快照：配合 `retain = true`，后连的订阅者不必等下一次值变化就能看到当前状态。

下行是低频人工/系统指令，收到即写；写成功后由上行再发一次，外部系统因此能确认自己那条写有没有生效。

## 断线

重连由 `rumqttc` 的 event loop 自己负责：`poll()` 返回 `Err` 时只记日志、计一次 `reconnects` 并退避 200ms，合并队列里的最新值保留，重连后照常发。桥接不会因为 broker 重启就退出。

运行期计数通过 `BridgeHandle::stats()` 读：`published` / `written` / `rejected` / `lagged` / `reconnects`。`lagged` 是 broadcast 跟不上（消费慢）丢掉的点位事件数，只要不断增长就说明 `flush_interval_ms` 太小或点位数超出 broker 吞吐。

## 接入

```rust
let connections = MqttConnections::load(Path::new("config/server_8840.toml"))?;
for connection in connections.iter() {
    let handle = comm_mqtt::spawn(Arc::clone(&store), connection.clone())?;
    println!("{} 已启动", handle.connection_id);
}
// 退出时
handle.shutdown().await;
```

`BridgeHandle` 必须保留：丢弃句柄不会停止任务，显式 `shutdown()` 才能干净退出。

## 跑一遍

```sh
docker run -d --name mosq -p 1883:1883 eclipse-mosquitto:2 mosquitto -c /mosquitto-no-auth.conf
cargo run -p comm-mqtt --example bridge -- --broker 127.0.0.1:1883
# 另开一个终端回写，观察闭环
mosquitto_pub -h 127.0.0.1 -t dtsp/demo/set/Process.Pressure -m '{"value":2.5}'
```

## 测试

端到端测试在进程内起一个最小 MQTT 3.1.1 broker（`tests/support/mod.rs`，只实现 CONNECT/SUBSCRIBE/PUBLISH/PING），不依赖外部 broker，CI 直接可跑：

- 上行：`PointStore` 更新出现在 `<prefix>/points/<id>`
- 下行 + 闭环：`<prefix>/set/<id>` 的消息写进 `PointStore` 并回灌到 points topic
- 拒绝：类型不匹配、未知点位不写库，只计 `rejected`
- 结构下行：整值 JSON 对象可写进 `PointStore`，缺字段/未知字段/类型不符被拒绝且值不变
- 退出：`shutdown()` 后不再上行
- 鉴权：CONNECT 报文里确实带出 `username` / `password`（测试 broker 解析 CONNECT 字段断言）
- TLS：证书文件缺失、客户端证书/私钥不成对时启动即报错（`tls.rs` 单测；真实 TLS 握手需外部 broker 验证）

```sh
cargo test -p comm-mqtt
```

## 已知边界

- **TLS 只验证到配置构造**：`tls.rs` 用 rumqttc 的 rustls transport（含双向认证与 `insecure_skip_verify`），但测试里没有 TLS broker，握手链路需要接真实 broker 验证；不支持 WebSocket / 代理传输。
- **没有遗嘱消息（LWT）和 retain 语义细化**：`retain` 是全局开关，不能按 topic 分别设置；桥接掉线时不会主动宣告离线。
- **QoS 2 走到 broker 但未端到端验证**：测试 broker 只覆盖 QoS 0/1。
- **不做点位增删的在线同步**：点位集合在启动时固定，运行期新增的点位不会自动获得 metadata / 不会自动出现在上下行。
