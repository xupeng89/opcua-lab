//! 模拟、静态与 DTSP 数据源实现。
//!
//! 数据源抽象（[`PointValueSource`] / [`PointUpdateSink`] / [`PointValueUpdate`] /
//! [`SourceRuntimeContext`]）在 `comm-core::source`；本 crate 负责产生模拟值、
//! 静态值以及承接 DTSP 上行样本与写回回调，不依赖 OPC UA 协议层，由
//! `apps/opcua-server` 启动时注入。

mod dtsp;

pub use dtsp::{DtspHandle, DtspSource, DtspStatsSnapshot, DtspWriteError, DtspWriteHandler};

use comm_core::source::{
    PointUpdateSink, PointValueSource, PointValueUpdate, SourceRuntimeContext,
};
use comm_core::{PointStore, PointValue};
use comm_points::{PointDataType, PointsConfig};
use std::{
    thread,
    time::{Duration, Instant},
};

/// 默认数据源：按 `[points.simulation]` 做增量模拟。
///
/// 内部每 20ms 检查一次到期点位；真正发送频率由每个点位的 `interval_ms`
/// 决定（可配 20ms、1s 等）。仅支持 `double`，到达 `max` 后回绕到 `min`。
#[derive(Debug, Default)]
pub struct SimulationSource {
    last_updates: Vec<Instant>,
    generation: Option<u64>,
}

impl SimulationSource {
    fn due_updates(
        &mut self,
        points: &PointsConfig,
        store: &PointStore,
        generation: u64,
    ) -> Vec<PointValueUpdate> {
        let now = Instant::now();
        let point_count = points.points.len();
        if self.generation != Some(generation) || self.last_updates.len() != point_count {
            self.last_updates = vec![now; point_count];
            self.generation = Some(generation);
        }

        let mut updates = Vec::new();
        for (index, point) in points.points.iter().enumerate() {
            let Some(simulation) = &point.simulation else {
                continue;
            };
            // 当前模拟只支持 Double；正式数据源可返回其他 PointValue。
            if point.data_type != PointDataType::Double || !simulation.enabled {
                continue;
            }

            let Some(last_update) = self.last_updates.get(index).copied() else {
                continue;
            };
            if now.duration_since(last_update) < Duration::from_millis(simulation.interval_ms) {
                continue;
            }
            self.last_updates[index] = now;

            let current = match store.get(&point.id) {
                Ok(state) => state,
                Err(error) => {
                    comm_core::log_err!("[Source:{}] {} 读取失败: {error}", self.name(), point.id);
                    continue;
                }
            };

            let PointValue::Double(current_value) = current.value else {
                comm_core::log_err!("[Source:{}] {} 不是 Double 类型", self.name(), point.id);
                continue;
            };

            let mut next_value = current_value + simulation.step;
            if next_value > simulation.max {
                next_value = simulation.min;
            }
            updates.push(PointValueUpdate::new(
                point.id.clone(),
                PointValue::Double(next_value),
            ));
        }

        updates
    }
}

impl PointValueSource for SimulationSource {
    fn name(&self) -> &str {
        "Simulation"
    }

    fn run(&mut self, context: &SourceRuntimeContext, sink: &mut PointUpdateSink) {
        while !context.is_shutdown() {
            // 模拟器保留一组固定节拍；发送频率仍由点位 interval_ms 控制。
            thread::sleep(Duration::from_millis(20));
            if context.is_shutdown() {
                break;
            }

            let points = context.points();
            let updates = self.due_updates(&points, context.store(), context.generation());
            drop(points);

            for update in updates {
                if !sink.send(update) {
                    return;
                }
            }
        }
    }
}

/// 静态数据源：不主动产生任何值。
///
/// 点位保持初始值，只随外部写入变化；用于对接正式采集前的联调，
/// 或验证“数据只来自写入”的场景。正式 PLC 适配器实现同一 trait 后替换。
#[derive(Debug, Default)]
pub struct StaticSource;

impl PointValueSource for StaticSource {
    fn name(&self) -> &str {
        "Static"
    }

    fn run(&mut self, context: &SourceRuntimeContext, _sink: &mut PointUpdateSink) {
        while !context.is_shutdown() {
            thread::sleep(Duration::from_millis(50));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::SimulationSource;
    use comm_core::{PointStore, PointValue};
    use comm_points::PointsConfig;
    use std::{thread, time::Duration};

    fn config(simulation: &str) -> PointsConfig {
        toml::from_str(&format!(
            r#"[[objects]]
id = "Process"
browse_name = "Process"
display_name = "Process"

[[points]]
id = "Temperature"
parent = "Process"
browse_name = "Temperature"
display_name = "Temperature"
data_type = "double"
initial_value = 9.9
access = "read_only"

{simulation}
"#
        ))
        .expect("测试点位配置解析失败")
    }

    fn due_updates(
        source: &mut SimulationSource,
        config: &PointsConfig,
        store: &PointStore,
        generation: u64,
    ) -> Vec<super::PointValueUpdate> {
        source.due_updates(config, store, generation)
    }

    #[test]
    fn increment_wraps_at_max_and_respects_interval() {
        let points = config(
            r#"[points.simulation]
enabled = true
interval_ms = 1
mode = "increment"
step = 0.5
min = 0.0
max = 10.0
"#,
        );
        let store = PointStore::new(16);
        store
            .register("Temperature", PointValue::Double(9.9))
            .unwrap();

        let mut source = SimulationSource::default();
        assert!(
            due_updates(&mut source, &points, &store, 0).is_empty(),
            "首个 tick 只建立计时，不应立即更新"
        );

        thread::sleep(Duration::from_millis(5));
        let updates = due_updates(&mut source, &points, &store, 0);
        assert_eq!(updates.len(), 1);
        assert_eq!(updates[0].point_id, "Temperature");
        assert!(matches!(updates[0].value, PointValue::Double(value) if value == 0.0));
    }

    #[test]
    fn run_pushes_due_updates_to_sink() {
        use super::{PointUpdateSink, PointValueSource, SourceRuntimeContext};
        use std::{
            sync::{
                Arc, Mutex, RwLock,
                atomic::{AtomicBool, AtomicU64},
            },
            thread,
            time::Duration,
        };

        let points = config(
            r#"[points.simulation]
enabled = true
interval_ms = 1
mode = "increment"
step = 0.5
min = 0.0
max = 10.0
"#,
        );
        let store = PointStore::new(16);
        store
            .register("Temperature", PointValue::Double(1.0))
            .unwrap();

        let points = Arc::new(RwLock::new(points));
        let generation = Arc::new(AtomicU64::new(0));
        let shutdown = Arc::new(AtomicBool::new(false));
        let context = SourceRuntimeContext::new(
            Arc::clone(&points),
            Arc::clone(&generation),
            Arc::clone(&shutdown),
            store,
        );

        let received = Arc::new(Mutex::new(Vec::new()));
        let received_by_sink = Arc::clone(&received);
        let mut sink = PointUpdateSink::new(move |update| {
            received_by_sink.lock().unwrap().push(update);
            true
        });

        let mut source = SimulationSource::default();
        let worker = thread::spawn(move || source.run(&context, &mut sink));
        thread::sleep(Duration::from_millis(100));
        shutdown.store(true, std::sync::atomic::Ordering::Relaxed);
        worker.join().expect("数据源线程异常");

        let updates = received.lock().unwrap();
        assert!(!updates.is_empty(), "到期后应主动推送到 sink");
        assert!(
            updates
                .iter()
                .all(|update| update.point_id == "Temperature")
        );
    }

    #[test]
    fn static_source_exits_on_shutdown_without_updates() {
        use super::{PointUpdateSink, PointValueSource, SourceRuntimeContext, StaticSource};
        use std::{
            sync::{
                Arc, RwLock,
                atomic::{AtomicBool, AtomicU64},
            },
            thread,
            time::Duration,
        };

        let points = config("");
        let store = PointStore::new(16);
        store
            .register("Temperature", PointValue::Double(1.0))
            .unwrap();
        let shutdown = Arc::new(AtomicBool::new(false));
        let context = SourceRuntimeContext::new(
            Arc::new(RwLock::new(points)),
            Arc::new(AtomicU64::new(0)),
            Arc::clone(&shutdown),
            store,
        );
        let mut sink = PointUpdateSink::new(|_| panic!("StaticSource 不应推送任何更新"));
        let mut source = StaticSource;
        let worker = thread::spawn(move || source.run(&context, &mut sink));
        thread::sleep(Duration::from_millis(120));
        shutdown.store(true, std::sync::atomic::Ordering::Relaxed);
        worker.join().expect("静态数据源线程异常");
    }

    #[test]
    fn disabled_simulation_is_skipped() {
        let points = config(
            r#"[points.simulation]
enabled = false
interval_ms = 1
mode = "increment"
step = 0.5
min = 0.0
max = 10.0
"#,
        );
        let store = PointStore::new(16);
        store
            .register("Temperature", PointValue::Double(1.0))
            .unwrap();

        let mut source = SimulationSource::default();
        let _ = due_updates(&mut source, &points, &store, 0);
        thread::sleep(Duration::from_millis(5));
        assert!(due_updates(&mut source, &points, &store, 0).is_empty());
    }
}
