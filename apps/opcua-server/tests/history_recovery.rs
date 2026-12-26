//! SQLite 历史断电恢复进程级测试：强杀真实 `opcua-server` 后，数据库应保持
//! `integrity_check=ok`，已落盘样本可恢复，重启用同一 SQLite 文件继续服务。

mod common;

use std::{
    path::Path,
    process::Child,
    time::{Duration, SystemTime},
};

use anyhow::{Context, Result, bail};
use comm_opcua::{
    client::{
        ClientHandle, HistoryReadOptions, NodeRef, continue_history_raw, read_history_raw,
        resolve_namespace, update_history_data,
    },
    mapping::system_time_to_datetime,
};
use common::{NAMESPACE_URI, TempConfig, free_port, spawn_server, wait_connectable};
use opcua::types::{DataValue, PerformUpdateType, StatusCode, Variant};

struct ChildGuard(Option<Child>);

impl ChildGuard {
    fn new(child: Child) -> Self {
        Self(Some(child))
    }

    /// 模拟断电：直接强杀进程（SIGKILL），不走优雅退出与 flush。
    fn kill_abruptly(mut self) -> Result<()> {
        let mut child = self.0.take().context("子进程句柄缺失")?;
        child.kill().context("强杀 Server 子进程失败")?;
        let status = child.wait().context("等待 Server 子进程退出失败")?;
        if status.success() {
            bail!("强杀后的 Server 子进程不应正常退出: {status}");
        }
        Ok(())
    }
}

impl Drop for ChildGuard {
    fn drop(&mut self) {
        if let Some(child) = self.0.as_mut() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

fn points_toml() -> String {
    r#"[history]
enabled = true
capacity = 5000
sqlite_path = "data/recovery.sqlite3"

[[objects]]
id = "Process"
browse_name = "Process"
display_name = "Process"

[[points]]
id = "Temp"
parent = "Process"
browse_name = "Temp"
display_name = "Temp"
data_type = "double"
initial_value = 0.0
access = "read_write"
"#
    .to_owned()
}

fn history_sample(base: SystemTime, index: u64) -> DataValue {
    DataValue {
        value: Some(Variant::Double(index as f64)),
        status: Some(StatusCode::Good),
        source_timestamp: Some(system_time_to_datetime(base + Duration::from_millis(index))),
        ..Default::default()
    }
}

async fn wait_sqlite_rows(db_path: &Path, expected: i64) -> Result<i64> {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(15);
    loop {
        let rows = if db_path.exists() {
            let connection = rusqlite::Connection::open(db_path)
                .with_context(|| format!("打开 SQLite {} 失败", db_path.display()))?;
            connection
                .query_row(
                    "SELECT COUNT(*) FROM history_samples WHERE point_id = 'Temp'",
                    [],
                    |row| row.get::<_, i64>(0),
                )
                .unwrap_or(0)
        } else {
            0
        };
        if rows >= expected {
            return Ok(rows);
        }
        if tokio::time::Instant::now() >= deadline {
            bail!("等待 SQLite 落盘 {expected} 行超时，当前 {rows} 行");
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

async fn read_all_raw(client: &ClientHandle, node: NodeRef) -> Result<Vec<Variant>> {
    let options = HistoryReadOptions {
        num_values_per_node: 1000,
        ..HistoryReadOptions::default()
    };
    let mut values = Vec::new();
    let mut page = read_history_raw(client, node.clone(), &options)
        .await
        .map_err(|error| anyhow::anyhow!("读取历史失败: {error}"))?;
    loop {
        values.extend(page.values.into_iter().filter_map(|value| value.value));
        let Some(point) = page.continuation_point else {
            break;
        };
        page = continue_history_raw(client, node.clone(), &options, point)
            .await
            .map_err(|error| anyhow::anyhow!("续读历史失败: {error}"))?;
    }
    Ok(values)
}

#[tokio::test]
async fn sqlite_history_recovers_after_abrupt_kill() -> Result<()> {
    let port = free_port()?;
    let config = TempConfig::write(&common::server_toml(port), &points_toml())?;
    let endpoint = format!("opc.tcp://127.0.0.1:{port}");
    let db_path = config.dir().join("config/data/recovery.sqlite3");
    let base = SystemTime::now() - Duration::from_secs(3600);

    // 第一阶段：写入 500 条样本并等待其落盘。
    let child = ChildGuard::new(spawn_server(config.dir())?);
    let client = wait_connectable(&endpoint).await?;
    let ns = resolve_namespace(&client, NAMESPACE_URI).await?;
    let node = NodeRef::string(ns, "Temp");
    for chunk in 0..5u64 {
        let values = (chunk * 100..chunk * 100 + 100)
            .map(|index| history_sample(base, index))
            .collect::<Vec<_>>();
        update_history_data(&client, node.clone(), PerformUpdateType::Insert, values)
            .await
            .context("写入首批历史样本失败")?;
    }
    let persisted_before_kill = wait_sqlite_rows(&db_path, 500).await?;
    assert!(persisted_before_kill >= 500);

    // 在写入队列仍有大量待落盘样本时强杀进程：部分尾部数据允许丢失，
    // 但已提交数据与数据库完整性必须保持。
    for chunk in (500..2300).step_by(200) {
        let burst = (chunk..(chunk + 200).min(2300))
            .map(|index| history_sample(base, index))
            .collect::<Vec<_>>();
        update_history_data(&client, node.clone(), PerformUpdateType::Insert, burst)
            .await
            .context("写入断电前突发样本失败")?;
    }
    child.kill_abruptly()?;
    drop(client);

    // 直接检查断电后的数据库：SQLite WAL 自动恢复后应通过完整性检查。
    let connection = rusqlite::Connection::open(&db_path)?;
    let integrity: String = connection.query_row("PRAGMA integrity_check", [], |row| row.get(0))?;
    assert_eq!(integrity, "ok", "强杀后 SQLite 完整性检查应通过");
    let rows_after_kill: i64 = connection.query_row(
        "SELECT COUNT(*) FROM history_samples WHERE point_id = 'Temp'",
        [],
        |row| row.get(0),
    )?;
    assert!(
        (500..=2300).contains(&rows_after_kill),
        "强杀后已提交样本不应丢失、总数不应超过写入量: {rows_after_kill}"
    );
    drop(connection);

    // 第二阶段：同一配置同端口重启，历史应从 SQLite 恢复并继续可读。
    let child = ChildGuard::new(spawn_server(config.dir())?);
    let client = wait_connectable(&endpoint).await?;
    let recovered = read_all_raw(&client, node).await?;
    assert_eq!(
        recovered.len() as i64,
        rows_after_kill,
        "重启后内存历史应与 SQLite 恢复行数一致"
    );
    for (index, variant) in recovered.iter().enumerate() {
        match variant {
            Variant::Double(value) if *value == index as f64 => {}
            other => bail!("恢复样本 #{index} 应为 Double({index})，实际 {other:?}"),
        }
    }
    client.disconnect().await?;
    drop(child);
    Ok(())
}
