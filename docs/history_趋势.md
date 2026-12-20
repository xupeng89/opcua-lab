# History 趋势（P3 spike）

## 状态

最小闭环已打通：服务端注册原生 `UA_HistoryDatabase`，外部写入、Methods 写入与模拟源更新进入内存环形缓冲，客户端可通过 raw `HistoryRead` 按时间范围读回样本。配置 `sqlite_path` 后，样本同时由后台线程写入 SQLite，进程重启时恢复。

当前仍是 **spike 实现**：

- 默认只存在进程内存，重启即丢失；配置 `[history].sqlite_path` 后才持久化；
- 每个点位默认保留最近 1024 条，可通过 `[history].capacity` 调整；事件按事件源（source）各自计数，每个源同样保留最近 `capacity` 条，单源事件风暴不会挤占其他源的历史；
- 可按 `[history].retention_secs` 按时间淘汰样本；省略时只受容量限制；
- 每次读取最多返回 1000 条，超过时通过 continuation point 分页；
- 已实现 `readRaw`、`readProcessed`（Average/Minimum/Maximum/TimeAverage/Count，含 continuation point）、`readAtTime`（含 continuation point）、`readModified`，以及 `updateData` / `deleteRawModified`；SQLite 会持久化样本变更和修改类型/修改时间/修改用户，重启后 `readModified` 仍能返回 REPLACE / UPDATE 及原用户名；`readEvent` 支持内部阈值事件的标准 BaseEventType 字段（SourceName=对象 display name、Time=点位源时间戳、ReceiveTime=服务端记录时间）和 `whereClause` 的 Severity 数值比较、SourceName/Message 等值、字符串 Like、数值 Between、多值 InList、自定义布尔/数组等值（非等值可用 `NOT(Equals(...))`）及 AND/OR/NOT 逻辑组合，`deleteEvent` 按 EventId（ReceiveTime 编码）删除事件（逐 ID 返回操作状态），事件与样本一样写入 SQLite；
- HistoryRead 复用点位 `read_roles`：配置了 `security.users` 时按会话角色校验，未登录会话拒绝读取；
- HistoryUpdate 复用点位 `write_roles`：配置了 `security.users` 时按会话角色校验，未登录会话拒绝写入。

## 实现位置

- `crates/comm-opcua/src/server/history.rs`
  - `HistoryStore`：点位 ID → `VecDeque<HistorySample>`；
  - `HistoryWriter`：有界队列 + 后台线程，按批事务写入 SQLite；启动时按容量/保留时长恢复；
  - `install()`：把 `UA_HistoryDatabase { readRaw, readModified, readEvent, readProcessed, readAtTime, updateData, deleteRawModified, clear, context }` 写入 `UA_ServerConfig`；
  - `read_raw`：在 open62541 服务线程内同步读取内存，填充 `UA_HistoryData`；
  - `read_page`：按 offset 返回一页，并把下一页 offset 编码进 continuation point；
  - `read_processed`：按 `processingInterval` 分桶，返回 Average/Minimum/Maximum/TimeAverage/Count 聚合值，空桶跳过（非 TimeAverage 直接跳到下一个样本所在桶、TimeAverage 跳到首个可用数值样本所在桶，避免显式大时间范围下逐桶空转），聚合同样按 `retention_secs` 过滤过期样本；支持 AggregateConfiguration 的 `treatUncertainAsBad`、`percentDataBad`、`percentDataGood`（按桶内数据持续时间加权）和 TimeAverage 的 `useSlopedExtrapolation`，每页最多 1000 个桶，超过时通过 continuation point 续读；
  - `read_at_time`：按请求时间返回样本；`useSimpleBounds=true` 时保持前值，`false` 时在前后同类型数值之间线性插值（插值结果溢出为非有限值时回退保持前值），末尾之后按 stepped 外推；早于首条样本返回 `BadNoData`；每次最多处理 1000 个时间点，超过时通过 continuation point 续读；
  - `read_modified`：把历史样本连同 `UA_ModificationInfo` 返回；普通样本按 INSERT，`updateData` 写入的样本带 REPLACE / UPDATE 类型；修改元信息随样本写入 SQLite，重启后加载回内存；复用 raw 分页；
  - `read_event`：从事件环形缓冲读取事件源的历史事件，按 (Time, ReceiveTime) 升序分页（事件按时间有序插入，乱序补录不影响读取顺序）；按请求过滤器构造标准字段（EventId/EventType/SourceName/Severity/Time/Message/ReceiveTime；其中 EventType 返回记录时的实际 EventType NodeId，旧库回退 BaseEventType）及自定义 EventType 字段（来自记录的 `extra_fields`，缺失时返回空 Variant），并支持 `whereClause` 的受限子集（无逻辑元素时多个二元比较按 AND 组合，标准 ContentFilter 以元素 0 为根并支持 ElementOperand 前向引用 + AND/OR/NOT；Severity 支持 =/>=/>/<=/<，SourceName/Message 与自定义字符串字段支持 = 和 Like，自定义 Int32/Int64/Double 字段支持数值比较、数值 Between 与多值 InList，布尔字段与 Int32/Double 数组字段支持 = 和 InList，布尔/数组非等值可用 `NOT(Equals(...))`；整数与整数按完整精度比较，仅混入 Float/Double 时提升为 f64；whereClause 限制元素数 64、深度 32、展开节点数 1024，超限返回 BadFilterNotAllowed），复用 continuation point；字段语义与 live 事件对齐：SourceName 返回事件源对象的 display name（而非配置 source ID），Time 为触发点位的源时间戳，ReceiveTime 为服务端记录时间；SourceName 等值过滤按 display name 匹配；
  - `record_event_with_fields`：事件监控线程在 `create_event_with_fields` 成功后写一条事件记录，同时记录 source_name（对象 display name）、time_ns（点位源时间戳）、receive_time_ns（记录时刻）与类型化自定义字段 `extra_fields`（标准事件为空表）；事件历史容量与样本容量一致；配置 SQLite 时通过同一写队列批量落盘（`extra_fields_json` 列），启动时恢复最近事件；旧库缺列时 source_name 回退 source ID、receive_time_ns 回退 time_ns、extra_fields_json 缺省 `{}`；
  - `delete_event`：按 EventId（ReceiveTime 即服务端记录时间的 16 字节大端编码）删除事件源的事件，每个 ID 单独返回 Good / BadEventIdUnknown，空列表返回 BadNothingToDo；删除按 receive_time_ns 匹配（旧库迁移行 receive_time_ns=0 时回退按 timestamp_ns 匹配，与 EventId 的回退编码一致，避免内存删除成功但 SQLite 删不中导致重启复活）并通过写队列同步到 SQLite，重启后不恢复；权限复用 HistoryUpdate 的 write_roles 校验；
  - `update_data` / `delete_raw_modified`：解析 `UA_UpdateDataDetails` / `UA_DeleteRawModifiedDetails`，在内存环形缓冲中插入、替换、更新或删除样本，并维护修改信息；`update_data` 样本按点位配置 `data_type` 校验（不符返回 `BadTypeMismatch`），含 NUL 的字符串与非有限 Double 在解析阶段拒绝，早于 `retention_secs` 保留期的时间戳返回 `BadInvalidArgument`；`delete_raw_modified` 对已启用但尚无样本的点位视为成功空操作（不再误报 `BadNodeIdUnknown`）；变更通过 `HistoryCommand` 投递给 SQLite 后台线程，Replace/Update 先删同时间戳旧行再插入，同时写入 `update_type` / `modification_time_ns` / `user_name`；
  - `at_time_sample` / `aggregate_page`：在锁内完成按时点查找、插值和分桶计算，`offset`/`max` 控制分页。
- `crates/comm-opcua/src/data_source.rs`
  - 外部写入成功后记录一条历史；
- `crates/comm-opcua/src/server/methods.rs`
  - 方法写点位成功后记录一条历史；
  - `point_value_variant` / `quality_status` 供实时读和历史读共用。
- `crates/comm-opcua/src/server/lifecycle.rs`
  - 模拟源每次成功更新 `PointStore` 后记录历史；
  - 所有 Server 实例共享同一个 `HistoryStore`；
  - 启动时按 `PointsConfig.history` 构造存储。
- `crates/comm-opcua/src/server/address_space.rs`
  - History 开启时创建变量节点后写 `Historizing = true`；关闭时仍安装历史回调但返回不支持，且不写 `Historizing`，因此可在热重载中在线开关。
- `crates/comm-opcua/src/client/history.rs`
  - `read_raw_history()`：调用 `UA_Client_HistoryRead_raw`，回调内深拷贝 `UA_DataValue`；
  - `read_processed_average_history()`：手工构造 `UA_ReadProcessedDetails` + `UA_HistoryReadRequest`，请求 Average 聚合；
  - `read_processed_history()`：按 AggregateFunction 节点 ID 请求 Average/Minimum/Maximum/TimeAverage/Count，并自动跟随 continuation point；
  - `read_at_time_history()`：按请求时间列表读取最近样本，并自动跟随 continuation point；
  - `read_modified_history()`：按时间范围读取修改历史，自动跟随 continuation point，只返回数据值；
  - `read_modified_history_entries()`：同上，但保留每条值的 `update_type`、`modification_time_ns` 和 `user_name`；
  - `read_event_history()`：按标准 BaseEventType 字段读取事件历史，自动跟随 continuation point；`read_event_history_with_filter()` 支持自定义 EventFilter（`event_history_filter()` 可构造 Severity 下限）；`read_event_history_with_fields()` / `read_event_history_with_filter_and_fields()` 支持选择并解析自定义 EventType 字段（`event_history_filter_with_fields()` 可构造含自定义字段与 Severity 下限的过滤器）；
  - `delete_event_history()`：按 `EventNotification.event_id_bytes` 删除事件，返回每个 EventId 的操作状态；
  - `update_history_data()` / `delete_raw_modified_history()`：手工构造 `UA_HistoryUpdateRequest`，分别提交数据更新和范围删除。

## 线程与锁

- HistoryRead 回调运行在 open62541 服务线程，只做 `Mutex<HashMap>` 的短查询和值拷贝，不跨 await、不访问网络。
- 写路径在数据源线程/外部写入回调中加锁追加：样本与事件均按时间戳有序插入（`partition_point` 定位，`HistoryUpdate` 补录与事件乱序到达都不会阻塞后续实时记录），容量淘汰移除最旧时间戳；SQLite 写入只投递到有界队列，不阻塞回调。
- 读路径在锁内完成过滤和克隆，单次上限 1000 条；比写路径重，但 spike 阶段先保证语义正确。
- SQLite 后台线程每批最多 64 条变更事务写入，每 128 条清理一次超出容量/保留时长的行；队列满时丢弃最旧变更，保留最新趋势，并累计计数/定期告警。
- `history_samples` 保存 `point_id`、`timestamp_ns`、`value_json`、`quality`、`update_type`、`modification_time_ns`、`user_name`；`user_name` 取自 HistoryUpdate 的登录会话，匿名会话为空；旧库启动时通过 `PRAGMA table_info` 检查并按列名 `ALTER TABLE` 补列，已有 raw 样本按 INSERT 解释，不需要手工迁移。
- `history_events` 保存 `source`、`source_name`、`timestamp_ns`、`receive_time_ns`、`severity`、`message`；事件容量按 `source` 分区各保留 `[history].capacity` 条（内存与 SQLite 裁剪均按 `PARTITION BY source`，并按 `timestamp_ns DESC, receive_time_ns DESC, id DESC` 保留最新时间窗口，与内存有序插入对齐），`retention_secs` 同时作用于事件和样本。
- 停服时 open62541 调用 `UA_HistoryDatabase.clear`，通过 `Arc::from_raw` 释放回调上下文强引用；`ServerRuntime` 同时持有 `Arc`，避免回调期间悬空。
- 服务端注册一个 20 ms 的空心跳回调，把 `UA_Server_run_iterate(waitInternal = true)` 的等待上限压到 20 ms，避免 open62541 内部最长 10 s 的等待拖慢 SIGTERM 停机和配置重载；空闲时仍由回调驱动，不忙等。
- 测试启动服务端时通过 `pre_exec` 清空继承的信号掩码；否则测试进程被阻塞的 SIGTERM 会让优雅停机退化到 10 s 后强杀。

## 验证

```bash
cargo test -p opcua-server --test history
cargo test -p comm-opcua --all-targets
cargo clippy --workspace --all-targets -- -D warnings
```

端到端测试覆盖：

- 外部写入 3 个值后，HistoryRead 至少返回 3 条，顺序为 31/32/33；
- 每条返回 `SourceTimestamp`；
- `numValuesPerNode = 2` 时客户端会自动跟随 continuation point，最终仍读回全部 3 条；
- 请求未来时间范围返回空；
- 写入 1005 条、`numValuesPerNode = 500` 时，客户端自动跟随 continuation point 读回全部 1005 条；
- 安全模式 + 多用户下，`operator` 可读、`viewer` 因点位 `read_roles` 不含自身返回 `BadUserAccessDenied`；
- 点位 `deadband = 1.0` 时，10 → 10.5 不记录，11 记录；
- SIGTERM 优雅退出后重启，从 SQLite 恢复最后写入的 51/52/53；
- 写入 1/2/3/4 后请求 Average，120 秒桶返回平均值 2.5；
- 同一批数据请求 Minimum/Maximum，分别返回 1.0/4.0；
- 同一批数据请求 Count 和 TimeAverage，Count 返回 4，TimeAverage 接近最后保持值 4.0；
- 单样本 + 1 ms 桶请求 TimeAverage，跨 1000 个桶后客户端自动续读，最终返回超过 1000 个结果；
- `readAtTime` 请求写入后的时间返回 63，早于首条样本的时间返回 `BadNoData`；
- `readAtTime` 一次请求 1005 个时间点，客户端自动续读并返回全部 1005 个结果；
- `readModified` 读取 3 条外部写入，`numValuesPerNode = 2` 时自动续读并返回 41/42/43；
- `updateData(Insert)` 插入 99 后 raw 历史变为 4 条；`deleteRawModified` 删除时间范围后 raw 历史为空；
- HistoryUpdate Replace/Insert 后优雅重启，SQLite 恢复 71/72/88/99，且 `readModified` 仍把 88 标记为 REPLACE；安全模式下 `operator` 插入的样本，`readModified` 返回 `user_name = "operator"`；再删除并重启，历史保持为空；
- 阈值事件触发后，`readEvent` 返回 severity=600、SourceName=DTSP Process（对象 display name，与 live 事件一致）、非空 EventId、Time 和 ReceiveTime；Time 落在触发点位的写入时间区间内（而非监控检测时刻），ReceiveTime 不早于 Time；回落再触发产生第二条事件，`numValuesPerNode = 1` 时客户端自动续读返回两条；优雅重启后事件历史仍能读回；SourceName 等值过滤按 display name 命中、按旧 source ID 不再命中；
- SQLite 路径切换后，合并的样本、事件与 Replace 修改元信息（类型/用户）持久化到新库，重启可读回；旧写队列在 Drop 时排空到旧库，无竞态丢写；
- 单源连发 5 条事件（capacity=3）时该源只保留最近 3 条，另一源事件不受影响；重启后按源配额从 SQLite 恢复；
- 3 个并发读取线程与外部写入同时运行，75 次 HistoryRead 全部成功，p99 低于 2 s；
- 读取线程持续请求时发送 SIGTERM，服务端完成正常收尾，读取线程退出且测试在 10 s 内结束。

## 配置

点位配置新增 `[history]` 段：

```toml
[history]
enabled = true
capacity = 1024
# retention_secs = 86400
# sample_interval_ms = 500
# sqlite_path = "data/history.sqlite3"
```

- `enabled` 缺省 `true`，保持旧配置行为；关闭后历史回调返回 `BadHistoryOperationUnsupported`，也不写 `Historizing`；支持在线切换。
- `capacity` 缺省 1024，校验范围 `1..=1_000_000`；样本按点位、事件按事件源分别计数，总内存上限约为 `capacity × 点位数`（样本）与 `capacity × 事件源数`（事件）。
- `retention_secs` 省略表示不按时间淘汰；设置后不能为 0。
- `sample_interval_ms` 是全局最小采样间隔；省略表示记录每次更新，设置后不能为 0。点位可用同名 `sample_interval_ms` 覆盖全局值。
- 点位 `deadband` 是绝对死区，仅数值型标量生效；与上一条已记录样本比较，小于死区且质量未变化时跳过，质量变化始终记录。Int64 对按整数（i128）精确求差，避免超过 2^53 的相邻变化转 f64 后相等被误判为死区内而丢弃。
- `sqlite_path` 省略时只使用内存；相对路径按 `points.toml` 所在目录解析。
- 点位可通过 `history = false` 单独关闭历史，缺省 `true`。
- `points.toml` 热重载会创建新的 `HistoryStore`，并把旧存储中仍启用点位的内存样本、修改元信息和事件合并过去；同一 SQLite 路径从库恢复。SQLite 路径变更时，合并进的内存窗口会经新存储写队列同步落盘到新库（样本统一 Upsert，避免容量收缩等场景重复行），切换后重启不丢历史；旧存储写队列在 Drop 时先排空落盘到旧库再 join，紧接写入之后切换也不丢写入。局限：只迁移旧内存窗口（capacity 内），旧库中已被淘汰出内存的历史不迁移到新库。

## 后续（若立项）

1. 调整 SQLite 批大小/检查点策略，并评估大批量下的写入延迟。
2. 已覆盖并发读写与停服回调；生产环境仍建议用独立压测工具测 p99 回调耗时；
3. Average/Minimum/Maximum/TimeAverage 按 `Double` 返回，Count 按规范返回 `UInt32`；AggregateConfiguration 已支持 uncertain 处理、百分比质量阈值（按桶内数据持续时间加权；分母为桶内有样本覆盖的持续时间，TimeAverage 会计入桶首保持值）和 TimeAverage 的斜率外推；HistoryRead 返回值已设置 DataValue/Historian 信息位：raw 为 Raw、readAtTime 精确命中为 Raw、插值/边界保持为 Interpolated、聚合为 Calculated。
4. 事件历史支持内部阈值事件（BaseEventType）及自定义 EventType 字段（随 SQLite `extra_fields_json` 持久化）；`whereClause` 支持 Severity、SourceName/Message 与自定义 Int32/Int64/Double/String/Boolean/DoubleArray/Int32Array 字段的受限子集（含字符串 Like、数值 Between、多值 InList、NOT(Equals) 非等值与 ElementOperand 前向引用的 AND/OR/NOT），Bitwise/Cast/IsNull 等其余操作符与文本 Between 暂不支持；whereClause 预算为 64 元素 / 32 层 / 1024 展开节点，超限返回 BadFilterNotAllowed；Int64 字段与整数字面量按 i128 精确比较（仅混入浮点时提升为 f64）；`deleteEvent` 已支持按 EventId 删除（EventId 由 ReceiveTime 即服务端记录时间编码生成，非 open62541 原始事件 ID；用记录时间而非事件时间可避免同一次写入触发多条规则时 EventId 碰撞）；事件字段语义已与 live 对齐：SourceName=对象 display name、Time=点位源时间戳、ReceiveTime=服务端记录时间，EventType 保留实际自定义事件类型 NodeId 并随 SQLite `event_type` 列持久化（旧库为空时回退 BaseEventType）；`deleteRawModified` 的 `isDeleteModified=true` 只清除修改记录（内存映射和 SQLite 修改列），保留 raw 样本；`readModified` 只返回仍带修改记录的样本。


`readProcessed` 的 continuation point 会携带首次分页的有效起止时间，retention 淘汰首样本后仍按原桶边界继续。
