//! 端到端：真实 MQTT 报文往返（测试内起最小 broker）。
//!
//! 覆盖三件事：
//! 1. 上行——`PointStore` 更新能出现在 `<prefix>/points/<id>`；
//! 2. 下行——`<prefix>/set/<id>` 的消息能写进 `PointStore`，并由上行回灌闭环；
//! 3. 拒绝——类型不匹配/未知点位不写库，只计 `rejected`。

mod support;

use comm_config::{MqttConfig, MqttRole};
use comm_core::{PointMetadata, PointStore, PointValue};
use comm_mqtt::{MqttConnection, spawn};
use std::sync::Arc;
use std::time::Duration;
use support::{ConnectCredentials, spawn_broker};

const PREFIX: &str = "dtsp/process";
const POINT: &str = "Process.Pressure";

fn connection(port: u16, role: MqttRole) -> MqttConnection {
    MqttConnection {
        id: "test".into(),
        role,
        config: MqttConfig {
            broker: "127.0.0.1".into(),
            port,
            client_id: "comm-mqtt-test".into(),
            keep_alive_secs: 10,
            topic_prefix: PREFIX.into(),
            qos: 0,
            retain: false,
            // 测试里把合并窗口压到 50ms，缩短等待。
            flush_interval_ms: Some(50),
            username: None,
            password: None,
            tls: None,
        },
    }
}

async fn wait_until(mut predicate: impl FnMut() -> bool, timeout: Duration) -> bool {
    let deadline = tokio::time::Instant::now() + timeout;
    while tokio::time::Instant::now() < deadline {
        if predicate() {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    predicate()
}

#[tokio::test]
async fn publishes_point_updates_to_points_topic() {
    let mut broker = spawn_broker().await;
    let store = Arc::new(PointStore::new(64));
    store.register(POINT, PointValue::Double(1.0)).unwrap();
    // 可写性必须显式声明：register 只建点位，不放宽写权限。
    store
        .register_metadata(
            POINT.into(),
            PointMetadata {
                access: comm_core::AccessLevel::READ_WRITE,
                ..PointMetadata::default()
            },
        )
        .unwrap();

    let handle = spawn(
        Arc::clone(&store),
        connection(broker.addr.port(), MqttRole::Publisher),
    )
    .expect("启动桥接");

    // 客户端连上后 bridge 会先发一轮快照，再按 interval 发增量。
    store.update(POINT, PointValue::Double(2.5)).unwrap();

    let mut saw_update = false;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while tokio::time::Instant::now() < deadline && !saw_update {
        let Some((topic, payload)) = broker.next_received(Duration::from_millis(500)).await else {
            continue;
        };
        assert_eq!(topic, format!("{PREFIX}/points/{POINT}"));
        let parsed: serde_json::Value =
            serde_json::from_slice(&payload).expect("payload 应是 JSON");
        if parsed["value"] == serde_json::json!(2.5) {
            assert_eq!(parsed["type"], "double");
            assert_eq!(parsed["quality"], "good");
            saw_update = true;
        }
    }

    assert!(saw_update, "5s 内没有在 points topic 收到 2.5");
    assert!(handle.stats().published >= 1);
    handle.shutdown().await;
}

/// T11：多 ns 只影响发现键，MQTT 上行仍按全局 point_id 生成 topic。
#[tokio::test]
async fn point_ids_from_multiple_namespaces_keep_their_own_topics() {
    let mut broker = spawn_broker().await;
    let store = Arc::new(PointStore::new(64));
    let points = ["LabTemperature", "DemoTemperature"];
    for (index, point) in points.iter().enumerate() {
        store
            .register(*point, PointValue::Double(index as f64 + 1.0))
            .unwrap();
        store
            .register_metadata(
                (*point).into(),
                PointMetadata {
                    access: comm_core::AccessLevel::READ_WRITE,
                    ..PointMetadata::default()
                },
            )
            .unwrap();
    }

    let handle = spawn(
        Arc::clone(&store),
        connection(broker.addr.port(), MqttRole::Publisher),
    )
    .expect("启动桥接");

    // 多 ns 只影响发现键，MQTT 仍按配置里的全局唯一点位 ID 生成 topic。
    store
        .update("LabTemperature", PointValue::Double(11.0))
        .unwrap();
    store
        .update("DemoTemperature", PointValue::Double(22.0))
        .unwrap();

    let mut seen = std::collections::HashSet::new();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while tokio::time::Instant::now() < deadline && seen.len() < points.len() {
        let Some((topic, payload)) = broker.next_received(Duration::from_millis(500)).await else {
            continue;
        };
        for point in points {
            if topic != format!("{PREFIX}/points/{point}") {
                continue;
            }
            let parsed: serde_json::Value = serde_json::from_slice(&payload).unwrap();
            if parsed["value"]
                == serde_json::json!(if point == "LabTemperature" {
                    11.0
                } else {
                    22.0
                })
            {
                seen.insert(point);
            }
        }
    }

    assert_eq!(
        seen.len(),
        points.len(),
        "两个 ns 的点位应分别出现在各自的 point_id topic: {seen:?}"
    );
    assert!(
        seen.iter().all(|point| !point.contains('#')),
        "MQTT topic 不得使用发现键或别名前缀: {seen:?}"
    );
    handle.shutdown().await;
}

#[tokio::test]
async fn writes_store_from_set_topic_and_echoes_back() {
    let mut broker = spawn_broker().await;
    let store = Arc::new(PointStore::new(64));
    store.register(POINT, PointValue::Double(0.0)).unwrap();
    store
        .register_metadata(
            POINT.into(),
            PointMetadata {
                access: comm_core::AccessLevel::READ_WRITE,
                ..PointMetadata::default()
            },
        )
        .unwrap();

    let handle = spawn(
        Arc::clone(&store),
        connection(broker.addr.port(), MqttRole::Both),
    )
    .expect("启动桥接");

    // 等客户端连上并完成订阅，否则注入的消息会被 broker 丢掉。
    let connected = wait_until(
        || {
            broker
                .connections
                .load(std::sync::atomic::Ordering::Relaxed)
                >= 1
        },
        Duration::from_secs(5),
    )
    .await;
    assert!(connected, "客户端未连上 broker");
    tokio::time::sleep(Duration::from_millis(300)).await;

    broker
        .inject
        .send((format!("{PREFIX}/set/{POINT}"), b"{\"value\":3.5}".to_vec()))
        .expect("注入下行指令");

    let written = wait_until(
        || {
            store
                .get(POINT)
                .map(|state| state.value == PointValue::Double(3.5))
                .unwrap_or(false)
        },
        Duration::from_secs(3),
    )
    .await;
    assert!(written, "下行指令没有写进 PointStore");
    assert_eq!(handle.stats().written, 1);

    // 闭环：写入后上行应把新值发回 points topic。
    let mut echoed = false;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    while tokio::time::Instant::now() < deadline {
        let Some((topic, payload)) = broker.next_received(Duration::from_millis(300)).await else {
            continue;
        };
        if topic == format!("{PREFIX}/points/{POINT}") {
            let parsed: serde_json::Value = serde_json::from_slice(&payload).unwrap();
            if parsed["value"] == serde_json::json!(3.5) {
                echoed = true;
                break;
            }
        }
    }
    assert!(echoed, "写入后没有回灌到 points topic");

    handle.shutdown().await;
}

#[tokio::test]
async fn structure_downlink_accepts_whole_object_and_rejects_partial() {
    use comm_core::{StructureField, StructureFieldValue, StructureValue};

    let broker = spawn_broker().await;
    let store = Arc::new(PointStore::new(64));
    let initial = PointValue::Structure(StructureValue {
        fields: vec![
            StructureField {
                name: "Kp".into(),
                value: StructureFieldValue::Double(1.0),
            },
            StructureField {
                name: "Name".into(),
                value: StructureFieldValue::String("pid-1".into()),
            },
            StructureField {
                name: "Mode".into(),
                value: StructureFieldValue::Int32(1),
            },
        ],
    });
    store.register(POINT, initial).unwrap();
    store
        .register_metadata(
            POINT.into(),
            PointMetadata {
                access: comm_core::AccessLevel::READ_WRITE,
                ..PointMetadata::default()
            },
        )
        .unwrap();

    let handle = spawn(
        Arc::clone(&store),
        connection(broker.addr.port(), MqttRole::Both),
    )
    .expect("启动桥接");

    let connected = wait_until(
        || {
            broker
                .connections
                .load(std::sync::atomic::Ordering::Relaxed)
                >= 1
        },
        Duration::from_secs(5),
    )
    .await;
    assert!(connected, "客户端未连上 broker");
    tokio::time::sleep(Duration::from_millis(300)).await;

    broker
        .inject
        .send((
            format!("{PREFIX}/set/{POINT}"),
            br#"{"value":{"Kp":2.5,"Name":"pid-2","Mode":0}}"#.to_vec(),
        ))
        .expect("注入结构下行指令");
    let expected = PointValue::Structure(StructureValue {
        fields: vec![
            StructureField {
                name: "Kp".into(),
                value: StructureFieldValue::Double(2.5),
            },
            StructureField {
                name: "Name".into(),
                value: StructureFieldValue::String("pid-2".into()),
            },
            StructureField {
                name: "Mode".into(),
                value: StructureFieldValue::Int32(0),
            },
        ],
    });
    let written = wait_until(
        || {
            store
                .get(POINT)
                .map(|state| state.value == expected)
                .unwrap_or(false)
        },
        Duration::from_secs(3),
    )
    .await;
    assert!(written, "结构下行整值对象没有写进 PointStore");
    assert_eq!(handle.stats().written, 1);

    // 缺字段的结构对象应被拒绝，值不变。
    broker
        .inject
        .send((
            format!("{PREFIX}/set/{POINT}"),
            br#"{"value":{"Kp":3.0}}"#.to_vec(),
        ))
        .expect("注入非法结构下行指令");
    let rejected = wait_until(|| handle.stats().rejected >= 1, Duration::from_secs(3)).await;
    assert!(rejected, "缺字段的结构下行应被拒绝并计数");
    assert_eq!(store.get(POINT).unwrap().value, expected);
    assert_eq!(handle.stats().written, 1);

    handle.shutdown().await;
}

#[tokio::test]
async fn rejects_type_mismatch_and_unknown_points() {
    let broker = spawn_broker().await;
    let store = Arc::new(PointStore::new(64));
    store.register(POINT, PointValue::Double(0.0)).unwrap();
    store
        .register_metadata(
            POINT.into(),
            PointMetadata {
                access: comm_core::AccessLevel::READ_WRITE,
                ..PointMetadata::default()
            },
        )
        .unwrap();

    let handle = spawn(
        Arc::clone(&store),
        connection(broker.addr.port(), MqttRole::Both),
    )
    .expect("启动桥接");

    let connected = wait_until(
        || {
            broker
                .connections
                .load(std::sync::atomic::Ordering::Relaxed)
                >= 1
        },
        Duration::from_secs(5),
    )
    .await;
    assert!(connected);
    tokio::time::sleep(Duration::from_millis(300)).await;

    broker
        .inject
        .send((format!("{PREFIX}/set/{POINT}"), b"not-a-number".to_vec()))
        .unwrap();
    broker
        .inject
        .send((format!("{PREFIX}/set/No.Such.Point"), b"1".to_vec()))
        .unwrap();

    let rejected = wait_until(|| handle.stats().rejected >= 2, Duration::from_secs(3)).await;
    assert!(rejected, "非法下行指令应被拒绝并计数");
    // 值没被改动。
    assert_eq!(store.get(POINT).unwrap().value, PointValue::Double(0.0));
    assert_eq!(handle.stats().written, 0);

    handle.shutdown().await;
}

#[tokio::test]
async fn shutdown_stops_publishing() {
    let broker = spawn_broker().await;
    let store = Arc::new(PointStore::new(64));
    store.register(POINT, PointValue::Double(0.0)).unwrap();
    store
        .register_metadata(
            POINT.into(),
            PointMetadata {
                access: comm_core::AccessLevel::READ_WRITE,
                ..PointMetadata::default()
            },
        )
        .unwrap();

    let handle = spawn(
        Arc::clone(&store),
        connection(broker.addr.port(), MqttRole::Publisher),
    )
    .expect("启动桥接");
    tokio::time::sleep(Duration::from_millis(300)).await;
    handle.shutdown().await;

    // 退出后继续写库不应再有上行（broker 已无连接可数，这里只验证不 panic、能干净收尾）。
    store.update(POINT, PointValue::Double(9.0)).unwrap();
    tokio::time::sleep(Duration::from_millis(200)).await;
}

/// 鉴权字段必须真的出现在 CONNECT 报文里（不是只在配置里躺着的字段）。
#[tokio::test]
async fn connect_carries_username_and_password() {
    let broker = spawn_broker().await;
    let store = Arc::new(PointStore::new(16));
    store.register(POINT, PointValue::Double(1.0)).unwrap();

    let mut config = connection(broker.addr.port(), MqttRole::Publisher);
    config.config.username = Some("edge".into());
    config.config.password = Some("secret".into());

    let handle = spawn(Arc::clone(&store), config).expect("启动桥接");
    let expected = ConnectCredentials {
        username: Some("edge".into()),
        password: Some("secret".into()),
    };

    let seen = wait_until(
        || broker.credentials.lock().unwrap().as_ref() == Some(&expected),
        Duration::from_secs(5),
    )
    .await;
    assert!(
        seen,
        "CONNECT 未带出用户名/密码：{:?}",
        broker.credentials.lock().unwrap()
    );

    handle.shutdown().await;
}

#[tokio::test]
async fn downlink_respects_access_level_and_write_limits() {
    let broker = spawn_broker().await;
    let store = Arc::new(PointStore::new(64));
    let writable = "Process.Temperature";
    let read_only = "Process.Locked";
    store.register(writable, PointValue::Double(25.0)).unwrap();
    store
        .register_metadata(
            writable.into(),
            PointMetadata {
                access: comm_core::AccessLevel::READ_WRITE,
                write_limits: Some(comm_core::WriteLimits::new(0.0, 150.0)),
                ..PointMetadata::default()
            },
        )
        .unwrap();
    store.register(read_only, PointValue::Double(10.0)).unwrap();
    store
        .register_metadata(
            read_only.into(),
            PointMetadata {
                access: comm_core::AccessLevel::READ_ONLY,
                write_limits: Some(comm_core::WriteLimits::new(0.0, 150.0)),
                ..PointMetadata::default()
            },
        )
        .unwrap();

    let handle = spawn(
        Arc::clone(&store),
        connection(broker.addr.port(), MqttRole::Both),
    )
    .expect("启动桥接");

    let connected = wait_until(
        || {
            broker
                .connections
                .load(std::sync::atomic::Ordering::Relaxed)
                >= 1
        },
        Duration::from_secs(5),
    )
    .await;
    assert!(connected, "客户端未连上 broker");
    tokio::time::sleep(Duration::from_millis(300)).await;

    // 只读点位：MQTT 下行写入必须被 PointStore 拒绝。
    broker
        .inject
        .send((
            format!("{PREFIX}/set/{read_only}"),
            br#"{"value":5.0}"#.to_vec(),
        ))
        .expect("注入只读点位下行指令");
    let rejected = wait_until(|| handle.stats().rejected >= 1, Duration::from_secs(3)).await;
    assert!(rejected, "只读点位的 MQTT 写入应被拒绝并计数");
    assert_eq!(
        store.get(read_only).unwrap().value,
        PointValue::Double(10.0),
        "只读点位写入失败后值不得变化"
    );
    assert_eq!(handle.stats().written, 0);

    // 写入限制越界：即使点位可读写也必须被拒绝。
    broker
        .inject
        .send((
            format!("{PREFIX}/set/{writable}"),
            br#"{"value":150.5}"#.to_vec(),
        ))
        .expect("注入越界下行指令");
    let rejected = wait_until(|| handle.stats().rejected >= 2, Duration::from_secs(3)).await;
    assert!(rejected, "超过 write_limits 的 MQTT 写入应被拒绝并计数");
    assert_eq!(
        store.get(writable).unwrap().value,
        PointValue::Double(25.0),
        "越界写入不得改变点位值"
    );
    assert_eq!(handle.stats().written, 0);

    // 合法范围内写入应成功。
    broker
        .inject
        .send((
            format!("{PREFIX}/set/{writable}"),
            br#"{"value":150.0}"#.to_vec(),
        ))
        .expect("注入合法下行指令");
    let written = wait_until(
        || {
            store
                .get(writable)
                .map(|state| state.value == PointValue::Double(150.0))
                .unwrap_or(false)
        },
        Duration::from_secs(3),
    )
    .await;
    assert!(written, "写入限制内的合法值应写入成功");
    assert_eq!(handle.stats().written, 1);

    handle.shutdown().await;
}
