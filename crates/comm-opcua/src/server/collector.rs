//! 正式采集数据源适配器骨架。
//!
//! 采集侧（PLC 轮询线程、SDK 回调、OPC UA 客户端订阅等）在**自己的线程**里
//! 调 [`CollectorHandle::publish`]；适配器内部按点位合并、只保留最新值，
//! [`PointValueSource::run`] 只负责把合并结果转发给 sink，绝不做网络读。
//!
//! 这样高频采集不会刷爆 PointStore/日志：两次转发之间同一点位发布 N 次，
//! sink 只收到最后一个值（合并计数见 [`CollectorStats`]）。

use super::simulation::{
    PointUpdateSink, PointValueSource, PointValueUpdate, SourceRuntimeContext,
};
use comm_core::PointValue;
use std::{
    collections::HashMap,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
    thread,
    time::Duration,
};

/// 采集侧共享的合并缓存：同一点位只保留最新值。
#[derive(Default)]
struct Shared {
    latest: Mutex<HashMap<String, PointValue>>,
    stats: CollectorStats,
}

/// 采集合并统计（诊断用）。
#[derive(Debug, Default)]
pub struct CollectorStats {
    /// 采集侧 publish 的总次数。
    published: AtomicU64,
    /// 被合并掉的次数（publish 时该点位已有未转发的值）。
    coalesced: AtomicU64,
}

impl CollectorStats {
    pub fn published(&self) -> u64 {
        self.published.load(Ordering::Relaxed)
    }

    pub fn coalesced(&self) -> u64 {
        self.coalesced.load(Ordering::Relaxed)
    }
}

/// 采集侧句柄：可克隆、可跨线程，采集回调里直接 `publish`。
#[derive(Clone)]
pub struct CollectorHandle {
    shared: Arc<Shared>,
}

impl CollectorHandle {
    /// 发布一个点位的最新值；不阻塞采集线程（仅短暂持锁写缓存）。
    pub fn publish(&self, point_id: impl Into<String>, value: PointValue) {
        let mut latest = self
            .shared
            .latest
            .lock()
            .unwrap_or_else(|err| err.into_inner());
        if latest.insert(point_id.into(), value).is_some() {
            self.shared.stats.coalesced.fetch_add(1, Ordering::Relaxed);
        }
        self.shared.stats.published.fetch_add(1, Ordering::Relaxed);
    }

    pub fn stats(&self) -> &CollectorStats {
        &self.shared.stats
    }
}

/// 转发式数据源：把 [`CollectorHandle`] 收到的合并结果交给生命周期。
///
/// 用法：
/// ```ignore
/// let (source, handle) = CollectorSource::new("Plc");
/// // 采集线程/回调里：handle.publish("Pressure", PointValue::Double(1.35));
/// run_server_with_source(&opcua, &points, None, None, Box::new(source))?;
/// ```
pub struct CollectorSource {
    name: String,
    shared: Arc<Shared>,
    forward_interval: Duration,
}

impl CollectorSource {
    /// 创建数据源与采集句柄；转发节拍缺省 20ms。
    pub fn new(name: impl Into<String>) -> (Self, CollectorHandle) {
        let shared = Arc::new(Shared::default());
        (
            Self {
                name: name.into(),
                shared: Arc::clone(&shared),
                forward_interval: Duration::from_millis(20),
            },
            CollectorHandle { shared },
        )
    }

    /// 调整转发节拍（高频源可适当放大，让更多值在缓存里合并）。
    pub fn with_forward_interval(mut self, interval: Duration) -> Self {
        self.forward_interval = interval;
        self
    }

    /// 取走当前合并缓存（整表换出，锁内不做 IO）。
    fn drain(&self) -> HashMap<String, PointValue> {
        let mut latest = self
            .shared
            .latest
            .lock()
            .unwrap_or_else(|err| err.into_inner());
        std::mem::take(&mut *latest)
    }
}

impl PointValueSource for CollectorSource {
    fn name(&self) -> &str {
        &self.name
    }

    fn run(&mut self, context: &SourceRuntimeContext, sink: &mut PointUpdateSink) {
        while !context.is_shutdown() {
            thread::sleep(self.forward_interval);
            for (point_id, value) in self.drain() {
                if !sink.send(PointValueUpdate::new(point_id, value)) {
                    return;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::CollectorSource;
    use crate::server::simulation::{
        PointUpdateSink, PointValueSource, PointValueUpdate, SourceRuntimeContext,
    };
    use comm_config::PointsConfig;
    use comm_core::{PointStore, PointValue};
    use std::{
        sync::{
            Arc, Mutex, RwLock,
            atomic::{AtomicBool, AtomicU64, Ordering},
        },
        thread,
        time::Duration,
    };

    fn context(shutdown: Arc<AtomicBool>) -> SourceRuntimeContext {
        let points: PointsConfig = toml::from_str("").expect("空点位配置解析失败");
        SourceRuntimeContext::new(
            Arc::new(RwLock::new(points)),
            Arc::new(AtomicU64::new(0)),
            shutdown,
            PointStore::new(16),
        )
    }

    #[test]
    fn forwards_latest_value_and_coalesces_high_frequency_publishes() {
        let (source, handle) = CollectorSource::new("Plc");
        let mut source = source.with_forward_interval(Duration::from_millis(20));
        let shutdown = Arc::new(AtomicBool::new(false));
        let ctx = context(Arc::clone(&shutdown));

        let received = Arc::new(Mutex::new(Vec::<PointValueUpdate>::new()));
        let sink_received = Arc::clone(&received);
        let mut sink = PointUpdateSink::new(move |update| {
            sink_received.lock().unwrap().push(update);
            true
        });

        // 采集线程高频发布同一点位：转发前应被合并。
        let publisher = {
            let handle = handle.clone();
            thread::spawn(move || {
                for i in 0..200 {
                    handle.publish("Pressure", PointValue::Double(i as f64));
                }
            })
        };
        publisher.join().unwrap();
        assert_eq!(handle.stats().published(), 200);
        assert_eq!(handle.stats().coalesced(), 199);

        let worker = thread::spawn(move || source.run(&ctx, &mut sink));
        thread::sleep(Duration::from_millis(100));
        shutdown.store(true, Ordering::Relaxed);
        worker.join().expect("采集数据源线程异常");

        let updates = received.lock().unwrap();
        assert_eq!(updates.len(), 1, "200 次发布应合并为 1 次转发");
        assert_eq!(updates[0].point_id, "Pressure");
        assert!(matches!(updates[0].value, PointValue::Double(v) if v == 199.0));
    }

    #[test]
    fn exits_when_sink_rejects() {
        let (source, handle) = CollectorSource::new("Plc");
        let mut source = source.with_forward_interval(Duration::from_millis(5));
        let ctx = context(Arc::new(AtomicBool::new(false)));
        handle.publish("Temperature", PointValue::Double(1.0));
        let mut sink = PointUpdateSink::new(|_| false);
        // sink 返回 false：run 应立即返回，而不是等 shutdown。
        source.run(&ctx, &mut sink);
    }
}
