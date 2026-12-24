# History 原始历史读取（async-opcua 迁移版）

## 状态

**原始历史读写、`readAtTime`、`readModified`、`readProcessed`、事件历史与 SQLite 持久化已恢复**：服务端按 `[history]` / 点位 `history` 配置记录样本（可选 SQLite 持久化），客户端可通过 `HistoryRead` raw 按时间范围、边界样本与 continuation point 分页读回，通过 `HistoryUpdate` 写入/删除历史，通过 `HistoryRead` atTime 在指定时间点取值（保持值/线性插值），通过 `HistoryRead` modified 读取带 INSERT/REPLACE/UPDATE 元信息的修改历史，通过 `HistoryRead` processed 读取 Average/TimeAverage/Minimum/Maximum/Count 聚合结果，通过 `HistoryRead` events 读取内部阈值事件历史并按 EventId 删除。

当前实现范围（async-opcua 0.20.1）：

- **已实现**：内存环形缓冲（按点位容量淘汰 + 可选 `retention_secs` 保留期）、SQLite 持久化（配置 `sqlite_path` 时启用，写路径通过容量 4096 的有界队列交给后台线程按最多 128 条/事务批量落盘（WAL），队列满时丢弃最旧命令并记录日志，`flush_sqlite()`/Drop 时排空队列；启动时按容量与保留期恢复每个启用点位最近样本与事件；相对路径按 `points.toml` 所在目录解析）、采样间隔 `sample_interval_ms`（全局 + 点位覆盖）、数值标量死区 `deadband`、`HistoryRead` raw 时间范围/`returnBounds`/`numValuesPerNode` 分页、`TimestampsToReturn`（Source/Server/Both/Neither）、历史读取结果 DataValue 的 StatusCode 设置 OPC UA 历史信息位（`InfoType=DataValue`；raw 与 modified 为 `Raw`，`readAtTime` 精确命中为 `Raw`、插值与保持值为 `Interpolated`，`readProcessed` 为 `Calculated`，`BadNoData` 不设置）、点位 `Historizing` 与 `AccessLevel`/`UserAccessLevel` 的 `HistoryRead`/`HistoryWrite` 位、角色权限联动（有 `security.users` 时 HistoryRead 跟随 `read_roles`，HistoryWrite 跟随 `write_roles`）；`HistoryUpdate` 的 `updateData`（`Insert`/`Replace`/`Update`/`Remove`，逐条返回 `BadEntryExists`/`BadNoEntryExists`/`BadTypeMismatch`/`BadInvalidArgument` 等操作状态）与 `deleteRawModified`（源时间闭区间删除，空范围成功；`isDeleteModified=true` 只清除修改元信息并保留 raw 样本）；`readAtTime`（`useSimpleBounds=true` 保持请求时间前最近样本；`false` 时同类型数值样本间线性插值，非数值/不同型/非有限结果回退保持值；精确命中返回原样本；末尾之后保持最后值；早于首条样本返回 `BadNoData`；每次最多处理 1000 个请求时间并由客户端自动跟随 continuation point）；`readModified`（实时采集样本记录 `Insert`，`updateData` 记录 `Insert`/`Replace`/`Update` 与修改时间/用户名（匿名无用户名），按源时间范围、`returnBounds` 与 continuation point 分页返回 `HistoryModifiedData`；`deleteRawModified` 的 `isDeleteModified=true` 只清除修改元信息并保留 raw 样本，`readModified` 只返回仍带修改元信息的样本）；`readProcessed`（支持 `Average`/`TimeAverage`/`Minimum`/`Maximum`/`Count` 五种聚合函数；按 `[start, end]` 固定 `processing_interval_ms` 分桶，桶起点作为结果源时间戳，空桶跳过；支持 `AggregateConfiguration`：`use_server_capabilities_defaults=true` 使用服务端默认（`treat_uncertain_as_bad=false`、`percent_data_bad=100`、`percent_data_good=100`、`use_sloped_extrapolation=false`），否则按客户端配置逐项生效；按桶内各质量数据的持续时间计算 Bad/可用占比，`percent_data_bad` 触达判 Bad、`percent_data_good` 未达标判 Uncertain，`treat_uncertain_as_bad` 控制 Uncertain 是否视为不可用；可用数值样本参与 Average/Minimum/Maximum/Count 与 TimeAverage，Bad（或视为 Bad 的 Uncertain）样本只计入质量时长不参与数值；`TimeAverage` 以桶起点前最近可用数值样本作为保持值覆盖至桶末（单样本桶输出该保持值），`use_sloped_extrapolation=true` 时桶末用最后两个可用样本的斜率外推；`Count` 返回 `UInt32`，其余返回 `Double`，结果 DataValue 的 StatusCode 反映桶质量（Good/Uncertain/Bad）；每页最多 1000 个桶并由客户端自动跟随 continuation point；估算桶数超过 1,000,000 返回 `BadInvalidArgument`；`aggregate_type` 缺失返回 `BadNothingToDo`、多于 1 个返回 `BadAggregateListMismatch`、不支持返回 `BadAggregateNotSupported`）；事件历史（`[history].enabled=true` 时事件源对象 `EventNotifier` 带 `HistoryRead`/`HistoryWrite` 位；内部阈值事件在通知订阅的同时按事件源分区写入 `EventHistoryStore`，容量与保留期复用 `[history]` 配置；`readEvent` 按事件 `Time` 闭区间、每页最多 1000 条与 continuation point 分页，支持 `EventId`/`EventType`/`SourceNode`/`SourceName`/`Time`/`ReceiveTime`/`Severity`/`Message` 与自定义事件字段；`whereClause` 支持 Severity 等数值比较（Equals/GT/LT/GTE/LTE/Between/InList）、SourceName/Message/自定义文本字段等值、`Like` 通配符过滤（`%` 任意长度、`_` 单字符、`\` 转义、`[abc]`/`[a-z]`/`[^...]` 字符类，大小写敏感；非法模式返回 `BadHistoryOperationUnsupported`）、`IsNull` 空值判断（缺失字段/`LocalTime` 视为空）、整数 `BitwiseAnd`/`BitwiseOr`（结果非零为真，非整数返回 `BadHistoryOperationUnsupported`）、`Cast`（内置 DataType 1–12 数值/布尔/String 转换，通过 `ElementOperand` 前向引用作为比较或 Like 的值操作数；根元素不得为 Cast）、`OfType`（单个 NodeId 字面量目标，沿配置 `[[event_types]]` 的 `super_type` 继承链匹配事件自身、父类型或 BaseEventType，未知/非配置类型只匹配 NodeId 相等）、AND/OR/NOT 组合（比较/Like/IsNull 可使用字段、字面量或 ElementOperand 作为操作数来源），元素数 >64、深度 >32 或引用非法返回 `BadFilterNotAllowed`，不支持的操作符/操作数返回 `BadHistoryOperationUnsupported`；`deleteEvent` 按 EventId 逐条删除并返回 `Good`/`BadEventIdUnknown`）；
- **未实现**：事件历史 `whereClause` 的 `InView`/`RelatedTo` 事件专用操作符与历史热更新；`HistoryServerCapabilities.AccessHistoryDataCapability` 等能力节点尚未置 true（async-opcua 0.20.1 `ServerBuilder`/`ServerHandle` 未暴露可在构建后修改 `ServerInfo.capabilities` 的公开入口）；
- 只记录服务端启动后由 `PointStore` 变化事件触发的样本（外部写入、Methods 写入、模拟源更新都经 `PointStore` 广播，因此都会记录）；初始值不自动写入历史。

## 配置

```toml
[history]
enabled = true
capacity = 1024
# retention_secs = 86400
# sample_interval_ms = 500
# sqlite_path = "data/history.sqlite3"  # 可选；相对路径按 points.toml 目录解析
```

点位可通过 `history = false` 单独关闭；`sample_interval_ms` 可覆盖全局采样间隔；`deadband` 为绝对死区，仅数值型标量生效（Int64 对按 i128 精确求差），质量变化时始终记录。

- `capacity` 每个点位独立计数，默认 1024；
- `retention_secs` 按样本源时间戳淘汰；省略时只受容量限制；
- 单页最多返回 1000 条，`numValuesPerNode = 0` 视为 1000，超出通过 continuation point 续读；
- `returnBounds=true` 时在起始时间前补最近一条、结束时间后补最近一条（与范围内样本去重合并后分页）。

## 实现位置

- `crates/comm-opcua/src/server/history.rs`：`HistoryStore`（配置解析、内存记录/过滤/死区/保留期、分页读取、`update_data` 写入/替换/更新/删除、`delete_raw` 区间删除、`read_at_time_page` 保持/插值与分页、`HistoryModification` 元信息、`read_modified_page` 与 `clear_modified`、`AggregateConfig`（`AggregateConfiguration` 解析与质量阈值）、`AggregateKind`/`AggregateValue`/`ProcessedSample`/`ProcessedPage` 与 `read_processed_page`）；
- `crates/comm-opcua/src/server/lifecycle.rs`：启动时按配置目录（`start_server_instance_in` 传入 `points.toml` 所在目录）构造 `HistoryStore` / `EventHistoryStore` 并挂入 `ServerShared`，地址空间注册完成后从 `[[event_types]]` 与已解析 NodeId 构建事件类型父链写入 `EventHistoryStore::set_event_type_parents`；点位节点设置 `Historizing` 与 `HISTORY_READ` 访问位；`point_store_watcher` 收到 `RuntimeEvent::PointChanged` 后调用 `HistoryStore::record`；
- `crates/comm-opcua/src/server/history_sqlite.rs`：`HistorySqlite`（SQLite 连接、表结构初始化、`HistoryQueue`/`HistoryWriter` 有界队列后台批量写线程（4096 容量、128 条/事务、批量失败逐条重试、Drop 排空队列）、`flush()`、启动恢复、按点位/事件源容量与保留期裁剪、修改元信息清除与区间删除）；
- `crates/comm-opcua/src/server/event_history.rs`：`EventHistoryStore`（按事件源分区的内存事件队列、容量/保留期、`HistoryEventRecord`、`compile_event_filter`（数值/等值/Like/IsNull/位运算/Cast/OfType/ElementOperand 值引用/逻辑组合）、`LikePattern`、`read_page` 与 `delete_events`）；
- `crates/comm-opcua/src/server/events.rs`：阈值上升沿触发事件时同步写入 `EventHistoryStore`（标准字段 + 自定义字段）；
- `crates/comm-opcua/src/server/node_manager.rs`：`LabNodeManagerImpl::history_read_raw_modified` 覆写，解析 `ReadRawModifiedDetails`、校验延续点并返回 `HistoryData`；`history_read_at_time` 覆写，解析 `ReadAtTimeDetails`、逐时间点返回 `DataValue`（无数据返回 `BadNoData`）；`history_read_raw_modified` 在 `isReadModified=true` 时返回 `HistoryModifiedData`（值 + `ModificationInfo`）；`history_read_processed` 覆写，校验时间范围、处理间隔、聚合函数列表并返回 `HistoryData` 聚合结果（分页写回 continuation point）；`history_read_events` 覆写，解析 `ReadEventDetails`、编译 `EventFilter` 并按事件源分页返回 `HistoryEvent`；`history_update` 覆写，解析 `UpdateDataDetails`/`DeleteRawModifiedDetails`/`DeleteEventDetails`，按点位 `data_type` 校验变体、拒绝 NUL 字符串与非有限 Double，并返回逐条 `operation_results`；
- `crates/comm-opcua/src/server/auth.rs`：`NodePolicy` 记录点位是否启用历史，`effective_user_access_level` 在角色允许读时保留 `HistoryRead` 位、允许写时保留 `HistoryWrite` 位；
- `crates/comm-opcua/src/client/history.rs`：`read_history_raw` / `continue_history_raw`、`HistoryReadOptions`、`HistoryReadPage`、`HistoryValue`、`HistoryReadError`、`read_history_at_time`（自动续读 continuation point）、`read_history_modified` / `continue_history_modified`、`HistoryModifiedPage` / `HistoryModifiedValue` / `HistoryModificationInfo`、`read_history_processed`、`HistoryProcessedOptions`、`HistoryAggregate`、`HistoryAggregateConfiguration`、`read_event_history` / `read_event_history_with_filter`、`HistoryEventOptions`、`delete_event_history`、`update_history_data`、`delete_raw_modified_history`、`clear_modified_history`、`HistoryUpdateOutcome`、`HistoryUpdateError`。

## 验证

```bash
cargo test -p comm-opcua --lib server::history
cargo test -p comm-opcua --lib server::event_history
cargo test -p comm-opcua --lib server::auth
cargo test -p comm-opcua --test history
cargo test -p comm-opcua --test events
```

端到端测试覆盖：历史节点 `AccessLevel`/`UserAccessLevel` 的 HistoryRead/HistoryWrite 位、raw/modified/readAtTime/readProcessed 返回 DataValue 的 DataValue/Raw/Interpolated/Calculated 历史信息位（`BadNoData` 不设置信息位）、4 条不同源时间戳样本读回顺序与时间戳、源时间闭区间过滤、`returnBounds` 边界样本、`TimestampsToReturn::Server`、`numValuesPerNode=2` 分页与 continuation point 续读、非法 continuation point 返回 `BadContinuationPointInvalid`、采样间隔过滤（500ms 样本丢弃）、死区过滤（100→100.5 丢弃、→102 记录）、点位 `history=false` 与全局 `[history].enabled=false` 不暴露历史读取；`updateData` 的 Insert（重复返回 `BadEntryExists`）/Replace（缺失返回 `BadNoEntryExists`）/Update/Remove、逐条校验（类型不符 `BadTypeMismatch`、NaN/缺源时间戳 `BadInvalidArgument` 且合法值仍写入）、`deleteRawModified` 闭区间删除、空范围重复删除成功、非法范围与未启用历史点位被拒绝；`readAtTime` 插值（10@t0、20@t2 → 请求 t1 返回 15，设置 Interpolated 信息位）、保持值（simple bounds 返回 10，设置 Interpolated 信息位）、精确时间点（设置 Raw 信息位）、末尾保持、早于首条返回 `BadNoData` 与源时间戳；`readModified` 分页与 Insert/Replace/Update 类型、匿名用户名空、`clear_modified_history` 后 raw 仍保留而 modified 仅剩未清除样本；`readProcessed` 单桶 Average=2.5/Minimum=1/Maximum=4/Count=4（UInt32），单样本 TimeAverage 1005 个 1ms 桶的保持值与客户端自动续读分页，以及 `AggregateConfiguration` 端到端（Bad 样本占桶时长 10% 时默认质量 Uncertain，`percent_data_bad=10`→Bad、`percent_data_good=50`→Good，TimeAverage 斜率外推 1.5 vs 1.75）；单测 `aggregate_config_controls_quality_percentages_and_uncertain_values`、`aggregate_config_sloped_extrapolation_extends_time_average`、`aggregate_config_time_average_weights_hold_quality_duration`、`aggregate_config_reads_details_and_server_defaults`；SQLite 持久化覆盖：单测 `sqlite_round_trips_samples_modifications_and_deletes`（容量裁剪、Replace 修改元信息与用户名、clear_modified 保留 raw、区间删除、重开恢复）与 `sqlite_round_trips_events_custom_fields_and_deletes`（事件标准字段/自定义 Variant/NodeId、删除后重开为空），后台写线程用例 `sqlite_background_writer_flushes_while_store_stays_open`、`sqlite_background_writer_flushes_events_while_store_stays_open`、`queue_is_bounded_and_drops_oldest_commands`（`flush_sqlite` 后可被另一连接读取、队列满淘汰最旧命令与关闭后排空），端到端 `history_sqlite_persists_across_server_restart`（相对路径解析、服务端重启后 raw 与 modified 历史恢复）。事件历史端到端覆盖：两次阈值事件按每页 1 条自动续读返回（severity/source/message/EventId/Time/ReceiveTime）、`min_severity` WhereClause 过滤（700 读不到、600 全部返回）、`delete_event_history` 删除目标并返回未知 ID `BadEventIdUnknown`、删除后剩余事件正确且再次删空；`read_event_history_with_filter` 的 `Like` WhereClause 只返回 Message 匹配 `%42.500%` 的事件；单测 `like_pattern_supports_wildcards_classes_and_escaping`、`like_filter_matches_text_fields_and_rejects_invalid_patterns` 覆盖通配符/字符类/转义/非法模式与自定义文本字段；端到端补充 `IsNull(LocalTime)` 匹配 2 条、`IsNull(Message)` 匹配 0 条、`BitwiseAnd(Severity,0x200)` 匹配 2 条；端到端补充 `Cast(Severity->Double) >= 600.0` 匹配 2 条；端到端 `event_history_of_type_filter_matches_subtype_chain` 覆盖 `OfType` 匹配自定义子类型 `ProcessAlarm`、配置父类型 `ProcessEvent`、`BaseEventType` 且不匹配无关类型；单测 `is_null_and_bitwise_filters_work_and_invalid_cast_is_unsupported`、`cast_filter_feeds_comparison_and_like_with_converted_values` 与 `of_type_filter_matches_exact_and_configured_subtypes` 覆盖空字段、数值位运算、非整数拒绝、Cast 到 Double/String/UInt32 后参与比较/Like、根 Cast 拒绝、不支持 DataType 目标、ElementOperand 向后引用拒绝、OfType 精确/父/Base 匹配与非法操作数拒绝。

## 后续

1. 如上游后续暴露 `ServerInfo.capabilities` 可写入口，补充 HistoryServerCapabilities 能力节点；
2. 历史配置/点位历史开关热更新。