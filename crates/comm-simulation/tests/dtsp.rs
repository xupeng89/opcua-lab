use comm_core::source::{PointUpdateSink, PointValueSource, SourceRuntimeContext};
use comm_core::{
    PointQuality, PointStore, PointValue, PointWriteRequest, StructureField, StructureFieldValue,
    StructureValue, WriteBackQueue,
};
use comm_points::{PointsConfig, validate_points};
use comm_simulation::{DtspHandle, DtspSource, DtspWriteError};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock, mpsc};
use std::thread::{self, JoinHandle};
use std::time::{Duration, SystemTime};

const INTERVAL: Duration = Duration::from_millis(10);

fn validated_points(toml: &str) -> PointsConfig {
    let config: PointsConfig = toml::from_str(toml).expect("测试点位 TOML 解析失败");
    let config = config.expand_structs().expect("测试点位结构体展开失败");
    validate_points(&config).expect("测试点位配置校验失败");
    config
}

fn wait_until(label: &str, mut condition: impl FnMut() -> bool) {
    let deadline = std::time::Instant::now() + Duration::from_secs(3);
    while !condition() {
        assert!(std::time::Instant::now() < deadline, "等待超时: {label}");
        thread::sleep(Duration::from_millis(2));
    }
}

struct Harness {
    points: Arc<RwLock<PointsConfig>>,
    generation: Arc<AtomicU64>,
    shutdown: Arc<AtomicBool>,
    queue: WriteBackQueue,
    handle: DtspHandle,
    rx: mpsc::Receiver<comm_core::PointValueUpdate>,
    worker: Option<JoinHandle<()>>,
}

impl Harness {
    fn start<H>(points: PointsConfig, store: PointStore, handler: H) -> Self
    where
        H: comm_simulation::DtspWriteHandler + 'static,
    {
        Self::start_with_interval(points, store, handler, INTERVAL)
    }

    fn start_with_interval<H>(
        points: PointsConfig,
        store: PointStore,
        handler: H,
        interval: Duration,
    ) -> Self
    where
        H: comm_simulation::DtspWriteHandler + 'static,
    {
        let points = Arc::new(RwLock::new(points));
        let generation = Arc::new(AtomicU64::new(0));
        let shutdown = Arc::new(AtomicBool::new(false));
        let queue = WriteBackQueue::new();
        let (mut source, handle) = DtspSource::new("DTSP", handler);
        source = source.with_forward_interval(interval);
        assert_eq!(source.name(), "DTSP");

        let (tx, rx) = mpsc::channel();
        let worker_points = Arc::clone(&points);
        let worker_generation = Arc::clone(&generation);
        let worker_shutdown = Arc::clone(&shutdown);
        let worker_store = store.clone();
        let worker_queue = queue.clone();
        let mut sink = PointUpdateSink::new(move |update| tx.send(update).is_ok());
        let worker = thread::spawn(move || {
            let context = SourceRuntimeContext::new(
                worker_points,
                worker_generation,
                worker_shutdown,
                worker_store,
            )
            .with_write_back(worker_queue);
            source.run(&context, &mut sink);
        });
        let harness = Self {
            points,
            generation,
            shutdown,
            queue,
            handle,
            rx,
            worker: Some(worker),
        };
        harness.wait_generation(0, None);
        harness
    }

    fn wait_generation(&self, generation: u64, mapped_points: Option<usize>) {
        wait_until("映射 generation 生效", || {
            let stats = self.handle.stats();
            stats.mapping_generation == Some(generation)
                && mapped_points.is_none_or(|expected| stats.mapped_points == expected)
        });
    }

    fn replace_points(&self, next: PointsConfig) {
        *self.points.write().unwrap() = next;
        self.generation.fetch_add(1, Ordering::Relaxed);
    }

    fn recv_for(&self, point_id: &str, timeout: Duration) -> comm_core::PointValueUpdate {
        let deadline = std::time::Instant::now() + timeout;
        loop {
            let remaining = deadline.saturating_duration_since(std::time::Instant::now());
            let update = self
                .rx
                .recv_timeout(remaining)
                .unwrap_or_else(|error| panic!("等待点位 {point_id} 更新失败: {error}"));
            if update.point_id == point_id {
                return update;
            }
        }
    }

    fn clear_updates(&self) {
        while self.rx.try_recv().is_ok() {}
    }
}

impl Drop for Harness {
    fn drop(&mut self) {
        self.shutdown.store(true, Ordering::Relaxed);
        if let Some(worker) = self.worker.take() {
            worker.join().expect("DTSP 数据源线程异常");
        }
    }
}

fn single_point_config(
    point_name: &str,
    data_type: &str,
    initial: &str,
    access: &str,
    dtsp_id: &str,
) -> String {
    format!(
        r#"[[objects]]
id = "Process"
browse_name = "Process"
display_name = "Process"

[[points]]
id = "{point_name}"
parent = "Process"
browse_name = "{point_name}"
display_name = "{point_name}"
point_kind = "{kind}"
data_type = "{data_type}"
initial_value = {initial}
access = "{access}"

[points.dtsp]
id = "{dtsp_id}"
"#,
        kind = if access == "read_only" {
            "telemetry"
        } else {
            "setpoint"
        },
    )
}

fn store_with(entries: &[(&str, PointValue)]) -> PointStore {
    let store = PointStore::new(16);
    for (id, value) in entries {
        store.register((*id).to_owned(), value.clone()).unwrap();
    }
    store
}

#[test]
fn forwards_latest_complete_sample_and_coalesces_high_frequency_publishes() {
    let config = validated_points(&single_point_config(
        "Temperature",
        "double",
        "25.0",
        "read_only",
        "line.temp",
    ));
    let store = store_with(&[("Temperature", PointValue::Double(25.0))]);
    let harness = Harness::start_with_interval(
        config,
        store,
        |_: &str, _: &PointValue| Ok::<(), DtspWriteError>(()),
        Duration::from_millis(60),
    );

    let earliest = SystemTime::now() - Duration::from_secs(120);
    for index in 0..200 {
        harness.handle.publish_with_time(
            "line.temp",
            PointValue::Double(index as f64),
            earliest + Duration::from_secs(index),
        );
    }
    let stats = harness.handle.stats();
    assert_eq!(stats.published, 200);
    assert_eq!(stats.coalesced, 199, "同一转发窗口内高频样本应合并");

    let update = harness.recv_for("Temperature", Duration::from_secs(2));
    assert_eq!(update.value, PointValue::Double(199.0));
    assert_eq!(update.quality, PointQuality::Good);
    assert_eq!(
        update.source_time,
        Some(earliest + Duration::from_secs(199))
    );
    assert_eq!(harness.handle.stats().mapped_points, 1);
}

#[test]
fn bad_quality_retains_last_valid_value_and_recovers_with_new_sample() {
    let config = validated_points(&format!(
        "{}\n{}",
        single_point_config("Temperature", "double", "25.0", "read_only", "line.temp"),
        r#"[[points]]
id = "Pressure"
parent = "Process"
browse_name = "Pressure"
display_name = "Pressure"
point_kind = "telemetry"
data_type = "double"
initial_value = 1.2
access = "read_only"

[points.dtsp]
id = "line.pressure"
"#
    ));
    let store = store_with(&[
        ("Temperature", PointValue::Double(25.0)),
        ("Pressure", PointValue::Double(1.2)),
    ]);
    let harness = Harness::start(config, store, |_: &str, _: &PointValue| {
        Ok::<(), DtspWriteError>(())
    });

    let t1 = SystemTime::now() - Duration::from_secs(30);
    harness
        .handle
        .publish_with_time("line.temp", PointValue::Double(31.5), t1);
    let update = harness.recv_for("Temperature", Duration::from_secs(1));
    assert_eq!(update.value, PointValue::Double(31.5));
    assert_eq!(update.quality, PointQuality::Good);
    assert_eq!(update.source_time, Some(t1));

    harness.handle.publish_bad("line.temp");
    let update = harness.recv_for("Temperature", Duration::from_secs(1));
    assert_eq!(
        update.value,
        PointValue::Double(31.5),
        "Bad 应保留最近有效值"
    );
    assert_eq!(update.quality, PointQuality::Bad);
    assert_eq!(update.source_time, Some(t1), "Bad 应沿用有效样本源时间");

    // 当前代次从未有有效样本：保留初始值，不回退伪造成 DTSP 样本时间。
    harness.handle.publish_bad("line.pressure");
    let update = harness.recv_for("Pressure", Duration::from_secs(1));
    assert_eq!(update.value, PointValue::Double(1.2));
    assert_eq!(update.quality, PointQuality::Bad);
    assert_eq!(update.source_time, None);

    let t2 = SystemTime::now() - Duration::from_secs(5);
    harness
        .handle
        .publish_with_time("line.temp", PointValue::Double(32.0), t2);
    let update = harness.recv_for("Temperature", Duration::from_secs(1));
    assert_eq!(update.value, PointValue::Double(32.0));
    assert_eq!(update.quality, PointQuality::Good);
    assert_eq!(update.source_time, Some(t2));
}

#[test]
fn invalid_samples_publish_bad_without_overwriting_last_valid_value() {
    let config = validated_points(
        r#"[[objects]]
id = "Process"
browse_name = "Process"
display_name = "Process"

[[enums]]
id = "ProcessMode"
display_name = "过程模式"
variants = [
  { name = "Idle", value = 0 },
  { name = "Running", value = 1 },
  { name = "Fault", value = 2 },
]

[[points]]
id = "Temperature"
parent = "Process"
browse_name = "Temperature"
display_name = "Temperature"
point_kind = "telemetry"
data_type = "double"
initial_value = 25.0
access = "read_only"

[points.dtsp]
id = "line.temp"

[[points]]
id = "RunMode"
parent = "Process"
browse_name = "RunMode"
display_name = "RunMode"
point_kind = "setpoint"
data_type = "enum"
enum_type = "ProcessMode"
initial_value = "Idle"
access = "read_write"

[points.dtsp]
id = "line.mode"

[[points]]
id = "Trend"
parent = "Process"
browse_name = "Trend"
display_name = "Trend"
point_kind = "telemetry"
data_type = "double_array"
initial_value = [1.0, 2.0]
access = "read_only"

[points.dtsp]
id = "line.trend"
"#,
    );
    let store = store_with(&[
        ("Temperature", PointValue::Double(25.0)),
        ("RunMode", PointValue::Int32(0)),
        ("Trend", PointValue::DoubleArray(vec![1.0, 2.0])),
    ]);
    let harness = Harness::start(config, store, |_: &str, _: &PointValue| {
        Ok::<(), DtspWriteError>(())
    });

    // 类型不匹配：不写入错误变体，发布 Bad 并保留缓存值。
    harness.handle.publish("line.temp", PointValue::Int32(99));
    let update = harness.recv_for("Temperature", Duration::from_secs(1));
    assert_eq!(update.value, PointValue::Double(25.0));
    assert_eq!(update.quality, PointQuality::Bad);

    // 枚举：合法码 Good，未知码 Bad 且不覆盖上次有效值。
    harness.handle.publish("line.mode", PointValue::Int32(1));
    let update = harness.recv_for("RunMode", Duration::from_secs(1));
    assert_eq!(update.value, PointValue::Int32(1));
    assert_eq!(update.quality, PointQuality::Good);
    harness.handle.publish("line.mode", PointValue::Int32(99));
    let update = harness.recv_for("RunMode", Duration::from_secs(1));
    assert_eq!(update.value, PointValue::Int32(1));
    assert_eq!(update.quality, PointQuality::Bad);

    // 数组：长度/有限性错误不截断、不补零，整体发布 Bad。
    harness
        .handle
        .publish("line.trend", PointValue::DoubleArray(vec![3.0, 4.0]));
    let update = harness.recv_for("Trend", Duration::from_secs(1));
    assert_eq!(update.quality, PointQuality::Good);
    harness
        .handle
        .publish("line.trend", PointValue::DoubleArray(vec![5.0, 6.0, 7.0]));
    let update = harness.recv_for("Trend", Duration::from_secs(1));
    assert_eq!(update.value, PointValue::DoubleArray(vec![3.0, 4.0]));
    assert_eq!(update.quality, PointQuality::Bad);
    harness
        .handle
        .publish("line.trend", PointValue::DoubleArray(vec![f64::NAN, 1.0]));
    let update = harness.recv_for("Trend", Duration::from_secs(1));
    assert_eq!(update.value, PointValue::DoubleArray(vec![3.0, 4.0]));
    assert_eq!(update.quality, PointQuality::Bad);

    assert_eq!(harness.handle.stats().invalid_samples, 4);
}

#[test]
fn structure_mapping_validates_field_order_and_enum_codes() {
    let config = validated_points(
        r#"[[objects]]
id = "Process"
browse_name = "Process"
display_name = "Process"

[[enums]]
id = "ValveFault"
display_name = "阀门故障"
variants = [
  { name = "None", value = 0 },
  { name = "Stuck", value = 1 },
]

[[struct_types]]
id = "ValveDiagType"
display_name = "阀门诊断"
fields = [
  { name = "Open", data_type = "boolean" },
  { name = "Position", data_type = "double" },
  { name = "FaultCode", data_type = "enum", enum_type = "ValveFault" },
]

[[points]]
id = "ValveDiag"
parent = "Process"
browse_name = "ValveDiag"
display_name = "ValveDiag"
point_kind = "telemetry"
data_type = "structure"
struct_type = "ValveDiagType"
initial_value = { Open = true, Position = 1.5, FaultCode = "None" }
access = "read_only"

[points.dtsp]
id = "line.valve.diag"
"#,
    );
    let initial = PointValue::Structure(StructureValue {
        fields: vec![
            StructureField {
                name: "Open".into(),
                value: StructureFieldValue::Boolean(true),
            },
            StructureField {
                name: "Position".into(),
                value: StructureFieldValue::Double(1.5),
            },
            StructureField {
                name: "FaultCode".into(),
                value: StructureFieldValue::Int32(0),
            },
        ],
    });
    let store = store_with(&[("ValveDiag", initial.clone())]);
    let harness = Harness::start(config, store, |_: &str, _: &PointValue| {
        Ok::<(), DtspWriteError>(())
    });

    let valid = PointValue::Structure(StructureValue {
        fields: vec![
            StructureField {
                name: "Open".into(),
                value: StructureFieldValue::Boolean(false),
            },
            StructureField {
                name: "Position".into(),
                value: StructureFieldValue::Double(2.5),
            },
            StructureField {
                name: "FaultCode".into(),
                value: StructureFieldValue::Int32(1),
            },
        ],
    });
    harness.handle.publish("line.valve.diag", valid.clone());
    let update = harness.recv_for("ValveDiag", Duration::from_secs(1));
    assert_eq!(update.value, valid);
    assert_eq!(update.quality, PointQuality::Good);

    let bad_enum = PointValue::Structure(StructureValue {
        fields: vec![
            StructureField {
                name: "Open".into(),
                value: StructureFieldValue::Boolean(false),
            },
            StructureField {
                name: "Position".into(),
                value: StructureFieldValue::Double(2.5),
            },
            StructureField {
                name: "FaultCode".into(),
                value: StructureFieldValue::Int32(99),
            },
        ],
    });
    harness.handle.publish("line.valve.diag", bad_enum);
    let update = harness.recv_for("ValveDiag", Duration::from_secs(1));
    assert_eq!(update.value, valid);
    assert_eq!(update.quality, PointQuality::Bad);

    let bad_order = PointValue::Structure(StructureValue {
        fields: vec![
            StructureField {
                name: "Position".into(),
                value: StructureFieldValue::Double(2.5),
            },
            StructureField {
                name: "Open".into(),
                value: StructureFieldValue::Boolean(false),
            },
            StructureField {
                name: "FaultCode".into(),
                value: StructureFieldValue::Int32(1),
            },
        ],
    });
    harness.handle.publish("line.valve.diag", bad_order);
    let update = harness.recv_for("ValveDiag", Duration::from_secs(1));
    assert_eq!(update.value, valid);
    assert_eq!(update.quality, PointQuality::Bad);
    assert_eq!(harness.handle.stats().invalid_samples, 2);
}

#[test]
fn generation_reload_discards_old_samples_and_rebuilds_added_deleted_and_type_changed_points() {
    let initial_config = validated_points(&format!(
        "{}\n{}",
        single_point_config("Temperature", "double", "25.0", "read_only", "line.temp"),
        r#"[[points]]
id = "Pressure"
parent = "Process"
browse_name = "Pressure"
display_name = "Pressure"
point_kind = "telemetry"
data_type = "double"
initial_value = 1.2
access = "read_only"

[points.dtsp]
id = "line.pressure"
"#
    ));
    let store = store_with(&[
        ("Temperature", PointValue::Double(25.0)),
        ("Pressure", PointValue::Double(1.2)),
    ]);
    let harness = Harness::start_with_interval(
        initial_config,
        store.clone(),
        |_: &str, _: &PointValue| Ok::<(), DtspWriteError>(()),
        Duration::from_millis(60),
    );

    // 在下一个转发 tick 前发布旧代次样本：热重载必须先清除，不能写进新类型点位。
    harness
        .handle
        .publish("line.temp", PointValue::Double(99.0));

    store.unregister("Pressure").unwrap();
    store.unregister("Temperature").unwrap();
    store
        .register("Temperature".to_owned(), PointValue::Int32(7))
        .unwrap();
    store
        .register("Flow".to_owned(), PointValue::Double(3.0))
        .unwrap();

    let next = validated_points(&format!(
        "{}\n{}",
        single_point_config("Temperature", "int32", "7", "read_only", "line.temp"),
        r#"[[points]]
id = "Flow"
parent = "Process"
browse_name = "Flow"
display_name = "Flow"
point_kind = "telemetry"
data_type = "double"
initial_value = 3.0
access = "read_only"

[points.dtsp]
id = "line.flow"
"#
    ));
    harness.replace_points(next);
    harness.wait_generation(1, Some(2));
    wait_until("旧代次样本被丢弃", || {
        harness.handle.stats().discarded_samples >= 1
    });

    // 旧类型样本：不允许覆盖新 Int32 点位，发布 Bad 并保留当前缓存值。
    harness.handle.publish("line.temp", PointValue::Double(1.5));
    let update = harness.recv_for("Temperature", Duration::from_secs(2));
    assert_eq!(update.value, PointValue::Int32(7));
    assert_eq!(update.quality, PointQuality::Bad);

    // 新类型样本恢复 Good。
    harness.handle.publish("line.temp", PointValue::Int32(42));
    let update = harness.recv_for("Temperature", Duration::from_secs(2));
    assert_eq!(update.value, PointValue::Int32(42));
    assert_eq!(update.quality, PointQuality::Good);

    // 已删除点位不再发布；新增点位立即可映射。
    let before = harness.handle.stats().dropped_unknown;
    harness
        .handle
        .publish("line.pressure", PointValue::Double(8.0));
    assert_eq!(harness.handle.stats().dropped_unknown, before + 1);
    harness.handle.publish("line.flow", PointValue::Double(3.5));
    let update = harness.recv_for("Flow", Duration::from_secs(2));
    assert_eq!(update.value, PointValue::Double(3.5));
    assert_eq!(update.quality, PointQuality::Good);

    harness.clear_updates();
    thread::sleep(Duration::from_millis(120));
    assert!(
        harness.rx.try_recv().is_err(),
        "旧代次样本与已删除点位不应再产生更新"
    );
    assert_eq!(harness.handle.stats().mapped_points, 2);
}

#[test]
fn write_back_routes_mapped_setpoints_and_drops_unknown_or_readonly_requests() {
    let config = validated_points(&format!(
        "{}\n{}",
        single_point_config(
            "ValveOpening",
            "double",
            "50.0",
            "read_write",
            "line.valve.opening"
        ),
        r#"[[points]]
id = "Temperature"
parent = "Process"
browse_name = "Temperature"
display_name = "Temperature"
point_kind = "telemetry"
data_type = "double"
initial_value = 25.0
access = "read_only"

[points.dtsp]
id = "line.temp"
"#
    ));
    let store = store_with(&[
        ("ValveOpening", PointValue::Double(50.0)),
        ("Temperature", PointValue::Double(25.0)),
    ]);
    let calls = Arc::new(Mutex::new(Vec::<(String, PointValue)>::new()));
    let handler_calls = Arc::clone(&calls);
    let harness = Harness::start(config, store, move |dtsp_id: &str, value: &PointValue| {
        handler_calls
            .lock()
            .unwrap()
            .push((dtsp_id.to_owned(), value.clone()));
        if matches!(value, PointValue::Double(number) if *number == 99.0) {
            Err(DtspWriteError::new("DTSP 拒绝越界外部写入"))
        } else {
            Ok(())
        }
    });

    harness.queue.push(PointWriteRequest {
        point_id: "ValveOpening".into(),
        value: PointValue::Double(75.0),
    });
    wait_until("写回成功计数", || {
        harness.handle.stats().write_applied == 1
    });
    assert_eq!(
        calls.lock().unwrap().as_slice(),
        &[("line.valve.opening".to_owned(), PointValue::Double(75.0))]
    );

    harness.queue.push(PointWriteRequest {
        point_id: "Temperature".into(),
        value: PointValue::Double(1.0),
    });
    harness.queue.push(PointWriteRequest {
        point_id: "Missing".into(),
        value: PointValue::Double(1.0),
    });
    harness.queue.push(PointWriteRequest {
        point_id: "ValveOpening".into(),
        value: PointValue::Int32(1),
    });
    wait_until("无效写回被丢弃", || {
        harness.handle.stats().write_dropped == 3
    });
    assert_eq!(calls.lock().unwrap().len(), 1, "无效写回不应调用 DTSP 回调");

    // 回调拒绝：计入拒绝并向点位发布 Bad（保留最近有效值/缓存初值）。
    harness.queue.push(PointWriteRequest {
        point_id: "ValveOpening".into(),
        value: PointValue::Double(99.0),
    });
    wait_until("写回拒绝计数", || {
        harness.handle.stats().write_rejected == 1
    });
    let update = harness.recv_for("ValveOpening", Duration::from_secs(1));
    assert_eq!(update.value, PointValue::Double(50.0));
    assert_eq!(update.quality, PointQuality::Bad);

    // 后续 DTSP 合法样本恢复真实质量。
    harness
        .handle
        .publish("line.valve.opening", PointValue::Double(80.0));
    let update = harness.recv_for("ValveOpening", Duration::from_secs(1));
    assert_eq!(update.value, PointValue::Double(80.0));
    assert_eq!(update.quality, PointQuality::Good);
}

#[test]
fn write_back_enforces_write_limits_from_config() {
    let config = validated_points(&format!(
        r#"{base}
[points.engineering_range]
low = 0.0
high = 200.0

[points.write_limits]
min = 0.0
max = 150.0
"#,
        base = single_point_config(
            "ValveOpening",
            "double",
            "50.0",
            "read_write",
            "line.valve.opening"
        )
    ));
    let store = store_with(&[("ValveOpening", PointValue::Double(50.0))]);
    let calls = Arc::new(Mutex::new(Vec::<(String, PointValue)>::new()));
    let handler_calls = Arc::clone(&calls);
    let harness = Harness::start(config, store, move |dtsp_id: &str, value: &PointValue| {
        handler_calls
            .lock()
            .unwrap()
            .push((dtsp_id.to_owned(), value.clone()));
        Ok(())
    });

    // 超过写入限制：即使类型正确也必须丢弃，且不得调用 DTSP 回调。
    harness.queue.push(PointWriteRequest {
        point_id: "ValveOpening".into(),
        value: PointValue::Double(150.5),
    });
    wait_until("越界写回被丢弃", || {
        harness.handle.stats().write_dropped == 1
    });
    assert!(
        calls.lock().unwrap().is_empty(),
        "越界写回不应调用 DTSP 回调"
    );

    // 边界值允许：write_limits.max 本身可写入。
    harness.queue.push(PointWriteRequest {
        point_id: "ValveOpening".into(),
        value: PointValue::Double(150.0),
    });
    wait_until("边界写回成功", || {
        harness.handle.stats().write_applied == 1
    });
    assert_eq!(
        calls.lock().unwrap().as_slice(),
        &[("line.valve.opening".to_owned(), PointValue::Double(150.0))]
    );
    assert_eq!(harness.handle.stats().write_dropped, 1);
}

#[test]
fn slow_write_handler_does_not_block_sample_forwarding() {
    let config = validated_points(&format!(
        "{}\n{}",
        single_point_config(
            "ValveOpening",
            "double",
            "50.0",
            "read_write",
            "line.valve.opening"
        ),
        r#"[[points]]
id = "Temperature"
parent = "Process"
browse_name = "Temperature"
display_name = "Temperature"
point_kind = "telemetry"
data_type = "double"
initial_value = 25.0
access = "read_only"

[points.dtsp]
id = "line.temp"
"#
    ));
    let store = store_with(&[
        ("ValveOpening", PointValue::Double(50.0)),
        ("Temperature", PointValue::Double(25.0)),
    ]);
    let (started_tx, started_rx) = mpsc::channel();
    let harness = Harness::start(config, store, move |_: &str, _: &PointValue| {
        let _ = started_tx.send(());
        thread::sleep(Duration::from_millis(350));
        Ok::<(), DtspWriteError>(())
    });

    harness.queue.push(PointWriteRequest {
        point_id: "ValveOpening".into(),
        value: PointValue::Double(75.0),
    });
    started_rx
        .recv_timeout(Duration::from_secs(1))
        .expect("写回线程应开始执行慢回调");

    let published_at = std::time::Instant::now();
    harness
        .handle
        .publish_with_time("line.temp", PointValue::Double(33.0), SystemTime::now());
    let update = harness.recv_for("Temperature", Duration::from_secs(1));
    assert_eq!(update.value, PointValue::Double(33.0));
    assert!(
        published_at.elapsed() < Duration::from_millis(250),
        "写回调阻塞时采集转发仍应继续（实际 {:?}）",
        published_at.elapsed()
    );
    wait_until("慢写回调最终完成", || {
        harness.handle.stats().write_applied == 1
    });
}

#[test]
fn generation_change_discards_old_pending_writes_before_using_new_mapping() {
    let gen0 = validated_points(&single_point_config(
        "ValveOpening",
        "double",
        "50.0",
        "read_write",
        "line.valve.a",
    ));
    let store = store_with(&[("ValveOpening", PointValue::Double(50.0))]);
    let calls = Arc::new(Mutex::new(Vec::<(String, PointValue)>::new()));
    let handler_calls = Arc::clone(&calls);
    let harness = Harness::start_with_interval(
        gen0,
        store,
        move |dtsp_id: &str, value: &PointValue| {
            handler_calls
                .lock()
                .unwrap()
                .push((dtsp_id.to_owned(), value.clone()));
            Ok::<(), DtspWriteError>(())
        },
        Duration::from_millis(60),
    );

    // 旧代次请求在写回线程下一轮前入队；generation 立即变化，旧请求必须被丢弃，
    // 不能因为 point_id 相同就发到新映射的 dtsp_id 上。
    harness.queue.push(PointWriteRequest {
        point_id: "ValveOpening".into(),
        value: PointValue::Double(66.0),
    });
    let gen1 = validated_points(&single_point_config(
        "ValveOpening",
        "double",
        "70.0",
        "read_write",
        "line.valve.b",
    ));
    harness.replace_points(gen1);
    harness.wait_generation(1, Some(1));
    wait_until("旧代次写回请求被丢弃", || {
        harness.handle.stats().write_dropped >= 1
    });
    assert!(
        calls.lock().unwrap().is_empty(),
        "旧代次写入不得发送到新映射"
    );

    harness.queue.push(PointWriteRequest {
        point_id: "ValveOpening".into(),
        value: PointValue::Double(71.0),
    });
    wait_until("新代次写回成功", || {
        harness.handle.stats().write_applied == 1
    });
    assert_eq!(
        calls.lock().unwrap().as_slice(),
        &[("line.valve.b".to_owned(), PointValue::Double(71.0))]
    );
}

fn nested_contract_config() -> PointsConfig {
    validated_points(
        r#"[[objects]]
id = "Process"
browse_name = "Process"
display_name = "Process"

[[enums]]
id = "QualityFlag"
display_name = "质量标记"
variants = [
  { name = "Ok", value = 0 },
  { name = "Warn", value = 1 },
]

[[struct_types]]
id = "InnerType"
display_name = "内层结构"
fields = [
  { name = "Gain", data_type = "double", optional = true },
  { name = "Label", data_type = "string", optional = true },
  { name = "Curve", data_type = "double_array" },
  { name = "Codes", data_type = "int32_array" },
  { name = "Flag", data_type = "enum", enum_type = "QualityFlag" },
]

[[struct_types]]
id = "OuterType"
display_name = "外层结构"
fields = [
  { name = "Name", data_type = "string" },
  { name = "Inner", data_type = "structure", struct_type = "InnerType", optional = true },
  { name = "Items", data_type = "structure", struct_type = "InnerType", value_rank = 1 },
  { name = "Mode", data_type = "enum", enum_type = "QualityFlag", optional = true },
]

[[points]]
id = "Outer"
parent = "Process"
browse_name = "Outer"
display_name = "Outer"
point_kind = "telemetry"
data_type = "structure"
struct_type = "OuterType"
initial_value = { Name = "init", Items = [ { Curve = [1.0], Codes = [1], Flag = "Ok" } ] }
access = "read_only"

[points.dtsp]
id = "line.outer"
"#,
    )
}

fn inner_field(name: &str, value: StructureFieldValue) -> StructureField {
    StructureField {
        name: name.into(),
        value,
    }
}

fn inner_value(
    gain: StructureFieldValue,
    label: StructureFieldValue,
    curve: Vec<f64>,
    codes: Vec<i32>,
    flag: i32,
) -> StructureValue {
    StructureValue {
        fields: vec![
            inner_field("Gain", gain),
            inner_field("Label", label),
            inner_field("Curve", StructureFieldValue::DoubleArray(curve)),
            inner_field("Codes", StructureFieldValue::Int32Array(codes)),
            inner_field("Flag", StructureFieldValue::Int32(flag)),
        ],
    }
}

fn outer_fields(fields: Vec<StructureField>) -> PointValue {
    PointValue::Structure(StructureValue { fields })
}

#[test]
fn nested_structure_arrays_optional_fields_and_field_arrays_follow_contract() {
    let store_entry = PointValue::Structure(StructureValue {
        fields: vec![
            inner_field("Name", StructureFieldValue::String("init".into())),
            inner_field("Inner", StructureFieldValue::Null),
            inner_field(
                "Items",
                StructureFieldValue::StructureArray(vec![inner_value(
                    StructureFieldValue::Null,
                    StructureFieldValue::Null,
                    vec![1.0],
                    vec![1],
                    0,
                )]),
            ),
            inner_field("Mode", StructureFieldValue::Null),
        ],
    });
    let store = store_with(&[("Outer", store_entry)]);
    let harness = Harness::start(
        nested_contract_config(),
        store,
        |_: &str, _: &PointValue| Ok::<(), DtspWriteError>(()),
    );

    // 合法的缺省可选字段（Outer.Inner / Outer.Mode 与 Inner.Gain / Inner.Label 均省略），
    // 字段数组不要求与 initial_value 同长。
    let omitted_optional = outer_fields(vec![
        inner_field("Name", StructureFieldValue::String("sample-1".into())),
        inner_field(
            "Items",
            StructureFieldValue::StructureArray(vec![StructureValue {
                fields: vec![
                    inner_field(
                        "Curve",
                        StructureFieldValue::DoubleArray(vec![1.0, 2.0, 3.0]),
                    ),
                    inner_field("Codes", StructureFieldValue::Int32Array(vec![7, 8])),
                    inner_field("Flag", StructureFieldValue::Int32(1)),
                ],
            }]),
        ),
    ]);
    harness
        .handle
        .publish("line.outer", omitted_optional.clone());
    let update = harness.recv_for("Outer", Duration::from_secs(1));
    assert_eq!(update.value, omitted_optional);
    assert_eq!(update.quality, PointQuality::Good);

    // 嵌套结构数组元素字段非法：整体样本失败，保留最近有效值并发布 Bad。
    let bad_curve = outer_fields(vec![
        inner_field("Name", StructureFieldValue::String("bad-curve".into())),
        inner_field(
            "Items",
            StructureFieldValue::StructureArray(vec![inner_value(
                StructureFieldValue::Double(1.0),
                StructureFieldValue::String("x".into()),
                Vec::new(),
                vec![1],
                0,
            )]),
        ),
    ]);
    harness.handle.publish("line.outer", bad_curve);
    let update = harness.recv_for("Outer", Duration::from_secs(1));
    assert_eq!(update.value, omitted_optional);
    assert_eq!(update.quality, PointQuality::Bad);

    let empty_items = outer_fields(vec![
        inner_field("Name", StructureFieldValue::String("empty".into())),
        inner_field("Items", StructureFieldValue::StructureArray(Vec::new())),
    ]);
    harness.handle.publish("line.outer", empty_items);
    let update = harness.recv_for("Outer", Duration::from_secs(1));
    assert_eq!(update.value, omitted_optional);
    assert_eq!(update.quality, PointQuality::Bad);

    let unknown_nested_enum = outer_fields(vec![
        inner_field("Name", StructureFieldValue::String("bad-enum".into())),
        inner_field(
            "Items",
            StructureFieldValue::StructureArray(vec![inner_value(
                StructureFieldValue::Null,
                StructureFieldValue::Null,
                vec![1.0],
                vec![1],
                99,
            )]),
        ),
    ]);
    harness.handle.publish("line.outer", unknown_nested_enum);
    let update = harness.recv_for("Outer", Duration::from_secs(1));
    assert_eq!(update.value, omitted_optional);
    assert_eq!(update.quality, PointQuality::Bad);

    let missing_required_nested = outer_fields(vec![
        inner_field("Name", StructureFieldValue::String("missing".into())),
        inner_field(
            "Items",
            StructureFieldValue::StructureArray(vec![StructureValue {
                fields: vec![
                    inner_field("Curve", StructureFieldValue::DoubleArray(vec![1.0])),
                    inner_field("Codes", StructureFieldValue::Int32Array(vec![1])),
                ],
            }]),
        ),
    ]);
    harness
        .handle
        .publish("line.outer", missing_required_nested);
    let update = harness.recv_for("Outer", Duration::from_secs(1));
    assert_eq!(update.value, omitted_optional);
    assert_eq!(update.quality, PointQuality::Bad);

    let non_finite_double = outer_fields(vec![
        inner_field("Name", StructureFieldValue::String("nan".into())),
        inner_field(
            "Items",
            StructureFieldValue::StructureArray(vec![inner_value(
                StructureFieldValue::Double(f64::NAN),
                StructureFieldValue::Null,
                vec![1.0],
                vec![1],
                0,
            )]),
        ),
    ]);
    harness.handle.publish("line.outer", non_finite_double);
    let update = harness.recv_for("Outer", Duration::from_secs(1));
    assert_eq!(update.value, omitted_optional);
    assert_eq!(update.quality, PointQuality::Bad);

    let empty_int32_array = outer_fields(vec![
        inner_field("Name", StructureFieldValue::String("empty-codes".into())),
        inner_field(
            "Items",
            StructureFieldValue::StructureArray(vec![inner_value(
                StructureFieldValue::Null,
                StructureFieldValue::Null,
                vec![1.0],
                Vec::new(),
                0,
            )]),
        ),
    ]);
    harness.handle.publish("line.outer", empty_int32_array);
    let update = harness.recv_for("Outer", Duration::from_secs(1));
    assert_eq!(update.value, omitted_optional);
    assert_eq!(update.quality, PointQuality::Bad);

    // 可选字段显式 Null 与非空嵌套结构字段均合法；字段数值数组长度可随样本变化。
    let explicit_optional = outer_fields(vec![
        inner_field("Name", StructureFieldValue::String("sample-2".into())),
        inner_field(
            "Inner",
            StructureFieldValue::Structure(Box::new(inner_value(
                StructureFieldValue::Double(4.5),
                StructureFieldValue::String("nested".into()),
                vec![1.0, 2.0],
                vec![3],
                1,
            ))),
        ),
        inner_field(
            "Items",
            StructureFieldValue::StructureArray(vec![
                inner_value(
                    StructureFieldValue::Double(1.25),
                    StructureFieldValue::String("ok".into()),
                    vec![0.5, 1.5],
                    vec![0, 1, 2],
                    0,
                ),
                inner_value(
                    StructureFieldValue::Null,
                    StructureFieldValue::Null,
                    vec![9.0, 8.0, 7.0],
                    vec![4],
                    1,
                ),
            ]),
        ),
        inner_field("Mode", StructureFieldValue::Null),
    ]);
    harness
        .handle
        .publish("line.outer", explicit_optional.clone());
    let update = harness.recv_for("Outer", Duration::from_secs(1));
    assert_eq!(update.value, explicit_optional);
    assert_eq!(update.quality, PointQuality::Good);
    assert_eq!(harness.handle.stats().invalid_samples, 6);
}

#[test]
fn mapping_rebuild_failure_uses_empty_mapping_and_recovers_on_next_generation() {
    let config = validated_points(&single_point_config(
        "Temperature",
        "double",
        "25.0",
        "read_only",
        "line.temp",
    ));
    let store = store_with(&[("Temperature", PointValue::Double(25.0))]);
    let harness = Harness::start_with_interval(
        config,
        store,
        |_: &str, _: &PointValue| Ok::<(), DtspWriteError>(()),
        Duration::from_millis(30),
    );

    // 构造映射构建失败的配置（重复 dtsp_id），不经过 validate_points。
    let invalid: PointsConfig = toml::from_str::<PointsConfig>(&format!(
        "{}\n{}",
        single_point_config("Temperature", "double", "25.0", "read_only", "line.temp"),
        single_point_config("Pressure", "double", "1.2", "read_only", "line.temp"),
    ))
    .expect("非法映射测试配置应能解析")
    .expand_structs()
    .expect("非法映射测试配置应能展开");
    harness.replace_points(invalid);
    harness.wait_generation(1, Some(0));

    let before = harness.handle.stats().dropped_unknown;
    harness
        .handle
        .publish("line.temp", PointValue::Double(99.0));
    assert_eq!(harness.handle.stats().dropped_unknown, before + 1);
    thread::sleep(Duration::from_millis(60));
    assert!(
        harness.rx.try_recv().is_err(),
        "映射构建失败期间不得向任何点位发布样本"
    );

    let recovered = validated_points(&single_point_config(
        "Temperature",
        "double",
        "25.0",
        "read_only",
        "line.temp.recovered",
    ));
    harness.replace_points(recovered);
    harness.wait_generation(2, Some(1));
    harness
        .handle
        .publish("line.temp.recovered", PointValue::Double(42.0));
    let update = harness.recv_for("Temperature", Duration::from_secs(1));
    assert_eq!(update.value, PointValue::Double(42.0));
    assert_eq!(update.quality, PointQuality::Good);
    assert_eq!(
        harness.handle.stats().mapping_generation,
        Some(2),
        "恢复后应记录新代次映射"
    );
}
