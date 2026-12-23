# History 原始历史读取（async-opcua 迁移版）

## 状态

**Raw 历史最小闭环已恢复**：服务端按 `[history]` / 点位 `history` 配置记录进程内样本，客户端可通过 `HistoryRead` raw 按时间范围、边界样本与 continuation point 分页读回。

当前实现范围（async-opcua 0.20.1）：

- **已实现**：内存环形缓冲（按点位容量淘汰 + 可选 `retention_secs` 保留期）、采样间隔 `sample_interval_ms`（全局 + 点位覆盖）、数值标量死区 `deadband`、`HistoryRead` raw 时间范围/`returnBounds`/`numValuesPerNode` 分页、`TimestampsToReturn`（Source/Server/Both/Neither）、点位 `Historizing` 与 `AccessLevel`/`UserAccessLevel` 的 `HistoryRead` 位、角色读权限联动（有 `security.users` 时跟随 `read_roles`）；
- **未实现**：`sqlite_path` 持久化（配置后启动直接报错，避免静默降级）、`HistoryUpdate`（`updateData` / `deleteRawModified`）、`readModified`（`isReadModified=true` 返回 `BadHistoryOperationUnsupported`）、`readProcessed` / `readAtTime`、事件历史 `readEvent` / `deleteEvent`、聚合配置；`HistoryServerCapabilities.AccessHistoryDataCapability` 等能力节点尚未置 true（async-opcua 0.20.1 `ServerBuilder`/`ServerHandle` 未暴露可在构建后修改 `ServerInfo.capabilities` 的公开入口）；
- 只记录服务端启动后由 `PointStore` 变化事件触发的样本（外部写入、Methods 写入、模拟源更新都经 `PointStore` 广播，因此都会记录）；初始值不自动写入历史。

## 配置

```toml
[history]
enabled = true
capacity = 1024
# retention_secs = 86400
# sample_interval_ms = 500
# sqlite_path 当前不支持，配置后启动报错
```

点位可通过 `history = false` 单独关闭；`sample_interval_ms` 可覆盖全局采样间隔；`deadband` 为绝对死区，仅数值型标量生效（Int64 对按 i128 精确求差），质量变化时始终记录。

- `capacity` 每个点位独立计数，默认 1024；
- `retention_secs` 按样本源时间戳淘汰；省略时只受容量限制；
- 单页最多返回 1000 条，`numValuesPerNode = 0` 视为 1000，超出通过 continuation point 续读；
- `returnBounds=true` 时在起始时间前补最近一条、结束时间后补最近一条（与范围内样本去重合并后分页）。

## 实现位置

- `crates/comm-opcua/src/server/history.rs`：`HistoryStore`（配置解析、内存记录/过滤/死区/保留期、分页读取）；
- `crates/comm-opcua/src/server/lifecycle.rs`：启动时构造 `HistoryStore` 并挂入 `ServerShared`；点位节点设置 `Historizing` 与 `HISTORY_READ` 访问位；`point_store_watcher` 收到 `RuntimeEvent::PointChanged` 后调用 `HistoryStore::record`；
- `crates/comm-opcua/src/server/node_manager.rs`：`LabNodeManagerImpl::history_read_raw_modified` 覆写，解析 `ReadRawModifiedDetails`、校验延续点并返回 `HistoryData`；
- `crates/comm-opcua/src/server/auth.rs`：`NodePolicy` 记录点位是否启用历史，`effective_user_access_level` 在角色允许读且点位启用历史时保留 `HistoryRead` 位；
- `crates/comm-opcua/src/client/history.rs`：`read_history_raw` / `continue_history_raw`、`HistoryReadOptions`、`HistoryReadPage`、`HistoryValue`、`HistoryReadError`。

## 验证

```bash
cargo test -p comm-opcua --lib server::history
cargo test -p comm-opcua --lib server::auth
cargo test -p comm-opcua --test history
```

端到端测试覆盖：历史节点 `AccessLevel`/`UserAccessLevel` 的 HistoryRead 位、4 条不同源时间戳样本读回顺序与时间戳、源时间闭区间过滤、`returnBounds` 边界样本、`TimestampsToReturn::Server`、`numValuesPerNode=2` 分页与 continuation point 续读、非法 continuation point 返回 `BadContinuationPointInvalid`、采样间隔过滤（500ms 样本丢弃）、死区过滤（100→100.5 丢弃、→102 记录）、点位 `history=false` 与全局 `[history].enabled=false` 不暴露历史读取。

## 后续

1. 迁移 `HistoryUpdate` / `readModified`（修改元信息）与事件历史；
2. 评估 SQLite 持久化（旧实现可参考 Git 历史，但当前版本已明确拒绝 `sqlite_path`）；
3. 如上游后续暴露 `ServerInfo.capabilities` 可写入口，补充 HistoryServerCapabilities 能力节点；
4. 历史采样当前依赖 `PointStore` 广播接收端，后续如出现高吞吐场景再评估独立采样线程/批量落盘。