//! 桥接循环：PointStore ↔ MQTT。
//!
//! 两个方向都不做「一条事件一条消息」：
//!
//! - **上行**按 `flush_interval_ms`（缺省 200ms）合并。PointStore 的写入实测
//!   65 ns/次（约 1500 万次/秒），逐条发 MQTT 会把网络和 broker 直接打满；
//!   合并后同一 interval 内每个点位只发最终值，语义就是「最新值」。
//! - **下行**是低频人工/系统指令，收到即写 `PointStore`，写入成功后由上行
//!   再发一次，形成闭环（外部系统能确认自己的写有没有生效）。
//!
//! 断线由 `rumqttc` 的 event loop 自己重连：`poll()` 返回 `Err` 时只记日志、
//! 计一次重连并退避，pending 里的最新值保留，重连后照常发出去。
//!
//! 发布一律走非阻塞的 `try_publish`：请求通道（容量 64）满时 `publish().await`
//! 会卡住整个 select 分支，而唯一能排空通道的 `eventloop.poll()` 也在这个 select
//! 里，双方互等就是死锁。发送失败的值放回 pending，下个周期继续发。

use crate::config::MqttConnection;
use crate::payload;
use crate::topic::TopicMap;
use anyhow::{Context, Result};
use comm_core::{PointState, PointStore, RuntimeEvent};
use rumqttc::{AsyncClient, Event, MqttOptions, Packet, QoS};
use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;
use tokio::sync::watch;
use tokio::task::JoinHandle;

/// 运行期计数；应用侧可周期性读取做展示。
#[derive(Debug, Default)]
pub struct BridgeStats {
    /// 成功交给 MQTT 客户端的上行消息条数（合并后）。
    pub published: AtomicU64,
    /// 下行成功写入 PointStore 的次数。
    pub written: AtomicU64,
    /// 因类型不匹配、点位不存在等原因被拒绝的下行指令。
    pub rejected: AtomicU64,
    /// broadcast 跟不上（消费慢）丢掉的点位事件数。
    pub lagged: AtomicU64,
    /// event loop 报告的错误次数，约等于重连次数。
    pub reconnects: AtomicU64,
}

impl BridgeStats {
    fn snapshot(&self) -> StatsSnapshot {
        StatsSnapshot {
            published: self.published.load(Ordering::Relaxed),
            written: self.written.load(Ordering::Relaxed),
            rejected: self.rejected.load(Ordering::Relaxed),
            lagged: self.lagged.load(Ordering::Relaxed),
            reconnects: self.reconnects.load(Ordering::Relaxed),
        }
    }
}

/// 便于展示的计数快照。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct StatsSnapshot {
    pub published: u64,
    pub written: u64,
    pub rejected: u64,
    pub lagged: u64,
    pub reconnects: u64,
}

impl BridgeStats {
    /// 一次性取全部计数。
    pub fn snapshot_all(&self) -> StatsSnapshot {
        self.snapshot()
    }
}

/// 运行中的桥接句柄。
pub struct BridgeHandle {
    pub connection_id: String,
    stats: Arc<BridgeStats>,
    shutdown: watch::Sender<bool>,
    task: JoinHandle<()>,
}

impl BridgeHandle {
    pub fn stats(&self) -> StatsSnapshot {
        self.stats.snapshot()
    }

    /// 通知桥接退出并等待任务结束。
    pub async fn shutdown(self) {
        let _ = self.shutdown.send(true);
        let _ = self.task.await;
    }
}

fn qos_from(config_qos: u8) -> QoS {
    match config_qos {
        2 => QoS::ExactlyOnce,
        1 => QoS::AtLeastOnce,
        _ => QoS::AtMostOnce,
    }
}

/// 在后台启动一条连接的桥接。
///
/// 返回的句柄必须保留：`BridgeHandle` 被丢弃时任务不会自动停止，
/// 显式 `shutdown()` 才能干净退出（测试与服务关闭都要用）。
pub fn spawn(store: Arc<PointStore>, connection: MqttConnection) -> Result<BridgeHandle> {
    let topics = TopicMap::new(&connection.config.topic_prefix)?.clone();
    let connection_id = connection.id.clone();
    let stats = Arc::new(BridgeStats::default());
    let (shutdown, shutdown_rx) = watch::channel(false);

    let task_stats = Arc::clone(&stats);
    let task_connection = connection.clone();
    let task_id = connection_id.clone();
    let task = tokio::spawn(async move {
        if let Err(error) = run(store, task_connection, topics, task_stats, shutdown_rx).await {
            eprintln!("[mqtt:{task_id}] 桥接退出: {error:#}");
        }
    });

    Ok(BridgeHandle {
        connection_id,
        stats,
        shutdown,
        task,
    })
}

async fn run(
    store: Arc<PointStore>,
    connection: MqttConnection,
    topics: TopicMap,
    stats: Arc<BridgeStats>,
    mut shutdown: watch::Receiver<bool>,
) -> Result<()> {
    let config = &connection.config;
    let mut options =
        MqttOptions::new(config.client_id.clone(), config.broker.clone(), config.port);
    options.set_keep_alive(Duration::from_secs(config.keep_alive_secs));

    // 用户名/密码走 CONNECT；validator 已保证「有密码必有用户名」。
    if let Some(username) = &config.username {
        options.set_credentials(
            username.clone(),
            config.password.clone().unwrap_or_default(),
        );
    }
    if let Some(tls) = &config.tls {
        options.set_transport(
            crate::tls::transport(tls)
                .with_context(|| format!("MQTT 连接 {} 的 TLS 配置无效", connection.id))?,
        );
    }

    let (client, mut eventloop) = AsyncClient::new(options, 64);

    if connection.subscribes() {
        client
            .subscribe(topics.set_filter(), qos_from(config.qos))
            .await
            .with_context(|| format!("订阅 {} 失败", topics.set_filter()))?;
    }

    let mut events = store.subscribe();
    let mut pending: HashMap<String, PointState> = HashMap::new();
    let mut interval = tokio::time::interval(connection.flush_interval());
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut announce_snapshot = connection.publishes();

    loop {
        tokio::select! {
            _ = shutdown.changed() => break,
            _ = interval.tick() => {
                flush_pending(&client, &topics, &stats, &mut pending, config.qos, config.retain);
                if announce_snapshot {
                    announce_snapshot = false;
                    publish_snapshot(&client, &store, &topics, &stats, &mut pending, config.qos, config.retain);
                }
            }
            event = eventloop.poll() => {
                match event {
                    Ok(Event::Incoming(Packet::Publish(publish))) => {
                        handle_downlink(&store, &topics, &stats, &publish);
                    }
                    Ok(_) => {}
                    Err(error) => {
                        // poll 返回错误时 rumqttc 会自行重连，这里只做退避，避免忙转。
                        stats.reconnects.fetch_add(1, Ordering::Relaxed);
                        eprintln!("[mqtt:{}] 连接异常: {error}", connection.id);
                        tokio::time::sleep(Duration::from_millis(200)).await;
                    }
                }
            }
            event = events.recv() => {
                match event {
                    Ok(RuntimeEvent::PointChanged(point)) => {
                        // 同一 interval 内只留最新值：MQTT 语义就是最新值。
                        if connection.publishes() {
                            pending.insert(point.id, point.state);
                        }
                    }
                    Ok(RuntimeEvent::Shutdown) => break,
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(skipped)) => {
                        stats.lagged.fetch_add(skipped, Ordering::Relaxed);
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                }
            }
        }
    }

    Ok(())
}

fn flush_pending(
    client: &AsyncClient,
    topics: &TopicMap,
    stats: &BridgeStats,
    pending: &mut HashMap<String, PointState>,
    qos: u8,
    retain: bool,
) {
    if pending.is_empty() {
        return;
    }
    let drained: Vec<(String, PointState)> = pending.drain().collect();
    let mut deferred = 0usize;
    let mut last_error = None;
    for (point_id, state) in drained {
        let topic = match topics.point(&state.id) {
            Ok(topic) => topic,
            Err(error) => {
                eprintln!("[mqtt] 点位无法映射成 topic: {error}");
                continue;
            }
        };
        let body = payload::encode(&state);
        if let Err(error) = client.try_publish(topic, qos_from(qos), retain, body) {
            // 通道满/event loop 关闭：保留最新值，下个周期重试，不阻塞 select。
            pending.insert(point_id, state);
            deferred += 1;
            last_error = Some(error);
            continue;
        }
        stats.published.fetch_add(1, Ordering::Relaxed);
    }
    if let Some(error) = last_error {
        eprintln!("[mqtt] {deferred} 条发布暂缓（与 event loop 背压有关），下个周期重试: {error}");
    }
}

/// 首轮发布全量当前值：配合 `retain = true` 时，后连的订阅者能立刻看到状态，
/// 不必等到下一次值变化。
fn publish_snapshot(
    client: &AsyncClient,
    store: &PointStore,
    topics: &TopicMap,
    stats: &BridgeStats,
    pending: &mut HashMap<String, PointState>,
    qos: u8,
    retain: bool,
) {
    let snapshot = match store.snapshot() {
        Ok(snapshot) => snapshot,
        Err(error) => {
            eprintln!("[mqtt] 读取快照失败: {error}");
            return;
        }
    };
    let mut deferred = 0usize;
    let mut last_error = None;
    for state in snapshot {
        let Ok(topic) = topics.point(&state.id) else {
            continue;
        };
        let body = payload::encode(&state);
        if let Err(error) = client.try_publish(topic, qos_from(qos), retain, body) {
            // 快照发不出去也并入 pending；已有更新的 pending 值时以新值为准。
            pending.entry(state.id.clone()).or_insert(state);
            deferred += 1;
            last_error = Some(error);
            continue;
        }
        stats.published.fetch_add(1, Ordering::Relaxed);
    }
    if let Some(error) = last_error {
        eprintln!(
            "[mqtt] {deferred} 条快照发布暂缓（与 event loop 背压有关），下个周期重试: {error}"
        );
    }
}

fn handle_downlink(
    store: &PointStore,
    topics: &TopicMap,
    stats: &BridgeStats,
    publish: &rumqttc::Publish,
) {
    let Some(point_id) = topics.parse_set(&publish.topic) else {
        return;
    };

    // 目标类型以 store 当前值为准：外部系统不声明类型，也就不可能「声明错了还写成功」。
    let current = match store.get(point_id) {
        Ok(state) => state,
        Err(error) => {
            stats.rejected.fetch_add(1, Ordering::Relaxed);
            eprintln!("[mqtt] 未知点位 {point_id}: {error}");
            return;
        }
    };

    let body = String::from_utf8_lossy(&publish.payload);
    let value = match payload::decode_value(&body, &current.value) {
        Ok(value) => value,
        Err(error) => {
            stats.rejected.fetch_add(1, Ordering::Relaxed);
            eprintln!("[mqtt] 拒绝写入 {point_id}: {error:#}");
            return;
        }
    };

    match store.write_external(point_id, value) {
        Ok(_) => {
            stats.written.fetch_add(1, Ordering::Relaxed);
        }
        Err(error) => {
            stats.rejected.fetch_add(1, Ordering::Relaxed);
            eprintln!("[mqtt] 写入 {point_id} 失败: {error}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{BridgeStats, qos_from};
    use rumqttc::QoS;

    #[test]
    fn qos_mapping_defaults_to_at_most_once() {
        assert_eq!(qos_from(0), QoS::AtMostOnce);
        assert_eq!(qos_from(1), QoS::AtLeastOnce);
        assert_eq!(qos_from(2), QoS::ExactlyOnce);
        // 配置校验已保证 <= 2，越界值不应 panic。
        assert_eq!(qos_from(9), QoS::AtMostOnce);
    }

    #[test]
    fn stats_snapshot_mirrors_counters() {
        let stats = BridgeStats::default();
        stats
            .published
            .fetch_add(3, std::sync::atomic::Ordering::Relaxed);
        stats
            .written
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let snapshot = stats.snapshot_all();
        assert_eq!(snapshot.published, 3);
        assert_eq!(snapshot.written, 1);
        assert_eq!(snapshot.rejected, 0);
    }
}
