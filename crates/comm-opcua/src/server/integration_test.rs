//! 进程内真实 Server 集成测试：同进程启动 open62541 Server（真实 TCP 端点），
//! 测试自身持有 PointStore 句柄，可直接验证 OPC UA 写入是否落到内部存储与 revision。
//!
//! 子进程方式的测试（opcua-server/tests）无法接触 Server 内部 PointStore，
//! 因此任务 4.5/4.7 的存储一致性部分放在这里。全程走真实 OPC UA 协议与
//! open62541 客户端，不使用 Mock，也不新增任何对外 API。

use crate::client::{
    connect_checked, read_typed_value, resolve_namespace, write_typed_value, write_values,
};
use crate::data_source::WriteStats;
use crate::security::SecuritySettings;
use crate::server::address_space::configure_server;
use crate::server::node_registry::apply_points_store;
use comm_config::{OpcuaConfig, PointsConfig};
use comm_core::{PointQuality, PointStore, PointValue};
use open62541::{AsyncClient, ua};
use std::{
    net::TcpListener,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

const NAMESPACE_URI: &str = "urn:dtsp:opcua:lab";

/// Temperature 带 0..100 写入限值，Pressure 只读，覆盖接受/拒绝两条写入路径。
const POINTS_TOML: &str = r#"[[objects]]
id = "Process"
browse_name = "Process"
display_name = "In-process Process"

[[points]]
id = "Temperature"
parent = "Process"
browse_name = "Temperature"
display_name = "Temperature"
data_type = "double"
initial_value = 25.0
access = "read_write"

[points.limits]
min = 0.0
max = 100.0

[[points]]
id = "Pressure"
parent = "Process"
browse_name = "Pressure"
display_name = "Pressure"
data_type = "double"
initial_value = 1.2
access = "read_only"
"#;

fn free_port() -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").expect("分配临时端口失败");
    let port = listener.local_addr().expect("读取临时端口失败").port();
    drop(listener);
    port
}

/// 进程内 Server 守卫：持有取消标志与 runner 线程，drop 时兜底停机回收。
struct InProcessServer {
    stop: Arc<AtomicBool>,
    handle: Option<thread::JoinHandle<open62541::Result<()>>>,
    port: u16,
}

fn start_server(store: &PointStore) -> InProcessServer {
    let port = free_port();
    let points: PointsConfig = toml::from_str(POINTS_TOML).expect("测试点位配置解析失败");
    let opcua = OpcuaConfig {
        endpoint: format!("opc.tcp://127.0.0.1:{port}"),
        application_uri: "urn:dtsp:opcua:server".into(),
        namespace_uri: NAMESPACE_URI.into(),
        security_policy: "None".into(),
        security_mode: "None".into(),
        subscription: None,
        reliability: None,
        security: None,
    };
    let write_stats = Arc::new(WriteStats::default());
    let runtime = configure_server(&opcua, &points, store, &write_stats).expect("创建 Server 失败");

    let stop = Arc::new(AtomicBool::new(false));
    let runner_stop = Arc::clone(&stop);
    let handle = thread::spawn(move || {
        runtime
            .runner
            .run_until_cancelled(|| runner_stop.load(Ordering::Relaxed))
    });

    InProcessServer {
        stop,
        handle: Some(handle),
        port,
    }
}

impl InProcessServer {
    fn endpoint(&self) -> String {
        format!("opc.tcp://127.0.0.1:{}", self.port)
    }

    /// 主动停机并等待 runner 干净退出，确认监听端口已释放。
    fn shutdown(mut self) {
        self.stop.store(true, Ordering::Relaxed);
        let result = self
            .handle
            .take()
            .expect("runner 句柄缺失")
            .join()
            .expect("Server 线程异常");
        result.expect("Server runner 非正常退出");
        assert!(
            TcpListener::bind(("127.0.0.1", self.port)).is_ok(),
            "Server 停机后监听端口应已释放"
        );
    }
}

impl Drop for InProcessServer {
    fn drop(&mut self) {
        // 断言失败提前返回时的兜底清理，避免遗留后台线程。
        self.stop.store(true, Ordering::Relaxed);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

async fn wait_connectable(endpoint: &str) -> AsyncClient {
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        match connect_checked(
            endpoint,
            Duration::from_secs(2),
            &SecuritySettings::default(),
        )
        .await
        {
            Ok(client) => return client,
            Err(_) if Instant::now() < deadline => {
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
            Err(error) => panic!("Server 在 15s 内未变为可连接: {error:#}"),
        }
    }
}

/// 4.5 存储一致性：OPC UA 写入后直接检查 PointStore 的值、质量与 revision。
#[tokio::test]
async fn opcua_write_updates_point_store_value_and_revision() {
    let store = PointStore::new(64);
    let points: PointsConfig = toml::from_str(POINTS_TOML).expect("测试点位配置解析失败");
    apply_points_store(&store, &points).expect("初始化 PointStore 失败");

    // 初始值注册后 revision 从 0 开始。
    let initial = store.get("Temperature").expect("Temperature 未注册");
    assert_eq!(initial.value, PointValue::Double(25.0));
    assert_eq!(initial.revision, 0);

    let server = start_server(&store);
    let client = wait_connectable(&server.endpoint()).await;
    let ns = resolve_namespace(&client, NAMESPACE_URI)
        .await
        .expect("解析命名空间失败");
    let temperature = ua::NodeId::string(ns, "Temperature");

    // OPC UA 读回的就是 PointStore 中的值。
    assert_eq!(
        read_typed_value(&client, &temperature)
            .await
            .expect("首次读取失败"),
        "25.000"
    );

    // 第一次外部写入：协议读回与内部存储同时变为 35.0，revision 0 → 1。
    write_typed_value(&client, &temperature, "35")
        .await
        .expect("写入 35 失败");
    assert_eq!(
        read_typed_value(&client, &temperature)
            .await
            .expect("写入后读取失败"),
        "35.000"
    );
    let after_first = store
        .get("Temperature")
        .expect("PointStore 缺少 Temperature");
    assert_eq!(after_first.value, PointValue::Double(35.0));
    assert_eq!(after_first.revision, 1);
    assert_eq!(after_first.quality, PointQuality::Good);

    // 第二次写入 revision 继续递增。
    write_typed_value(&client, &temperature, "42.5")
        .await
        .expect("写入 42.5 失败");
    let after_second = store
        .get("Temperature")
        .expect("PointStore 缺少 Temperature");
    assert_eq!(after_second.value, PointValue::Double(42.5));
    assert_eq!(after_second.revision, 2);

    // 超限写入被拒：OPC UA 返回错误，存储值与 revision 保持不变。
    assert!(
        write_typed_value(&client, &temperature, "200")
            .await
            .is_err(),
        "超出 limits 的写入应被拒绝"
    );
    let after_reject = store
        .get("Temperature")
        .expect("PointStore 缺少 Temperature");
    assert_eq!(after_reject.value, PointValue::Double(42.5));
    assert_eq!(after_reject.revision, 2);

    let _ = tokio::time::timeout(Duration::from_secs(5), client.disconnect()).await;
    server.shutdown();
}

/// 4.7 存储侧：只读点位与混合批次的被拒写入不改变 PointStore，成功项逐项生效。
#[tokio::test]
async fn rejected_writes_leave_point_store_untouched() {
    let store = PointStore::new(64);
    let points: PointsConfig = toml::from_str(POINTS_TOML).expect("测试点位配置解析失败");
    apply_points_store(&store, &points).expect("初始化 PointStore 失败");

    let server = start_server(&store);
    let client = wait_connectable(&server.endpoint()).await;
    let ns = resolve_namespace(&client, NAMESPACE_URI)
        .await
        .expect("解析命名空间失败");
    let temperature = ua::NodeId::string(ns, "Temperature");
    let pressure = ua::NodeId::string(ns, "Pressure");

    // 只读点位单写：节点状态非 Good，存储不变、revision 保持 0。
    let results = write_values(
        &client,
        &[(
            pressure.clone(),
            ua::DataValue::new(ua::Variant::scalar(ua::Double::new(2.0))),
        )],
    )
    .await
    .expect("批量写请求失败");
    assert!(!results[0].status.is_good(), "只读点位写入应被拒绝");
    let pressure_state = store.get("Pressure").expect("PointStore 缺少 Pressure");
    assert_eq!(pressure_state.value, PointValue::Double(1.2));
    assert_eq!(pressure_state.revision, 0);

    // 同一批次可写成功、只读被拒，两项结果互不影响。
    let results = write_values(
        &client,
        &[
            (
                temperature.clone(),
                ua::DataValue::new(ua::Variant::scalar(ua::Double::new(30.0))),
            ),
            (
                pressure.clone(),
                ua::DataValue::new(ua::Variant::scalar(ua::Double::new(2.0))),
            ),
        ],
    )
    .await
    .expect("批量写请求失败");
    assert!(results[0].status.is_good(), "Temperature 写入应成功");
    assert!(!results[1].status.is_good(), "Pressure 只读应被拒绝");

    let temperature_state = store
        .get("Temperature")
        .expect("PointStore 缺少 Temperature");
    assert_eq!(temperature_state.value, PointValue::Double(30.0));
    assert_eq!(temperature_state.revision, 1);
    let pressure_state = store.get("Pressure").expect("PointStore 缺少 Pressure");
    assert_eq!(pressure_state.value, PointValue::Double(1.2));
    assert_eq!(pressure_state.revision, 0);

    // PointStore 快照与 OPC UA 读回逐个一致。
    let snapshot = store.snapshot().expect("PointStore 快照失败");
    assert_eq!(snapshot.len(), 2);
    for state in &snapshot {
        let node = ua::NodeId::string(ns, &state.id);
        let opcua_value = read_typed_value(&client, &node)
            .await
            .expect("快照点位 OPC UA 读取失败");
        let PointValue::Double(number) = &state.value else {
            panic!("点位 {} 不是 Double", state.id);
        };
        assert_eq!(
            opcua_value,
            format!("{number:.3}"),
            "点位 {} 的 OPC UA 值与 PointStore 不一致",
            state.id
        );
    }

    let _ = tokio::time::timeout(Duration::from_secs(5), client.disconnect()).await;
    server.shutdown();
}
