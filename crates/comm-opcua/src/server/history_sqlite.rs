//! 历史数据 SQLite 持久化。
//!
//! 样本与事件通过有界队列交给后台写线程批量落盘（`WAL` + 事务批提交），
//! 启动时按 `[history]` 的容量与保留期恢复；内存窗口仍是读路径来源。

use std::{
    collections::{BTreeMap, HashMap, VecDeque},
    fmt, fs,
    io::Cursor,
    path::{Path, PathBuf},
    sync::{
        Arc, Condvar, Mutex,
        mpsc::{SyncSender, sync_channel},
    },
    thread::{self, JoinHandle},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use anyhow::{Context, Result};
use comm_core::{PointQuality, PointValue};
use opcua::types::{
    BinaryDecodable, BinaryEncodable, ContextOwned, HistoryUpdateType, NodeId, Variant,
};
use rusqlite::{Connection, params};

use crate::server::event_history::HistoryEventRecord;
use crate::server::history::{HistoryModification, HistorySample};

/// 后台写队列容量；队列满时淘汰最旧命令，避免慢磁盘阻塞协议线程。
const HISTORY_QUEUE_CAPACITY: usize = 4096;
/// 单次 SQLite 事务最多合并的命令数。
const HISTORY_BATCH_SIZE: usize = 128;

/// 打开并初始化 SQLite 历史后端；未配置 `sqlite_path` 时返回 `None`。
pub(crate) fn open_from_config(
    points: &comm_points::PointsConfig,
    base_dir: &Path,
) -> Result<Option<HistorySqlite>> {
    let Some(raw_path) = points
        .history
        .sqlite_path
        .as_deref()
        .map(str::trim)
        .filter(|path| !path.is_empty())
    else {
        return Ok(None);
    };
    let path = resolve_history_path(base_dir, raw_path);
    if let Some(parent) = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
    {
        fs::create_dir_all(parent)
            .with_context(|| format!("创建 History 目录失败: {}", parent.display()))?;
    }
    let connection = Connection::open(&path)
        .with_context(|| format!("打开 History SQLite 失败: {}", path.display()))?;
    configure_connection(&connection)?;
    init_schema(&connection)?;
    let connection = Arc::new(Mutex::new(connection));
    let capacity = points.history.capacity.max(1);
    let retention = points.history.retention_secs.map(Duration::from_secs);
    let writer = HistoryWriter::spawn(Arc::clone(&connection), capacity, retention)
        .context("启动 History SQLite 写线程失败")?;
    Ok(Some(HistorySqlite {
        connection,
        writer,
        capacity,
        retention,
        path,
    }))
}

fn resolve_history_path(base_dir: &Path, raw: &str) -> PathBuf {
    let path = Path::new(raw);
    if path.is_absolute() {
        path.to_owned()
    } else {
        base_dir.join(path)
    }
}

fn configure_connection(connection: &Connection) -> Result<()> {
    connection
        .busy_timeout(Duration::from_millis(500))
        .context("设置 History SQLite busy_timeout 失败")?;
    connection
        .execute_batch("PRAGMA journal_mode=WAL; PRAGMA synchronous=NORMAL;")
        .context("配置 History SQLite 失败")?;
    // 允许定期 `incremental_vacuum` 归还过期清理释放的页；已有库需一次 VACUUM 切换模式。
    let auto_vacuum: i64 = connection
        .query_row("PRAGMA auto_vacuum", [], |row| row.get(0))
        .context("读取 History SQLite auto_vacuum 失败")?;
    if auto_vacuum != 2 {
        connection
            .execute_batch("PRAGMA auto_vacuum=INCREMENTAL; VACUUM;")
            .context("启用 History SQLite 增量回收失败")?;
    }
    Ok(())
}

fn init_schema(connection: &Connection) -> Result<()> {
    connection
        .execute_batch(
            "CREATE TABLE IF NOT EXISTS history_samples (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                point_id TEXT NOT NULL,
                timestamp_ns INTEGER NOT NULL,
                received_at_ns INTEGER NOT NULL DEFAULT 0,
                value_json TEXT NOT NULL,
                quality INTEGER NOT NULL,
                has_modification INTEGER NOT NULL DEFAULT 1,
                update_type INTEGER NOT NULL DEFAULT 1,
                modification_time_ns INTEGER NOT NULL DEFAULT 0,
                user_name TEXT NOT NULL DEFAULT ''
            );
            CREATE UNIQUE INDEX IF NOT EXISTS idx_history_samples_point_time_unique
                ON history_samples (point_id, timestamp_ns);
            CREATE TABLE IF NOT EXISTS history_event_records (
                event_id BLOB PRIMARY KEY,
                source TEXT NOT NULL,
                source_name TEXT NOT NULL,
                event_type_blob BLOB NOT NULL,
                source_node_blob BLOB NOT NULL,
                time_ns INTEGER NOT NULL,
                receive_time_ns INTEGER NOT NULL,
                locale TEXT NOT NULL,
                message TEXT NOT NULL,
                severity INTEGER NOT NULL,
                fields_blob BLOB NOT NULL
            );
            CREATE INDEX IF NOT EXISTS idx_history_event_records_source_time
                ON history_event_records (source, time_ns);",
        )
        .context("创建 History SQLite 表失败")?;
    ensure_columns(connection)?;
    ensure_indexes(connection)
}

/// 依赖旧库补列之后才能创建的索引（`received_at_ns` 可能只在 `ensure_columns` 后存在）。
fn ensure_indexes(connection: &Connection) -> Result<()> {
    connection
        .execute_batch(
            "CREATE INDEX IF NOT EXISTS idx_history_samples_received
                ON history_samples (received_at_ns);
             CREATE INDEX IF NOT EXISTS idx_history_event_records_receive
                ON history_event_records (receive_time_ns);",
        )
        .context("创建 History SQLite 保留期索引失败")
}

fn ensure_columns(connection: &Connection) -> Result<()> {
    let existing = connection
        .prepare("PRAGMA table_info(history_samples)")?
        .query_map([], |row| row.get::<_, String>(1))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    for (name, definition) in [
        ("received_at_ns", "INTEGER NOT NULL DEFAULT 0"),
        ("has_modification", "INTEGER NOT NULL DEFAULT 1"),
        ("modification_time_ns", "INTEGER NOT NULL DEFAULT 0"),
        ("user_name", "TEXT NOT NULL DEFAULT ''"),
    ] {
        if !existing.iter().any(|column| column == name) {
            connection
                .execute(
                    &format!("ALTER TABLE history_samples ADD COLUMN {name} {definition}"),
                    [],
                )
                .with_context(|| format!("补充 History SQLite 列失败: {name}"))?;
        }
    }
    Ok(())
}

pub(crate) struct HistorySqlite {
    connection: Arc<Mutex<Connection>>,
    writer: HistoryWriter,
    capacity: usize,
    retention: Option<Duration>,
    #[allow(dead_code)]
    path: PathBuf,
}

impl HistorySqlite {
    fn cutoff_ns(&self, now: SystemTime) -> Option<i64> {
        self.retention
            .and_then(|retention| now.checked_sub(retention))
            .map(unix_ns)
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Connection> {
        self.connection.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// 恢复每个启用点位最近的样本（按源时间升序）。
    pub(crate) fn load_samples(
        &self,
        enabled_points: &std::collections::HashSet<String>,
    ) -> Result<HashMap<String, Vec<HistorySample>>> {
        let cutoff = self.cutoff_ns(SystemTime::now()).unwrap_or(i64::MIN);
        let limit = i64::try_from(self.capacity).unwrap_or(i64::MAX);
        let connection = self.lock();
        let mut statement = connection.prepare(
            "SELECT point_id, timestamp_ns, received_at_ns, value_json, quality,
                    has_modification, update_type, modification_time_ns, user_name
             FROM (
                 SELECT point_id, timestamp_ns, received_at_ns, value_json, quality,
                        has_modification, update_type, modification_time_ns, user_name,
                        ROW_NUMBER() OVER (
                            PARTITION BY point_id ORDER BY timestamp_ns DESC
                        ) AS rn
                 FROM history_samples
                 WHERE (received_at_ns > 0 AND received_at_ns >= ?1)
                    OR (received_at_ns = 0 AND timestamp_ns >= ?1)
             )
             WHERE rn <= ?2
             ORDER BY point_id ASC, timestamp_ns ASC",
        )?;
        let rows = statement.query_map(params![cutoff, limit], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, i64>(1)?,
                row.get::<_, i64>(2)?,
                row.get::<_, String>(3)?,
                row.get::<_, u8>(4)?,
                row.get::<_, u8>(5)?,
                row.get::<_, u8>(6)?,
                row.get::<_, i64>(7)?,
                row.get::<_, String>(8)?,
            ))
        })?;
        let mut points: HashMap<String, Vec<HistorySample>> = HashMap::new();
        for row in rows {
            let (
                point_id,
                timestamp_ns,
                received_at_ns,
                value_json,
                quality,
                has_modification,
                update_type,
                modification_time_ns,
                user_name,
            ) = row?;
            if !enabled_points.contains(&point_id) {
                continue;
            }
            let value = match serde_json::from_str::<PointValue>(&value_json) {
                Ok(value) => value,
                Err(error) => {
                    comm_core::log_err!(
                        "[History] 跳过无法解析的 SQLite 样本 point={point_id}: {error}"
                    );
                    continue;
                }
            };
            let timestamp = system_time_from_ns(timestamp_ns);
            let received_at = if received_at_ns > 0 {
                system_time_from_ns(received_at_ns)
            } else {
                timestamp
            };
            let modification = (has_modification != 0).then(|| HistoryModification {
                update_type: update_type_from_code(update_type),
                modification_time: if modification_time_ns != 0 {
                    system_time_from_ns(modification_time_ns)
                } else {
                    timestamp
                },
                user_name: (!user_name.is_empty()).then_some(user_name),
            });
            points.entry(point_id).or_default().push(HistorySample {
                timestamp,
                received_at,
                value,
                quality: quality_from_code(quality),
                modification,
            });
        }
        Ok(points)
    }

    /// 把写入或覆盖样本的命令交给后台写线程（立即返回）。
    pub(crate) fn upsert_sample(&self, point_id: &str, sample: &HistorySample) {
        self.writer.send(HistoryCommand::UpsertSample {
            point_id: point_id.to_owned(),
            sample: sample.clone(),
        });
    }

    pub(crate) fn delete_sample(&self, point_id: &str, timestamp: SystemTime) {
        self.writer.send(HistoryCommand::DeleteSample {
            point_id: point_id.to_owned(),
            timestamp,
        });
    }

    pub(crate) fn delete_sample_range(
        &self,
        point_id: &str,
        start: Option<SystemTime>,
        end: Option<SystemTime>,
    ) {
        self.writer.send(HistoryCommand::DeleteSampleRange {
            point_id: point_id.to_owned(),
            start,
            end,
        });
    }

    pub(crate) fn clear_sample_modifications(
        &self,
        point_id: &str,
        start: Option<SystemTime>,
        end: Option<SystemTime>,
    ) {
        self.writer.send(HistoryCommand::ClearSampleModifications {
            point_id: point_id.to_owned(),
            start,
            end,
        });
    }

    /// 启动时恢复事件历史。
    pub(crate) fn load_events(
        &self,
        capacity: usize,
    ) -> Result<HashMap<String, VecDeque<HistoryEventRecord>>> {
        let cutoff = self.cutoff_ns(SystemTime::now()).unwrap_or(i64::MIN);
        let limit = i64::try_from(capacity).unwrap_or(i64::MAX);
        let connection = self.lock();
        let mut statement = connection.prepare(
            "SELECT event_id, source, source_name, event_type_blob, source_node_blob,
                    time_ns, receive_time_ns, locale, message, severity, fields_blob
             FROM (
                 SELECT event_id, source, source_name, event_type_blob, source_node_blob,
                        time_ns, receive_time_ns, locale, message, severity, fields_blob,
                        ROW_NUMBER() OVER (
                            PARTITION BY source
                            ORDER BY time_ns DESC, receive_time_ns DESC, event_id DESC
                        ) AS rn
                 FROM history_event_records
                 WHERE (receive_time_ns != 0 AND receive_time_ns >= ?1)
                    OR (receive_time_ns = 0 AND time_ns >= ?1)
             )
             WHERE rn <= ?2
             ORDER BY time_ns ASC, receive_time_ns ASC, event_id ASC",
        )?;
        let rows = statement.query_map(params![cutoff, limit], |row| {
            Ok((
                row.get::<_, Vec<u8>>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, Vec<u8>>(3)?,
                row.get::<_, Vec<u8>>(4)?,
                row.get::<_, i64>(5)?,
                row.get::<_, i64>(6)?,
                row.get::<_, String>(7)?,
                row.get::<_, String>(8)?,
                row.get::<_, u16>(9)?,
                row.get::<_, Vec<u8>>(10)?,
            ))
        })?;
        let mut events: HashMap<String, VecDeque<HistoryEventRecord>> = HashMap::new();
        for row in rows {
            let (
                event_id,
                source,
                source_name,
                event_type_blob,
                source_node_blob,
                time_ns,
                receive_time_ns,
                locale,
                message,
                severity,
                fields_blob,
            ) = row?;
            let event_type = match decode_node_id(&event_type_blob) {
                Ok(node) => node,
                Err(error) => {
                    comm_core::log_err!("[History] 跳过无法解析的 SQLite 事件类型: {error:#}");
                    continue;
                }
            };
            let source_node = match decode_node_id(&source_node_blob) {
                Ok(node) => node,
                Err(error) => {
                    comm_core::log_err!("[History] 跳过无法解析的 SQLite 事件源节点: {error:#}");
                    continue;
                }
            };
            let fields = match decode_fields(&fields_blob) {
                Ok(fields) => fields,
                Err(error) => {
                    comm_core::log_err!("[History] 跳过无法解析的 SQLite 事件字段: {error:#}");
                    continue;
                }
            };
            events
                .entry(source.clone())
                .or_default()
                .push_back(HistoryEventRecord {
                    event_id,
                    event_type,
                    source_node,
                    source_name,
                    time: system_time_from_ns(time_ns),
                    receive_time: if receive_time_ns != 0 {
                        system_time_from_ns(receive_time_ns)
                    } else {
                        system_time_from_ns(time_ns)
                    },
                    locale,
                    message,
                    severity,
                    fields,
                });
        }
        Ok(events)
    }

    pub(crate) fn insert_event(&self, source_id: &str, record: &HistoryEventRecord) {
        self.writer.send(HistoryCommand::InsertEvent {
            source_id: source_id.to_owned(),
            record: record.clone(),
        });
    }

    /// 删除单条持久化事件；同步等待后台写线程返回是否确实删除了一条记录。
    pub(crate) fn delete_event(&self, source_id: &str, event_id: &[u8]) -> bool {
        let (reply, response) = sync_channel(1);
        self.writer.send(HistoryCommand::DeleteEvent {
            source_id: source_id.to_owned(),
            event_id: event_id.to_vec(),
            reply,
        });
        response.recv().unwrap_or(false)
    }

    /// 等待此前排队的 SQLite 写入全部提交。
    pub(crate) fn flush(&self) {
        let (reply, response) = sync_channel(1);
        self.writer.send(HistoryCommand::Flush(reply));
        let _ = response.recv();
    }

    /// 通知后台写线程全局清扫两张表中按接收时间已超过保留期的行。
    ///
    /// 与逐条 upsert 时的定点清理互补，保证停写点位与空闲事件源也能释放磁盘空间。
    pub(crate) fn sweep_expired_at(&self, now: SystemTime) {
        self.writer.send(HistoryCommand::SweepExpired { now });
    }
}

#[derive(Debug)]
enum HistoryCommand {
    UpsertSample {
        point_id: String,
        sample: HistorySample,
    },
    DeleteSample {
        point_id: String,
        timestamp: SystemTime,
    },
    DeleteSampleRange {
        point_id: String,
        start: Option<SystemTime>,
        end: Option<SystemTime>,
    },
    ClearSampleModifications {
        point_id: String,
        start: Option<SystemTime>,
        end: Option<SystemTime>,
    },
    InsertEvent {
        source_id: String,
        record: HistoryEventRecord,
    },
    DeleteEvent {
        source_id: String,
        event_id: Vec<u8>,
        reply: SyncSender<bool>,
    },
    SweepExpired {
        now: SystemTime,
    },
    Flush(SyncSender<bool>),
}

struct HistoryQueueState {
    commands: VecDeque<HistoryCommand>,
    closed: bool,
    dropped: u64,
}

struct HistoryQueue {
    capacity: usize,
    state: Mutex<HistoryQueueState>,
    ready: Condvar,
}

impl HistoryQueue {
    fn new(capacity: usize) -> Self {
        Self {
            capacity: capacity.max(1),
            state: Mutex::new(HistoryQueueState {
                commands: VecDeque::new(),
                closed: false,
                dropped: 0,
            }),
            ready: Condvar::new(),
        }
    }

    /// 返回累计丢弃数（本次发生了淘汰时）；队列已关闭时返回 `None`。
    fn push(&self, command: HistoryCommand) -> Option<u64> {
        let mut state = self.state.lock().unwrap_or_else(|error| error.into_inner());
        if state.closed {
            return None;
        }
        let dropped = if state.commands.len() >= self.capacity {
            state.commands.pop_front();
            state.dropped += 1;
            Some(state.dropped)
        } else {
            None
        };
        state.commands.push_back(command);
        drop(state);
        self.ready.notify_one();
        dropped
    }

    fn pop(&self) -> Option<HistoryCommand> {
        let mut state = self.state.lock().unwrap_or_else(|error| error.into_inner());
        loop {
            if let Some(command) = state.commands.pop_front() {
                return Some(command);
            }
            if state.closed {
                return None;
            }
            state = self
                .ready
                .wait(state)
                .unwrap_or_else(|error| error.into_inner());
        }
    }

    fn try_pop(&self) -> Option<HistoryCommand> {
        self.state
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .commands
            .pop_front()
    }

    fn close(&self) {
        let mut state = self.state.lock().unwrap_or_else(|error| error.into_inner());
        state.closed = true;
        drop(state);
        self.ready.notify_all();
    }

    #[cfg(test)]
    fn len(&self) -> usize {
        self.state
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .commands
            .len()
    }

    #[cfg(test)]
    fn dropped(&self) -> u64 {
        self.state
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .dropped
    }
}

struct HistoryWriter {
    queue: Arc<HistoryQueue>,
    handle: Option<JoinHandle<()>>,
}

impl fmt::Debug for HistoryWriter {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("HistoryWriter")
    }
}

impl HistoryWriter {
    fn spawn(
        connection: Arc<Mutex<Connection>>,
        capacity: usize,
        retention: Option<Duration>,
    ) -> Result<Self> {
        let queue = Arc::new(HistoryQueue::new(HISTORY_QUEUE_CAPACITY));
        let worker_queue = Arc::clone(&queue);
        let handle = thread::Builder::new()
            .name("history-sqlite".to_owned())
            .spawn(move || writer_loop(worker_queue, connection, capacity, retention))
            .context("启动 History SQLite 写线程失败")?;
        Ok(Self {
            queue,
            handle: Some(handle),
        })
    }

    fn send(&self, command: HistoryCommand) {
        if let Some(dropped) = self.queue.push(command)
            && (dropped == 1 || dropped.is_multiple_of(1000))
        {
            comm_core::log_err!("[History] SQLite 队列满，已丢弃最旧变更，累计 {dropped} 条");
        }
    }
}

impl Drop for HistoryWriter {
    fn drop(&mut self) {
        self.queue.close();
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

fn writer_loop(
    queue: Arc<HistoryQueue>,
    connection: Arc<Mutex<Connection>>,
    capacity: usize,
    retention: Option<Duration>,
) {
    let mut batch = Vec::with_capacity(HISTORY_BATCH_SIZE);
    while let Some(command) = queue.pop() {
        batch.push(command);
        while batch.len() < HISTORY_BATCH_SIZE {
            let Some(command) = queue.try_pop() else {
                break;
            };
            batch.push(command);
        }
        let mut connection = connection.lock().unwrap_or_else(|error| error.into_inner());
        match write_batch(&mut connection, &batch, capacity, retention) {
            Ok(replies) => send_replies(replies),
            Err(error) => {
                comm_core::log_err!("[History] SQLite 批量写入失败，改为逐条重试: {error:#}");
                for command in &batch {
                    match write_batch(
                        &mut connection,
                        std::slice::from_ref(command),
                        capacity,
                        retention,
                    ) {
                        Ok(replies) => send_replies(replies),
                        Err(error) => {
                            comm_core::log_err!("[History] SQLite 写入失败: {error:#}");
                        }
                    }
                }
            }
        }
        drop(connection);
        batch.clear();
    }
}

fn send_replies(replies: Vec<(SyncSender<bool>, bool)>) {
    for (reply, value) in replies {
        let _ = reply.send(value);
    }
}

fn write_batch(
    connection: &mut Connection,
    commands: &[HistoryCommand],
    capacity: usize,
    retention: Option<Duration>,
) -> Result<Vec<(SyncSender<bool>, bool)>> {
    let transaction = connection.transaction()?;
    let now = SystemTime::now();
    let mut replies = Vec::new();
    let mut swept = false;
    for command in commands {
        match command {
            HistoryCommand::UpsertSample { point_id, sample } => {
                apply_upsert_sample(&transaction, capacity, retention, now, point_id, sample)?;
            }
            HistoryCommand::DeleteSample {
                point_id,
                timestamp,
            } => {
                transaction.execute(
                    "DELETE FROM history_samples WHERE point_id = ?1 AND timestamp_ns = ?2",
                    params![point_id, unix_ns(*timestamp)],
                )?;
            }
            HistoryCommand::DeleteSampleRange {
                point_id,
                start,
                end,
            } => {
                transaction.execute(
                    "DELETE FROM history_samples
                     WHERE point_id = ?1
                       AND timestamp_ns >= ?2
                       AND timestamp_ns <= ?3",
                    params![
                        point_id,
                        start.map(unix_ns).unwrap_or(i64::MIN),
                        end.map(unix_ns).unwrap_or(i64::MAX)
                    ],
                )?;
            }
            HistoryCommand::ClearSampleModifications {
                point_id,
                start,
                end,
            } => {
                transaction.execute(
                    "UPDATE history_samples
                     SET has_modification = 0, update_type = 0, modification_time_ns = 0, user_name = ''
                     WHERE point_id = ?1
                       AND has_modification != 0
                       AND timestamp_ns >= ?2
                       AND timestamp_ns <= ?3",
                    params![
                        point_id,
                        start.map(unix_ns).unwrap_or(i64::MIN),
                        end.map(unix_ns).unwrap_or(i64::MAX)
                    ],
                )?;
            }
            HistoryCommand::InsertEvent { source_id, record } => {
                apply_insert_event(&transaction, capacity, retention, now, source_id, record)?;
            }
            HistoryCommand::DeleteEvent {
                source_id,
                event_id,
                reply,
            } => {
                let deleted = transaction.execute(
                    "DELETE FROM history_event_records WHERE source = ?1 AND event_id = ?2",
                    params![source_id, event_id],
                )? > 0;
                replies.push((reply.clone(), deleted));
            }
            HistoryCommand::SweepExpired { now } => {
                if let Some(cutoff) = retention
                    .and_then(|retention| now.checked_sub(retention))
                    .map(unix_ns)
                {
                    transaction.execute(
                        "DELETE FROM history_samples
                         WHERE (received_at_ns > 0 AND received_at_ns < ?1)
                            OR (received_at_ns = 0 AND timestamp_ns < ?1)",
                        params![cutoff],
                    )?;
                    transaction.execute(
                        "DELETE FROM history_event_records
                         WHERE (receive_time_ns != 0 AND receive_time_ns < ?1)
                            OR (receive_time_ns = 0 AND time_ns < ?1)",
                        params![cutoff],
                    )?;
                    swept = true;
                }
            }
            HistoryCommand::Flush(reply) => {
                replies.push((reply.clone(), true));
            }
        }
    }
    transaction.commit()?;
    if swept {
        // 维护发生在事务提交之后，失败只记录日志，不能向上传播触发整批命令重放
        // （DeleteEvent 的返回值等非幂等结果会因此失真）；忙时留待下一轮清扫重试。
        if let Err(error) =
            connection.execute_batch("PRAGMA incremental_vacuum; PRAGMA wal_checkpoint(TRUNCATE);")
        {
            comm_core::log_err!("[History] SQLite 过期清理维护失败: {error}");
        }
    }
    Ok(replies)
}

fn apply_upsert_sample(
    connection: &Connection,
    capacity: usize,
    retention: Option<Duration>,
    now: SystemTime,
    point_id: &str,
    sample: &HistorySample,
) -> Result<()> {
    let value_json = serde_json::to_string(&sample.value).context("序列化历史样本失败")?;
    let (has_modification, update_type, modification_time_ns, user_name) =
        match &sample.modification {
            Some(modification) => (
                1u8,
                update_type_code(modification.update_type),
                unix_ns(modification.modification_time),
                modification.user_name.clone().unwrap_or_default(),
            ),
            None => (0u8, 0u8, 0i64, String::new()),
        };
    connection
        .execute(
            "INSERT OR REPLACE INTO history_samples (
            point_id, timestamp_ns, received_at_ns, value_json, quality,
            has_modification, update_type, modification_time_ns, user_name
         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
            params![
                point_id,
                unix_ns(sample.timestamp),
                unix_ns(sample.received_at),
                value_json,
                quality_code(sample.quality),
                has_modification,
                update_type,
                modification_time_ns,
                user_name,
            ],
        )
        .context("写入历史样本失败")?;
    if let Some(cutoff) = retention
        .and_then(|retention| now.checked_sub(retention))
        .map(unix_ns)
    {
        connection.execute(
            "DELETE FROM history_samples
             WHERE point_id = ?1
               AND ((received_at_ns > 0 AND received_at_ns < ?2)
                 OR (received_at_ns = 0 AND timestamp_ns < ?2))",
            params![point_id, cutoff],
        )?;
    }
    let capacity = i64::try_from(capacity).unwrap_or(i64::MAX);
    connection.execute(
        "DELETE FROM history_samples
         WHERE point_id = ?1
           AND timestamp_ns <= (
               SELECT timestamp_ns FROM history_samples
               WHERE point_id = ?1
               ORDER BY timestamp_ns DESC
               LIMIT 1 OFFSET ?2
           )",
        params![point_id, capacity],
    )?;
    Ok(())
}

fn apply_insert_event(
    connection: &Connection,
    capacity: usize,
    retention: Option<Duration>,
    now: SystemTime,
    source_id: &str,
    record: &HistoryEventRecord,
) -> Result<()> {
    let event_type = encode_node_id(&record.event_type)?;
    let source_node = encode_node_id(&record.source_node)?;
    let fields = encode_fields(&record.fields)?;
    let time_ns = unix_ns(record.time);
    connection
        .execute(
            "INSERT OR REPLACE INTO history_event_records (
                event_id, source, source_name, event_type_blob, source_node_blob,
                time_ns, receive_time_ns, locale, message, severity, fields_blob
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
            params![
                record.event_id,
                source_id,
                record.source_name,
                event_type,
                source_node,
                time_ns,
                unix_ns(record.receive_time),
                record.locale,
                record.message,
                record.severity,
                fields,
            ],
        )
        .context("写入事件历史失败")?;
    if let Some(cutoff) = retention
        .and_then(|retention| now.checked_sub(retention))
        .map(unix_ns)
    {
        connection.execute(
            "DELETE FROM history_event_records
             WHERE source = ?1
               AND ((receive_time_ns != 0 AND receive_time_ns < ?2)
                 OR (receive_time_ns = 0 AND time_ns < ?2))",
            params![source_id, cutoff],
        )?;
    }
    let capacity = i64::try_from(capacity).unwrap_or(i64::MAX);
    connection.execute(
        "DELETE FROM history_event_records
         WHERE source = ?1
           AND event_id IN (
               SELECT event_id FROM history_event_records
               WHERE source = ?1
               ORDER BY time_ns DESC, receive_time_ns DESC, event_id DESC
               LIMIT -1 OFFSET ?2
           )",
        params![source_id, capacity],
    )?;
    Ok(())
}

fn unix_ns(time: SystemTime) -> i64 {
    let nanos = match time.duration_since(UNIX_EPOCH) {
        Ok(duration) => i128::try_from(duration.as_nanos()).unwrap_or(i128::MAX),
        Err(error) => -i128::try_from(error.duration().as_nanos()).unwrap_or(i128::MAX),
    };
    i64::try_from(nanos).unwrap_or(if nanos < 0 { i64::MIN } else { i64::MAX })
}

fn system_time_from_ns(nanos: i64) -> SystemTime {
    if nanos >= 0 {
        UNIX_EPOCH + Duration::from_nanos(nanos.cast_unsigned())
    } else {
        UNIX_EPOCH - Duration::from_nanos(nanos.unsigned_abs())
    }
}

fn quality_code(quality: PointQuality) -> u8 {
    match quality {
        PointQuality::Good => 0,
        PointQuality::Uncertain => 1,
        PointQuality::Bad => 2,
    }
}

fn quality_from_code(code: u8) -> PointQuality {
    match code {
        1 => PointQuality::Uncertain,
        2 => PointQuality::Bad,
        _ => PointQuality::Good,
    }
}

fn update_type_code(update_type: HistoryUpdateType) -> u8 {
    match update_type {
        HistoryUpdateType::Insert => 1,
        HistoryUpdateType::Replace => 2,
        HistoryUpdateType::Update => 3,
        HistoryUpdateType::Delete => 4,
    }
}

fn update_type_from_code(code: u8) -> HistoryUpdateType {
    match code {
        2 => HistoryUpdateType::Replace,
        3 => HistoryUpdateType::Update,
        4 => HistoryUpdateType::Delete,
        _ => HistoryUpdateType::Insert,
    }
}

fn encode_node_id(node_id: &NodeId) -> Result<Vec<u8>> {
    let ctx_owned = ContextOwned::default();
    let mut bytes = Vec::new();
    BinaryEncodable::encode(node_id, &mut bytes, &ctx_owned.context())
        .context("编码事件 NodeId 失败")?;
    Ok(bytes)
}

fn decode_node_id(bytes: &[u8]) -> Result<NodeId> {
    let ctx_owned = ContextOwned::default();
    let mut cursor = Cursor::new(bytes);
    NodeId::decode(&mut cursor, &ctx_owned.context()).context("解码事件 NodeId 失败")
}

fn encode_fields(fields: &BTreeMap<String, Variant>) -> Result<Vec<u8>> {
    let ctx_owned = ContextOwned::default();
    let ctx = ctx_owned.context();
    let mut bytes = Vec::new();
    let count = u32::try_from(fields.len()).unwrap_or(u32::MAX);
    bytes.extend_from_slice(&count.to_le_bytes());
    for (name, value) in fields {
        let name_bytes = name.as_bytes();
        let name_len = u32::try_from(name_bytes.len()).unwrap_or(u32::MAX);
        bytes.extend_from_slice(&name_len.to_le_bytes());
        bytes.extend_from_slice(name_bytes);
        let mut value_bytes = Vec::new();
        BinaryEncodable::encode(value, &mut value_bytes, &ctx).context("编码事件字段值失败")?;
        let value_len = u32::try_from(value_bytes.len()).unwrap_or(u32::MAX);
        bytes.extend_from_slice(&value_len.to_le_bytes());
        bytes.extend_from_slice(&value_bytes);
    }
    Ok(bytes)
}

fn decode_fields(bytes: &[u8]) -> Result<BTreeMap<String, Variant>> {
    let ctx_owned = ContextOwned::default();
    let ctx = ctx_owned.context();
    let mut offset = 0usize;
    let read_u32 = |bytes: &[u8], offset: &mut usize| -> Result<usize> {
        let end = offset.checked_add(4).context("事件字段长度越界")?;
        let slice = bytes.get(*offset..end).context("事件字段长度越界")?;
        let value = u32::from_le_bytes(slice.try_into().context("事件字段长度无效")?);
        *offset = end;
        usize::try_from(value).context("事件字段长度溢出")
    };
    let count = read_u32(bytes, &mut offset)?;
    let mut fields = BTreeMap::new();
    for _ in 0..count {
        let name_len = read_u32(bytes, &mut offset)?;
        let name_end = offset.checked_add(name_len).context("事件字段名越界")?;
        let name = std::str::from_utf8(bytes.get(offset..name_end).context("事件字段名越界")?)
            .context("事件字段名不是 UTF-8")?
            .to_owned();
        offset = name_end;
        let value_len = read_u32(bytes, &mut offset)?;
        let value_end = offset.checked_add(value_len).context("事件字段值越界")?;
        let value_bytes = bytes.get(offset..value_end).context("事件字段值越界")?;
        offset = value_end;
        let mut cursor = Cursor::new(value_bytes);
        let value = Variant::decode(&mut cursor, &ctx).context("解码事件字段值失败")?;
        fields.insert(name, value);
    }
    Ok(fields)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn queue_is_bounded_and_drops_oldest_commands() {
        let queue = HistoryQueue::new(2);
        let (reply, _response) = sync_channel(1);
        let command = || HistoryCommand::Flush(reply.clone());
        assert_eq!(queue.push(command()), None);
        assert_eq!(queue.push(command()), None);
        assert_eq!(queue.len(), 2);
        assert_eq!(queue.push(command()), Some(1));
        assert_eq!(queue.len(), 2);
        assert_eq!(queue.dropped(), 1);
        assert!(queue.pop().is_some());
        assert!(queue.pop().is_some());
        queue.close();
        assert!(queue.pop().is_none());
        assert!(queue.push(command()).is_none());
    }
}
