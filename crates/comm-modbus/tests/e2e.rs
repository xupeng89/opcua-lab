//! 端到端：真实 Modbus TCP 报文往返（测试内起假从站）。

mod support;

use comm_core::source::{PointUpdateSink, PointValueSource, SourceRuntimeContext};
use comm_core::{
    PointMetadata, PointQuality, PointStore, PointValue, PointWriteRequest, WriteBackQueue,
};
use comm_modbus::{ModbusClient, ModbusSource};
use comm_points::{PointDataType, PointsConfig};
use std::{
    sync::{
        Arc, RwLock,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    thread,
    time::Duration,
};
use support::{FakeSlave, spawn_fake_slave};

fn points_config(toml_text: &str) -> PointsConfig {
    toml::from_str(toml_text).expect("点位配置解析失败")
}

/// 起一个采集线程：假从站 → ModbusSource → PointStore。
struct Harness {
    shutdown: Arc<AtomicBool>,
    store: PointStore,
    write_back: Option<WriteBackQueue>,
    worker: Option<thread::JoinHandle<()>>,
}

impl Harness {
    fn start(points: PointsConfig, slave: &FakeSlave) -> Self {
        Self::start_inner(points, slave, None)
    }

    /// 带回写队列的采集：测试里往队列塞请求，验证真正下发给从站。
    fn start_with_write_back(points: PointsConfig, slave: &FakeSlave) -> Self {
        Self::start_inner(points, slave, Some(WriteBackQueue::new()))
    }

    fn start_inner(
        points: PointsConfig,
        slave: &FakeSlave,
        write_back: Option<WriteBackQueue>,
    ) -> Self {
        let shutdown = Arc::new(AtomicBool::new(false));
        let store = PointStore::new(64);
        for point in &points.points {
            // 初始值类型必须和点位类型一致，否则后续 update 会类型不匹配。
            let initial = match point.data_type {
                PointDataType::Boolean => PointValue::Boolean(false),
                PointDataType::Int32 | PointDataType::Enum => PointValue::Int32(0),
                _ => PointValue::Double(0.0),
            };
            store.register(point.id.clone(), initial).unwrap();
        }

        let mut context = SourceRuntimeContext::new(
            Arc::new(RwLock::new(points)),
            Arc::new(AtomicU64::new(0)),
            Arc::clone(&shutdown),
            store.clone(),
        );
        if let Some(queue) = &write_back {
            context = context.with_write_back(queue.clone());
        }

        let mut source = ModbusSource::new(
            "test",
            format!("127.0.0.1:{}", slave.port()),
            1,
            Duration::from_millis(20),
            Duration::from_millis(500),
        );

        let sink_store = store.clone();
        let worker = thread::spawn(move || {
            let mut sink = PointUpdateSink::new(move |update| {
                sink_store
                    .update_with_quality(&update.point_id, update.value, update.quality)
                    .is_ok()
            });
            source.run(&context, &mut sink);
        });

        Self {
            shutdown,
            store,
            write_back,
            worker: Some(worker),
        }
    }

    fn stop(&mut self) {
        self.shutdown.store(true, Ordering::Relaxed);
        if let Some(worker) = self.worker.take() {
            worker.join().expect("采集线程异常退出");
        }
    }
}

fn wait_until(mut predicate: impl FnMut() -> bool, timeout: Duration) -> bool {
    let deadline = std::time::Instant::now() + timeout;
    while std::time::Instant::now() < deadline {
        if predicate() {
            return true;
        }
        thread::sleep(Duration::from_millis(10));
    }
    predicate()
}

const OBJECT: &str = r#"
[[objects]]
id = "Process"
browse_name = "Process"
display_name = "Process"
"#;

#[test]
fn reads_holding_registers_and_scales_into_points() {
    let slave = spawn_fake_slave();
    // 原始 1500 → 150.0（scale 0.1）
    slave.set_register(100, 1500);
    // 0x42480000 = 50.0 的 f32，高字在前
    slave.set_register(102, 0x4248);
    slave.set_register(103, 0x0000);

    let points = points_config(&format!(
        r#"{OBJECT}
[[points]]
id = "Pressure"
parent = "Process"
browse_name = "Pressure"
display_name = "Pressure"
data_type = "double"
access = "read_only"
[points.modbus]
address = 100
raw = "u16"
scale = 0.1

[[points]]
id = "Temperature"
parent = "Process"
browse_name = "Temperature"
display_name = "Temperature"
data_type = "double"
access = "read_only"
[points.modbus]
address = 102
raw = "f32"
"#
    ));

    let mut harness = Harness::start(points, &slave);
    let ok = wait_until(
        || {
            harness
                .store
                .get("Pressure")
                .map(|s| s.value == PointValue::Double(150.0))
                .unwrap_or(false)
                && harness
                    .store
                    .get("Temperature")
                    .map(|s| s.value == PointValue::Double(50.0))
                    .unwrap_or(false)
        },
        Duration::from_secs(3),
    );

    assert!(
        ok,
        "没读到期望值：Pressure={:?} Temperature={:?}",
        harness.store.get("Pressure").ok().map(|s| s.value),
        harness.store.get("Temperature").ok().map(|s| s.value)
    );
    assert_eq!(
        harness.store.get("Pressure").unwrap().quality,
        PointQuality::Good
    );
    harness.stop();
}

#[test]
fn exception_response_degrades_points_to_bad() {
    let slave = spawn_fake_slave();
    slave.set_register(200, 1000);

    let points = points_config(&format!(
        r#"{OBJECT}
[[points]]
id = "Flow"
parent = "Process"
browse_name = "Flow"
display_name = "Flow"
data_type = "double"
access = "read_only"
[points.modbus]
address = 200
raw = "u16"
"#
    ));

    let mut harness = Harness::start(points, &slave);
    assert!(
        wait_until(
            || harness
                .store
                .get("Flow")
                .map(|s| s.value == PointValue::Double(1000.0))
                .unwrap_or(false),
            Duration::from_secs(3),
        ),
        "先要读到正常值"
    );

    // 从站开始返回异常码 0x02（非法数据地址）
    slave.set_exception(Some(0x02));
    let degraded = wait_until(
        || {
            harness
                .store
                .get("Flow")
                .map(|s| s.quality == PointQuality::Bad)
                .unwrap_or(false)
        },
        Duration::from_secs(3),
    );
    assert!(degraded, "异常响应应把点位质量降为 Bad");
    // 值保持上一次采集结果，不清零。
    assert_eq!(
        harness.store.get("Flow").unwrap().value,
        PointValue::Double(1000.0)
    );

    // 恢复后质量回到 Good。
    slave.set_exception(None);
    assert!(
        wait_until(
            || harness
                .store
                .get("Flow")
                .map(|s| s.quality == PointQuality::Good)
                .unwrap_or(false),
            Duration::from_secs(3),
        ),
        "异常恢复后质量应回到 Good"
    );
    harness.stop();
}

#[test]
fn client_writes_coils_on_the_slave() {
    let slave = spawn_fake_slave();
    let mut client = ModbusClient::new(
        format!("127.0.0.1:{}", slave.port()),
        Duration::from_millis(500),
    );

    client.write_single_coil(1, 7, true).expect("写单线圈");
    assert!(slave.bit(7));
    client.write_single_coil(1, 7, false).expect("复位单线圈");
    assert!(!slave.bit(7));

    client
        .write_multiple_coils(1, 20, &[true, false, true])
        .expect("写多线圈");
    assert!(slave.bit(20));
    assert!(!slave.bit(21));
    assert!(slave.bit(22));

    // 写完能按位读回来。
    match client
        .read(1, comm_modbus::RegisterKind::Coil, 20, 3)
        .unwrap()
    {
        comm_modbus::ReadResult::Bits(bits) => assert_eq!(bits, vec![true, false, true]),
        other => panic!("期望位数据，得到 {other:?}"),
    }
    assert_eq!(slave.functions(), vec![0x05, 0x05, 0x0f, 0x01]);

    slave.shutdown();
}

#[test]
fn ua_style_coil_write_is_forwarded() {
    let slave = spawn_fake_slave();
    let points = points_config(&format!(
        r#"{OBJECT}
[[points]]
id = "Running"
parent = "Process"
browse_name = "Running"
display_name = "Running"
data_type = "boolean"
access = "read_write"
[points.modbus]
register = "coil"
address = 30
raw = "bool"
"#
    ));

    let mut harness = Harness::start_with_write_back(points, &slave);
    assert!(
        wait_until(
            || harness.store.get("Running").is_ok(),
            Duration::from_secs(2)
        ),
        "采集未建立"
    );

    harness
        .store
        .register_metadata(
            "Running".into(),
            PointMetadata {
                access: comm_core::AccessLevel::READ_WRITE,
                ..PointMetadata::default()
            },
        )
        .expect("注册元信息失败");
    harness
        .store
        .write_external("Running", PointValue::Boolean(true))
        .expect("写入失败");
    harness
        .write_back
        .as_ref()
        .expect("缺少回写队列")
        .push(PointWriteRequest {
            point_id: "Running".into(),
            value: PointValue::Boolean(true),
        });

    assert!(
        wait_until(|| slave.bit(30), Duration::from_secs(2)),
        "线圈 30 未收到写入"
    );
    assert!(slave.functions().contains(&0x05), "单点线圈写应走 FC05");

    // 下一轮采集把线圈状态读回来，证明写入与采集闭环。
    assert!(
        wait_until(
            || harness.store.get("Running").is_ok_and(|state| {
                state.value == PointValue::Boolean(true) && state.quality == PointQuality::Good
            }),
            Duration::from_secs(2),
        ),
        "回读值与回写值不一致"
    );

    harness.stop();
}

#[test]
fn reads_coils_as_booleans() {
    let slave = spawn_fake_slave();
    slave.set_bit(7, true);
    slave.set_bit(9, true);

    let points = points_config(&format!(
        r#"{OBJECT}
[[points]]
id = "Running"
parent = "Process"
browse_name = "Running"
display_name = "Running"
data_type = "boolean"
access = "read_only"
[points.modbus]
register = "coil"
address = 7
raw = "bool"
"#
    ));

    let mut harness = Harness::start(points, &slave);
    assert!(
        wait_until(
            || harness
                .store
                .get("Running")
                .map(|s| s.value == PointValue::Boolean(true))
                .unwrap_or(false),
            Duration::from_secs(3),
        ),
        "线圈应为 true"
    );
    harness.stop();
}

#[test]
fn client_writes_registers_on_the_slave() {
    let slave = spawn_fake_slave();
    let mut client = ModbusClient::new(
        format!("127.0.0.1:{}", slave.port()),
        Duration::from_millis(500),
    );

    client
        .write_single_register(1, 50, 1234)
        .expect("写单寄存器");
    assert_eq!(slave.register(50), Some(1234));

    client
        .write_multiple_registers(1, 60, &[11, 22, 33])
        .expect("写多寄存器");
    assert_eq!(slave.register(60), Some(11));
    assert_eq!(slave.register(61), Some(22));
    assert_eq!(slave.register(62), Some(33));

    // 写完能读回来。
    let result = client
        .read(1, comm_modbus::RegisterKind::Holding, 60, 3)
        .unwrap();
    match result {
        comm_modbus::ReadResult::Words(words) => assert_eq!(words, vec![11, 22, 33]),
        other => panic!("期望寄存器数据，得到 {other:?}"),
    }

    slave.shutdown();
}

#[test]
fn collection_survives_slave_going_away() {
    let slave = spawn_fake_slave();
    slave.set_register(10, 7);

    let points = points_config(&format!(
        r#"{OBJECT}
[[points]]
id = "P"
parent = "Process"
browse_name = "P"
display_name = "P"
data_type = "double"
access = "read_only"
[points.modbus]
address = 10
raw = "u16"
"#
    ));

    let mut harness = Harness::start(points, &slave);
    assert!(wait_until(
        || harness
            .store
            .get("P")
            .map(|s| s.value == PointValue::Double(7.0))
            .unwrap_or(false),
        Duration::from_secs(3),
    ));

    // 从站整体消失：采集线程不该 panic 退出，质量降 Bad。
    slave.shutdown();
    assert!(
        wait_until(
            || harness
                .store
                .get("P")
                .map(|s| s.quality == PointQuality::Bad)
                .unwrap_or(false),
            Duration::from_secs(3),
        ),
        "断链后应降 Bad"
    );

    harness.stop();
}

#[test]
fn ua_style_write_is_forwarded_to_the_slave() {
    let slave = spawn_fake_slave();
    // 初始 0.0（0x0000/0x0000），f32 高字在前
    slave.set_register(102, 0x0000);
    slave.set_register(103, 0x0000);

    let points = points_config(&format!(
        r#"{OBJECT}
[[points]]
id = "Temperature"
parent = "Process"
browse_name = "Temperature"
display_name = "Temperature"
data_type = "double"
access = "read_write"
[points.modbus]
address = 102
raw = "f32"
"#
    ));

    let mut harness = Harness::start_with_write_back(points, &slave);
    let result = wait_until(
        || harness.store.get("Temperature").is_ok(),
        Duration::from_secs(2),
    );
    assert!(result, "采集未建立");

    // write_external 要求业务显式声明可写；UA 侧的点位配置在注册时会带上这条元信息。
    harness
        .store
        .register_metadata(
            "Temperature".into(),
            PointMetadata {
                access: comm_core::AccessLevel::READ_WRITE,
                ..PointMetadata::default()
            },
        )
        .expect("注册元信息失败");

    // 模拟 UA 侧写入成功：值已落 PointStore，回写队列收到同一次写入。
    harness
        .store
        .write_external("Temperature", PointValue::Double(60.0))
        .expect("写入失败");
    harness
        .write_back
        .as_ref()
        .expect("缺少回写队列")
        .push(PointWriteRequest {
            point_id: "Temperature".into(),
            value: PointValue::Double(60.0),
        });

    let expected = 60.0f32.to_bits();
    let written = wait_until(
        || {
            slave.register(102) == Some((expected >> 16) as u16)
                && slave.register(103) == Some(expected as u16)
        },
        Duration::from_secs(2),
    );
    assert!(
        written,
        "从站寄存器未收到 f32 60.0：{:?}/{:?}",
        slave.register(102),
        slave.register(103)
    );

    // 下一轮采集把从站的 60.0 读回来（证明写入与采集闭环）。
    let read_back = wait_until(
        || {
            harness.store.get("Temperature").is_ok_and(|state| {
                matches!(state.value, PointValue::Double(value) if (value - 60.0).abs() < 1e-6)
            })
        },
        Duration::from_secs(2),
    );
    assert!(read_back, "回读值与回写值不一致");

    harness.stop();
}

#[test]
fn enum_point_reads_and_writes_as_int32_registers() {
    let slave = spawn_fake_slave();
    // 原始 i32 = 2（ProcessMode::Running），高字在前
    slave.set_register(300, 0x0000);
    slave.set_register(301, 0x0002);

    let points = points_config(&format!(
        r#"{OBJECT}
[[enums]]
id = "ProcessMode"
display_name = "模式"
variants = [
  {{ name = "Idle", value = 0 }},
  {{ name = "Running", value = 1 }},
  {{ name = "Fault", value = 2 }},
]

[[points]]
id = "Mode"
parent = "Process"
browse_name = "Mode"
display_name = "Mode"
data_type = "enum"
enum_type = "ProcessMode"
access = "read_write"
[points.modbus]
address = 300
"#
    ));

    let mut harness = Harness::start_with_write_back(points, &slave);
    assert!(
        wait_until(
            || harness
                .store
                .get("Mode")
                .is_ok_and(|state| state.value == PointValue::Int32(2)
                    && state.quality == PointQuality::Good),
            Duration::from_secs(3),
        ),
        "枚举点位应把 holding 寄存器读成 Int32: {:?}",
        harness.store.get("Mode").ok().map(|state| state.value)
    );

    harness
        .store
        .register_metadata(
            "Mode".into(),
            PointMetadata {
                access: comm_core::AccessLevel::READ_WRITE,
                ..PointMetadata::default()
            },
        )
        .expect("注册元信息失败");
    harness
        .store
        .write_external("Mode", PointValue::Int32(1))
        .expect("写入枚举 Int32 失败");
    harness
        .write_back
        .as_ref()
        .expect("缺少回写队列")
        .push(PointWriteRequest {
            point_id: "Mode".into(),
            value: PointValue::Int32(1),
        });

    assert!(
        wait_until(
            || slave.register(300) == Some(0) && slave.register(301) == Some(1),
            Duration::from_secs(2),
        ),
        "从站寄存器未收到枚举回写 i32=1: {:?}/{:?}",
        slave.register(300),
        slave.register(301)
    );
    assert!(
        wait_until(
            || harness
                .store
                .get("Mode")
                .is_ok_and(|state| state.value == PointValue::Int32(1)),
            Duration::from_secs(2),
        ),
        "回读值与枚举回写值不一致"
    );
    harness.stop();
}
