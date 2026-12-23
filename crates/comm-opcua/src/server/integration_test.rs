//! 进程内真实 Server 集成测试：同进程启动 open62541 Server（真实 TCP 端点），
//! 测试自身持有 PointStore 句柄，可直接验证 OPC UA 写入是否落到内部存储与 revision。
//!
//! 子进程方式的测试（apps/opcua-server/tests）无法接触 Server 内部 PointStore，
//! 因此任务 4.5/4.7 的存储一致性部分放在这里。全程走真实 OPC UA 协议与
//! open62541 客户端，不使用 Mock，也不新增任何对外 API。

use crate::client::{
    ClientHandle, EnumValue, NamespaceScope, PointMetadata, browse_objects, browse_objects_scoped,
    connect_checked, prepare_struct_field_write, read_data_type, read_point_metadata,
    read_struct_field, read_typed_value, resolve_namespace, resolve_namespaces, write_prepared,
    write_typed_value, write_values,
};
use crate::data_source::WriteStats;
use crate::security::SecuritySettings;
use crate::server::address_space::{ServerRuntime, configure_server};
use crate::server::history::{DEFAULT_HISTORY_CAPACITY, HistoryStore};
use crate::server::node_registry::apply_points_store;
use comm_config::OpcuaConfig;
use comm_core::{PointQuality, PointStore, PointValue, WriteBackQueue};
use comm_points::PointsConfig;
use open62541::ua;
use open62541_sys::{
    UA_NS0ID_AGGREGATES, UA_NS0ID_ANALOGITEMTYPE, UA_NS0ID_BASEDATAVARIABLETYPE,
    UA_NS0ID_BASEEVENTTYPE, UA_NS0ID_BASEOBJECTTYPE, UA_NS0ID_DOUBLE, UA_NS0ID_EUINFORMATION,
    UA_NS0ID_FOLDERTYPE, UA_NS0ID_HASPROPERTY, UA_NS0ID_HASSUBTYPE, UA_NS0ID_HASTYPEDEFINITION,
    UA_NS0ID_INT32, UA_NS0ID_SERVER_SERVERCAPABILITIES_MAXMONITOREDITEMSQUEUESIZE,
};
use std::{
    collections::HashSet,
    net::TcpListener,
    sync::{
        Arc, Mutex, OnceLock,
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

# 带 Description 的对象：该属性用 HasProperty 承载，不能被当成业务点位。
[[objects]]
id = "Line"
browse_name = "Line"
display_name = "Line 1"
description = "产线对象描述"

[[points]]
id = "Temperature"
parent = "Process"
browse_name = "Temperature"
display_name = "Temperature"
description = "转炉出口温度"
point_kind = "telemetry"
io_type = "ai"
engineering_unit = "°C"
engineering_unit_id = 4408652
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

[[points]]
id = "Trend"
parent = "Process"
browse_name = "Trend"
display_name = "Trend"
data_type = "double_array"
initial_value = [1.0, 2.5, 3.0]
access = "read_only"

[[points]]
id = "Setpoints"
parent = "Process"
browse_name = "Setpoints"
display_name = "Setpoints"
data_type = "int32_array"
initial_value = [1, 2]
access = "read_write"
"#;

fn free_port() -> u16 {
    // 本进程内不复用端口：open62541 带 SO_REUSEPORT，同端口两个 Server 会同时监听
    // 并把客户端随机分流，并行测试会变得时好时坏。
    static ALLOCATED: OnceLock<Mutex<HashSet<u16>>> = OnceLock::new();
    let mut allocated = ALLOCATED
        .get_or_init(|| Mutex::new(HashSet::new()))
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    for _ in 0..128 {
        let listener = TcpListener::bind("127.0.0.1:0").expect("分配临时端口失败");
        let port = listener.local_addr().expect("读取临时端口失败").port();
        drop(listener);
        if allocated.insert(port) {
            return port;
        }
    }
    panic!("无法分配进程内唯一的临时端口");
}

/// 进程内 Server 守卫：持有取消标志与 runner 线程，drop 时兜底停机回收。
struct InProcessServer {
    /// 供测试直接触发事件等内部操作（`Server` 句柄是线程安全的共享引用）。
    server: open62541::Server,
    stop: Arc<AtomicBool>,
    handle: Option<thread::JoinHandle<open62541::Result<()>>>,
    port: u16,
}

fn start_server(store: &PointStore) -> InProcessServer {
    start_server_with(store, POINTS_TOML)
}

fn start_server_with(store: &PointStore, points_toml: &str) -> InProcessServer {
    start_server_inner(store, points_toml, None)
}

/// 带回写队列的进程内 Server：用来验证「UA 写入被接受后是否下发给设备侧」。
fn start_server_with_write_back(
    store: &PointStore,
    points_toml: &str,
    write_back: &WriteBackQueue,
) -> InProcessServer {
    start_server_inner(store, points_toml, Some(write_back))
}

fn start_server_inner(
    store: &PointStore,
    points_toml: &str,
    write_back: Option<&WriteBackQueue>,
) -> InProcessServer {
    start_server_with_namespaces(store, points_toml, vec![NAMESPACE_URI.into()], write_back)
}

fn start_server_with_namespaces(
    store: &PointStore,
    points_toml: &str,
    namespace_uris: Vec<String>,
    write_back: Option<&WriteBackQueue>,
) -> InProcessServer {
    start_server_on_port(free_port(), store, points_toml, namespace_uris, write_back)
}

fn test_opcua_config(endpoint: String, namespace_uris: Vec<String>) -> OpcuaConfig {
    OpcuaConfig {
        endpoint,
        application_uri: "urn:dtsp:opcua:server".into(),
        namespace_uris,
        namespace_aliases: Default::default(),
        security_policy: "None".into(),
        security_mode: "None".into(),
        subscription: None,
        reliability: None,
        security: None,
        discovery: None,
        events: None,
        lds_server: None,
        mapping_cache_path: None,
    }
}

fn start_server_on_port(
    port: u16,
    store: &PointStore,
    points_toml: &str,
    namespace_uris: Vec<String>,
    write_back: Option<&WriteBackQueue>,
) -> InProcessServer {
    let points: PointsConfig = toml::from_str(points_toml).expect("测试点位配置解析失败");
    let opcua = test_opcua_config(format!("opc.tcp://127.0.0.1:{port}"), namespace_uris);
    let write_stats = Arc::new(WriteStats::default());
    let history = Arc::new(std::sync::RwLock::new(Arc::new(HistoryStore::new(
        DEFAULT_HISTORY_CAPACITY,
    ))));
    let runtime = configure_server(
        "test",
        &opcua,
        &points,
        store,
        &write_stats,
        &history,
        write_back,
    )
    .expect("创建 Server 失败");

    let ServerRuntime { server, runner, .. } = runtime;
    let server_handle = server.clone();
    let stop = Arc::new(AtomicBool::new(false));
    let runner_stop = Arc::clone(&stop);
    let handle =
        thread::spawn(move || runner.run_until_cancelled(|| runner_stop.load(Ordering::Relaxed)));

    InProcessServer {
        server: server_handle,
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

async fn wait_connectable(endpoint: &str) -> ClientHandle {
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

    // Read 回调必须带采集侧 SourceTimestamp（此前只写 value + status）。
    let data_value = client
        .read_value(&temperature)
        .await
        .expect("读取 DataValue 失败");
    let source_timestamp = data_value.source_timestamp().expect("缺少 SourceTimestamp");
    let expected = i128::try_from(
        after_first
            .timestamp
            .duration_since(std::time::UNIX_EPOCH)
            .expect("时间早于 epoch")
            .as_nanos(),
    )
    .expect("纳秒超出 i128");
    let delta = (source_timestamp.as_unix_timestamp_nanos() - expected).abs();
    assert!(
        delta < 1_000_000,
        "SourceTimestamp 与存储时间偏差过大: {delta}ns"
    );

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

fn nested_points_toml() -> String {
    let mut toml = String::new();
    for level in 0..8 {
        toml.push_str("[[objects]]\n");
        toml.push_str(&format!("id = \"Level{level}\"\n"));
        if level > 0 {
            toml.push_str(&format!("parent = \"Level{}\"\n", level - 1));
        }
        toml.push_str(&format!(
            "browse_name = \"Level{level}\"\ndisplay_name = \"Level {level}\"\n\n"
        ));
    }
    toml.push_str(
        "[[points]]\nid = \"Deep\"\nparent = \"Level7\"\nbrowse_name = \"Deep\"\n\
         display_name = \"Deep\"\ndata_type = \"double\"\ninitial_value = 1.0\n\
         access = \"read_only\"\n",
    );
    toml
}

/// P0-3：发现与 TUI 共用 `MAX_BROWSE_DEPTH`，旧 TUI 的 5 层上限会漏掉深层点位。
#[tokio::test]
async fn browse_discovers_point_nested_below_old_tui_limit() {
    let store = PointStore::new(64);
    let points_toml = nested_points_toml();
    let points: PointsConfig = toml::from_str(&points_toml).expect("测试点位配置解析失败");
    apply_points_store(&store, &points).expect("初始化 PointStore 失败");

    let server = start_server_with(&store, &points_toml);
    let client = wait_connectable(&server.endpoint()).await;
    let ns = resolve_namespace(&client, NAMESPACE_URI)
        .await
        .expect("解析命名空间失败");

    let discovered = browse_objects(&client, ns).await.expect("浏览失败");
    let expected = "Level0.Level1.Level2.Level3.Level4.Level5.Level6.Level7.Deep";
    assert!(
        discovered.contains_key(expected),
        "未发现深层点位，已发现: {:?}",
        discovered.keys()
    );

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

    // PointStore 快照（数组点位也在内）与 OPC UA 读回逐个一致。
    let snapshot = store.snapshot().expect("PointStore 快照失败");
    assert_eq!(snapshot.len(), 4);
    for state in &snapshot {
        let node = ua::NodeId::string(ns, &state.id);
        let opcua_value = read_typed_value(&client, &node)
            .await
            .expect("快照点位 OPC UA 读取失败");

        let expected = match &state.value {
            PointValue::Double(number) => format!("{number:.3}"),
            PointValue::DoubleArray(numbers) => format!(
                "[{}]",
                numbers
                    .iter()
                    .map(|number| format!("{number:.3}"))
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
            PointValue::Int32Array(numbers) => format!(
                "[{}]",
                numbers
                    .iter()
                    .map(i32::to_string)
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
            other => panic!("点位 {} 出现未覆盖类型: {other:?}", state.id),
        };

        assert_eq!(
            opcua_value, expected,
            "点位 {} 的 OPC UA 值与 PointStore 不一致",
            state.id
        );
    }

    let _ = tokio::time::timeout(Duration::from_secs(5), client.disconnect()).await;
    server.shutdown();
}

/// 数组点位：ValueRank = 1，DataType 仍是 Double/Int32，读回带方括号，
/// 写入按逗号分隔文本解析（`[1, 2]` 与 `1, 2` 等价）。
#[tokio::test]
async fn array_points_round_trip_through_protocol() {
    let store = PointStore::new(64);
    let points: PointsConfig = toml::from_str(POINTS_TOML).expect("测试点位配置解析失败");
    apply_points_store(&store, &points).expect("初始化 PointStore 失败");

    assert_eq!(
        store.get("Trend").expect("Trend 未注册").value,
        PointValue::DoubleArray(vec![1.0, 2.5, 3.0])
    );

    let server = start_server(&store);
    let client = wait_connectable(&server.endpoint()).await;
    let ns = resolve_namespace(&client, NAMESPACE_URI)
        .await
        .expect("解析命名空间失败");

    let trend = ua::NodeId::string(ns, "Trend");
    assert_eq!(
        read_typed_value(&client, &trend)
            .await
            .expect("数组读取失败"),
        "[1.000, 2.500, 3.000]"
    );

    let setpoints = ua::NodeId::string(ns, "Setpoints");
    write_typed_value(&client, &setpoints, "[7, 8, 9]")
        .await
        .expect("数组写入失败");
    assert_eq!(
        store.get("Setpoints").expect("Setpoints 未注册").value,
        PointValue::Int32Array(vec![7, 8, 9])
    );
    assert_eq!(
        read_typed_value(&client, &setpoints)
            .await
            .expect("数组写入后读取失败"),
        "[7, 8, 9]"
    );

    // 只读数组同样受 access_level 保护。
    assert!(
        write_typed_value(&client, &trend, "[1, 2]").await.is_err(),
        "只读数组写入应被拒绝"
    );
    assert_eq!(
        store.get("Trend").expect("Trend 未注册").value,
        PointValue::DoubleArray(vec![1.0, 2.5, 3.0])
    );

    let _ = tokio::time::timeout(Duration::from_secs(5), client.disconnect()).await;
    server.shutdown();
}

/// 局域网探测发现：对 /32 单地址 + 指定端口扫描，应发现进程内 Server 并拿到端点清单。
#[tokio::test]
async fn lan_scan_discovers_in_process_server() {
    use crate::client::scan::scan_lan;
    use comm_config::DiscoveryScanConfig;

    let store = PointStore::new(64);
    let points: PointsConfig = toml::from_str(POINTS_TOML).expect("测试点位配置解析失败");
    apply_points_store(&store, &points).expect("初始化 PointStore 失败");

    let server = start_server(&store);
    // 等 Server 真正可连，扫描阶段才能拿到 TCP 连接。
    let client = wait_connectable(&server.endpoint()).await;

    let port = server
        .endpoint()
        .rsplit(':')
        .next()
        .unwrap()
        .parse::<u16>()
        .unwrap();
    let config = DiscoveryScanConfig {
        enabled: true,
        cidr: Some("127.0.0.1/32".into()),
        ports: Some(vec![port]),
        concurrency: Some(4),
        timeout_ms: Some(500),
    };

    let report = scan_lan(&config).await.expect("扫描失败");
    assert_eq!(report.cidr, "127.0.0.1/32");
    assert_eq!(report.hosts_scanned, 1);
    assert_eq!(
        report.servers.len(),
        1,
        "应发现进程内 Server: {}",
        report.summary()
    );

    let discovered = &report.servers[0];
    assert_eq!(discovered.endpoint, format!("opc.tcp://127.0.0.1:{port}"));
    assert!(
        !discovered.endpoints.is_empty(),
        "GetEndpoints 应返回至少一个端点: {}",
        discovered.summary()
    );
    assert!(
        discovered
            .endpoints
            .iter()
            .any(|endpoint| endpoint.policy_name() == "none"),
        "默认配置应公布 None 策略端点"
    );

    let _ = tokio::time::timeout(Duration::from_secs(5), client.disconnect()).await;
    server.shutdown();
}

const ENUM_POINTS_TOML: &str = r#"[[objects]]
id = "Process"
browse_name = "Process"
display_name = "Process"

[[enums]]
id = "ProcessMode"
display_name = "过程模式"
variants = [
  { name = "Idle", value = 0 },
  { name = "Running", value = 1 },
  { name = "Fault", value = 2, display_name = "故障" },
]

[[points]]
id = "Mode"
parent = "Process"
browse_name = "Mode"
display_name = "模式"
data_type = "enum"
enum_type = "ProcessMode"
initial_value = "Running"
access = "read_write"
"#;

/// 枚举点位：自定义 Enumeration DataType + EnumStrings，值仍是 Int32。
#[tokio::test]
async fn enum_point_exposes_custom_data_type_and_strings() {
    let store = PointStore::new(64);
    let points: PointsConfig = toml::from_str(ENUM_POINTS_TOML).expect("测试枚举配置解析失败");
    apply_points_store(&store, &points).expect("初始化 PointStore 失败");
    assert_eq!(
        store.get("Mode").expect("枚举点位应注册").value,
        PointValue::Int32(1)
    );

    let server = start_server_with(&store, ENUM_POINTS_TOML);
    let client = wait_connectable(&server.endpoint()).await;
    let ns = resolve_namespace(&client, NAMESPACE_URI)
        .await
        .expect("解析命名空间失败");

    let mode = ua::NodeId::string(ns, "Mode");
    let data_type = read_data_type(&client, &mode)
        .await
        .expect("读取枚举点位 DataType 失败");
    assert_eq!(data_type, ua::NodeId::string(ns, "ProcessMode"));

    // DataType 节点本身：非抽象、DisplayName 取配置。
    let enum_node = ua::NodeId::string(ns, "ProcessMode");
    let is_abstract = client
        .read_attribute(&enum_node, ua::AttributeId::ISABSTRACT_T)
        .await
        .expect("读取 ISABSTRACT 失败");
    assert_eq!(
        is_abstract
            .value()
            .and_then(|variant| variant.to_scalar::<ua::Boolean>())
            .map(|value| value.value()),
        Some(false)
    );
    let display = client
        .read_attribute(&enum_node, ua::AttributeId::DISPLAYNAME_T)
        .await
        .expect("读取枚举 DisplayName 失败");
    let display = display
        .value()
        .and_then(|variant| variant.to_scalar::<ua::LocalizedText>())
        .expect("DisplayName 应为 LocalizedText");
    assert_eq!(display.text().as_str(), Some("过程模式"));

    // EnumStrings：按值排序的 LocalizedText[]，变体 display_name 优先。
    let strings_node = ua::NodeId::string(ns, "ProcessMode.EnumStrings");
    let strings_value = client
        .read_value(&strings_node)
        .await
        .expect("读取 EnumStrings 失败");
    let strings = strings_value
        .value()
        .and_then(|variant| variant.to_array::<ua::LocalizedText>())
        .expect("EnumStrings 应为 LocalizedText[]");
    let labels: Vec<String> = strings
        .iter()
        .map(|text| text.text().as_str().unwrap_or_default().to_owned())
        .collect();
    assert_eq!(labels, vec!["Idle", "Running", "故障"]);

    // 线上值仍是 Int32：读回初始值 1，写入 2 后 PointStore 同步。
    let read = client.read_value(&mode).await.expect("读取枚举点位失败");
    assert_eq!(
        read.value()
            .and_then(|variant| variant.to_scalar::<ua::Int32>())
            .map(|value| value.value()),
        Some(1)
    );
    client
        .write_value(
            &mode,
            &ua::DataValue::new(ua::Variant::scalar(ua::Int32::new(2))),
        )
        .await
        .expect("写入枚举点位失败");
    assert_eq!(
        store.get("Mode").expect("枚举点位应仍在").value,
        PointValue::Int32(2)
    );

    // 客户端元数据解析枚举标签；带类型写入接受标签或整数。
    let metadata = read_point_metadata(&client, &mode)
        .await
        .expect("读取枚举元数据失败");
    assert_eq!(
        metadata.enum_values,
        Some(vec![
            EnumValue {
                value: 0,
                label: "Idle".to_owned()
            },
            EnumValue {
                value: 1,
                label: "Running".to_owned()
            },
            EnumValue {
                value: 2,
                label: "故障".to_owned()
            },
        ])
    );
    assert_eq!(metadata.format_value("2"), "故障 (2)");

    write_typed_value(&client, &mode, "Running")
        .await
        .expect("按枚举标签写入失败");
    assert_eq!(
        store.get("Mode").expect("枚举点位应仍在").value,
        PointValue::Int32(1)
    );
    write_typed_value(&client, &mode, "2")
        .await
        .expect("按枚举整数值写入失败");
    assert_eq!(
        store.get("Mode").expect("枚举点位应仍在").value,
        PointValue::Int32(2)
    );

    let _ = tokio::time::timeout(Duration::from_secs(5), client.disconnect()).await;
    server.shutdown();
}

const SPARSE_ENUM_POINTS_TOML: &str = r#"[[objects]]
id = "Process"
browse_name = "Process"
display_name = "Process"

[[enums]]
id = "AlarmLevel"
display_name = "报警等级"
variants = [
  { name = "Normal", value = 0 },
  { name = "Warning", value = 10, display_name = "警告" },
  { name = "Critical", value = 20 },
]

[[points]]
id = "Level"
parent = "Process"
browse_name = "Level"
display_name = "报警等级"
data_type = "enum"
enum_type = "AlarmLevel"
initial_value = "Warning"
access = "read_write"
"#;

/// 稀疏枚举：写 EnumValues 而不是 EnumStrings，整数与标签写入都按定义值。
#[tokio::test]
async fn sparse_enum_uses_enum_values_property() {
    let store = PointStore::new(64);
    let points: PointsConfig =
        toml::from_str(SPARSE_ENUM_POINTS_TOML).expect("稀疏枚举配置解析失败");
    apply_points_store(&store, &points).expect("初始化 PointStore 失败");
    assert_eq!(
        store.get("Level").expect("枚举点位应注册").value,
        PointValue::Int32(10)
    );

    let server = start_server_with(&store, SPARSE_ENUM_POINTS_TOML);
    let client = wait_connectable(&server.endpoint()).await;
    let ns = resolve_namespace(&client, NAMESPACE_URI)
        .await
        .expect("解析命名空间失败");

    let node = ua::NodeId::string(ns, "Level");
    let enum_node = ua::NodeId::string(ns, "AlarmLevel");
    assert_eq!(
        read_data_type(&client, &node)
            .await
            .expect("读取枚举点位 DataType 失败"),
        enum_node
    );

    // 稀疏取值只写 EnumValues（EnumValueType[]），不写按下标解释的 EnumStrings。
    let values_node = ua::NodeId::string(ns, "AlarmLevel.EnumValues");
    let values_value = client
        .read_value(&values_node)
        .await
        .expect("读取 EnumValues 失败");
    let entries = values_value
        .value()
        .and_then(|variant| variant.to_array::<ua::EnumValueType>())
        .expect("EnumValues 应为 EnumValueType[]");
    let pairs: Vec<(i64, String)> = entries
        .iter()
        .map(|entry| {
            (
                entry.value(),
                entry
                    .display_name()
                    .text()
                    .as_str()
                    .unwrap_or_default()
                    .to_owned(),
            )
        })
        .collect();
    assert_eq!(
        pairs,
        vec![
            (0, "Normal".to_owned()),
            (10, "警告".to_owned()),
            (20, "Critical".to_owned())
        ]
    );
    let (properties, _) = client
        .browse(
            &ua::BrowseDescription::default()
                .with_node_id(&enum_node)
                .with_reference_type_id(&ua::NodeId::ns0(UA_NS0ID_HASPROPERTY))
                .with_include_subtypes(true),
        )
        .await
        .expect("浏览枚举属性失败");
    let property_names: Vec<String> = properties
        .iter()
        .map(|reference| reference.browse_name().name().to_string())
        .collect();
    assert!(
        property_names.contains(&"EnumValues".to_owned()),
        "应暴露 EnumValues: {property_names:?}"
    );
    assert!(
        !property_names.contains(&"EnumStrings".to_owned()),
        "稀疏枚举不应暴露 EnumStrings: {property_names:?}"
    );

    let metadata = read_point_metadata(&client, &node)
        .await
        .expect("读取枚举元数据失败");
    assert_eq!(
        metadata.enum_values,
        Some(vec![
            EnumValue {
                value: 0,
                label: "Normal".to_owned()
            },
            EnumValue {
                value: 10,
                label: "警告".to_owned()
            },
            EnumValue {
                value: 20,
                label: "Critical".to_owned()
            },
        ])
    );
    assert_eq!(metadata.format_value("10"), "警告 (10)");

    write_typed_value(&client, &node, "Critical")
        .await
        .expect("按标签写入稀疏枚举失败");
    assert_eq!(
        store.get("Level").expect("枚举点位应仍在").value,
        PointValue::Int32(20)
    );
    write_typed_value(&client, &node, "0")
        .await
        .expect("按定义整数写入稀疏枚举失败");
    assert_eq!(
        store.get("Level").expect("枚举点位应仍在").value,
        PointValue::Int32(0)
    );
    assert!(
        write_typed_value(&client, &node, "5").await.is_err(),
        "未定义的枚举值应被客户端拒绝"
    );

    let _ = tokio::time::timeout(Duration::from_secs(5), client.disconnect()).await;
    server.shutdown();
}

/// 元数据：Description / PointKind / IoType / EngineeringUnits 作为 HasProperty 子节点可读，
/// 且不会污染点位发现；ns 索引来自运行期解析的命名空间。
#[tokio::test]
async fn point_metadata_properties_are_readable() {
    let store = PointStore::new(64);
    let points: PointsConfig = toml::from_str(POINTS_TOML).expect("测试点位配置解析失败");
    apply_points_store(&store, &points).expect("初始化 PointStore 失败");

    let server = start_server(&store);
    let client = wait_connectable(&server.endpoint()).await;
    let ns = resolve_namespace(&client, NAMESPACE_URI)
        .await
        .expect("解析命名空间失败");

    let temperature = ua::NodeId::string(ns, "Temperature");
    let metadata = read_point_metadata(&client, &temperature)
        .await
        .expect("读取元数据失败");
    assert_eq!(metadata.description.as_deref(), Some("转炉出口温度"));
    assert_eq!(metadata.point_kind.as_deref(), Some("Telemetry"));
    assert_eq!(metadata.io_type.as_deref(), Some("AI"));
    assert_eq!(metadata.engineering_unit.as_deref(), Some("°C"));
    assert_eq!(metadata.engineering_unit_id, Some(4408652));
    assert_eq!(metadata.namespace_index, ns);

    // IoType 是独立字符串 Property；未配置 io_type 的点位不创建该属性。
    let io_type_node = ua::NodeId::string(ns, "Temperature.__meta.IoType");
    let io_type_value = read_typed_value(&client, &io_type_node)
        .await
        .expect("读取 IoType 属性失败");
    assert_eq!(io_type_value, "AI");
    let pressure = ua::NodeId::string(ns, "Pressure");
    let pressure_metadata = read_point_metadata(&client, &pressure)
        .await
        .expect("读取 Pressure 元数据失败");
    assert_eq!(pressure_metadata.io_type, None);
    let pressure_io_type = ua::NodeId::string(ns, "Pressure.__meta.IoType");
    assert!(
        read_typed_value(&client, &pressure_io_type).await.is_err(),
        "未配置 io_type 的点位不应注册 IoType 属性"
    );

    // EngineeringUnits 必须是标准 EUInformation 结构（DataType 887），不是纯字符串。
    let units_node = ua::NodeId::string(ns, "Temperature.__meta.EngineeringUnits");
    let units_type = read_data_type(&client, &units_node)
        .await
        .expect("读取 EngineeringUnits 的 DataType 失败");
    assert_eq!(units_type, ua::NodeId::ns0(UA_NS0ID_EUINFORMATION));
    let units_value = client
        .read_value(&units_node)
        .await
        .expect("读取 EngineeringUnits 失败");
    let variant = units_value.value().expect("EngineeringUnits 应有值");
    let info = variant
        .to_scalar::<ua::EUInformation>()
        .expect("EngineeringUnits 应为 EUInformation 标量");
    assert_eq!(info.display_name().text().as_str(), Some("°C"));
    assert_eq!(info.description().text().as_str(), Some("°C"));
    assert_eq!(info.unit_id().value(), 4408652);
    assert_eq!(
        info.namespace_uri().as_str(),
        Some("http://www.opcfoundation.org/UA/units/un/cefact")
    );

    // 没有元数据属性的对象：全部为空，但 ns 索引依然可读。
    let process = ua::NodeId::string(ns, "Process");
    let object_metadata = read_point_metadata(&client, &process)
        .await
        .expect("读取对象元数据失败");
    assert_eq!(
        object_metadata,
        PointMetadata {
            namespace_index: ns,
            ..PointMetadata::default()
        }
    );

    // 属性子节点不进入点位发现（否则订阅会去订阅字符串属性）。
    let discovered = browse_objects(&client, ns).await.expect("浏览点位失败");
    assert!(
        !discovered.keys().any(|name| name.contains("__meta")),
        "__meta 属性不应出现在点位列表: {:?}",
        discovered.keys().collect::<Vec<_>>()
    );
    // 对象上的 Description 是 HasProperty 子节点，同样不能被当成业务点位。
    assert!(
        !discovered.contains_key("Line.Description"),
        "Description 属性不应出现在点位列表: {:?}",
        discovered.keys().collect::<Vec<_>>()
    );

    let _ = tokio::time::timeout(Duration::from_secs(5), client.disconnect()).await;
    server.shutdown();
}

/// 模拟量点位应按 AnalogItemType 建模，并把 limits 暴露成标准 EURange（Range 结构）。
/// 未配置 limits 的点位保持 BaseDataVariableType，避免客户端误判量程。
#[tokio::test]
async fn analog_points_expose_analog_item_type_and_eurange() {
    let store = PointStore::new(64);
    let points: PointsConfig = toml::from_str(POINTS_TOML).expect("测试点位配置解析失败");
    apply_points_store(&store, &points).expect("初始化 PointStore 失败");

    let server = start_server(&store);
    let client = wait_connectable(&server.endpoint()).await;
    let ns = resolve_namespace(&client, NAMESPACE_URI)
        .await
        .expect("解析命名空间失败");

    let type_definition = async |node_id: &ua::NodeId| {
        let browse = ua::BrowseDescription::default()
            .with_node_id(node_id)
            .with_reference_type_id(&ua::NodeId::ns0(UA_NS0ID_HASTYPEDEFINITION));
        let (references, _) = client.browse(&browse).await.expect("浏览类型定义失败");
        references
            .first()
            .expect("节点必须有类型定义")
            .node_id()
            .node_id()
            .clone()
    };

    // 有 limits 的 Double：AnalogItemType + EURange。
    let temperature = ua::NodeId::string(ns, "Temperature");
    assert_eq!(
        type_definition(&temperature).await,
        ua::NodeId::ns0(UA_NS0ID_ANALOGITEMTYPE)
    );

    let eurange = ua::NodeId::string(ns, "Temperature.__meta.EURange");
    let value = client
        .read_value(&eurange)
        .await
        .expect("读取 EURange 失败");
    let variant = value.value().expect("EURange 没有值");
    let range = if let Some(range) = variant.to_scalar::<ua::Range>() {
        (range.low(), range.high())
    } else {
        // 部分路径按 ExtensionObject 返回，需要解出内层 Range。
        let extension = variant
            .to_scalar::<ua::ExtensionObject>()
            .expect("EURange 应为 Range 或 ExtensionObject");
        let range = extension
            .decoded_content::<ua::Range>()
            .expect("EURange 应解码为 Range 结构");
        (range.low(), range.high())
    };
    assert_eq!(range, (0.0, 100.0));

    // 无 limits 的 Double：仍是 BaseDataVariableType，也没有 EURange 子节点。
    let pressure = ua::NodeId::string(ns, "Pressure");
    assert_eq!(
        type_definition(&pressure).await,
        ua::NodeId::ns0(UA_NS0ID_BASEDATAVARIABLETYPE)
    );

    let _ = tokio::time::timeout(Duration::from_secs(5), client.disconnect()).await;
    server.shutdown();
}

/// 对象的类型定义可由配置指定；不写时仍是 BaseObjectType。
#[tokio::test]
async fn object_type_definition_is_configurable() {
    const TOML: &str = r#"[[objects]]
id = "Folder"
browse_name = "Folder"
display_name = "Folder"
type_definition = "i=61"

[[objects]]
id = "Plain"
browse_name = "Plain"
display_name = "Plain"

[[points]]
id = "Value"
parent = "Folder"
browse_name = "Value"
display_name = "Value"
data_type = "double"
initial_value = 1.0
access = "read_only"
"#;

    let store = PointStore::new(64);
    let points: PointsConfig = toml::from_str(TOML).expect("测试点位配置解析失败");
    apply_points_store(&store, &points).expect("初始化 PointStore 失败");

    let server = start_server_with(&store, TOML);
    let client = wait_connectable(&server.endpoint()).await;
    let ns = resolve_namespace(&client, NAMESPACE_URI)
        .await
        .expect("解析命名空间失败");

    let type_of = async |name: &str| {
        let browse = ua::BrowseDescription::default()
            .with_node_id(&ua::NodeId::string(ns, name))
            .with_reference_type_id(&ua::NodeId::ns0(UA_NS0ID_HASTYPEDEFINITION));
        let (references, _) = client.browse(&browse).await.expect("浏览类型定义失败");
        references
            .first()
            .expect("对象必须有类型定义")
            .node_id()
            .node_id()
            .clone()
    };

    assert_eq!(
        type_of("Folder").await,
        ua::NodeId::ns0(UA_NS0ID_FOLDERTYPE)
    );
    assert_eq!(
        type_of("Plain").await,
        ua::NodeId::ns0(UA_NS0ID_BASEOBJECTTYPE)
    );

    let _ = tokio::time::timeout(Duration::from_secs(5), client.disconnect()).await;
    server.shutdown();
}

/// PointStore 的质量必须反映到 OPC UA 读取结果的状态码上；
/// 否则采集侧标记为 Bad 的点位会被客户端当成可信实时值。
#[tokio::test]
async fn point_quality_is_reported_as_ua_status() {
    let store = PointStore::new(64);
    let points: PointsConfig = toml::from_str(POINTS_TOML).expect("测试点位配置解析失败");
    apply_points_store(&store, &points).expect("初始化 PointStore 失败");

    let server = start_server(&store);
    let client = wait_connectable(&server.endpoint()).await;
    let ns = resolve_namespace(&client, NAMESPACE_URI)
        .await
        .expect("解析命名空间失败");
    let temperature = ua::NodeId::string(ns, "Temperature");

    let good = client
        .read_value(&temperature)
        .await
        .expect("读取初始值失败");
    assert_eq!(good.status(), Some(ua::StatusCode::GOOD));

    store
        .update_with_quality("Temperature", PointValue::Double(25.0), PointQuality::Bad)
        .expect("写入 Bad 质量失败");
    let bad = client
        .read_value(&temperature)
        .await
        .expect("读取 Bad 点失败");
    assert_eq!(bad.status(), Some(ua::StatusCode::BAD));
    assert!(bad.value().is_some(), "Bad 质量仍应返回最后一次的值");

    store
        .update_with_quality(
            "Temperature",
            PointValue::Double(25.0),
            PointQuality::Uncertain,
        )
        .expect("写入 Uncertain 质量失败");
    let uncertain = client
        .read_value(&temperature)
        .await
        .expect("读取 Uncertain 点失败");
    assert_eq!(uncertain.status(), Some(ua::StatusCode::UNCERTAIN));

    let _ = tokio::time::timeout(Duration::from_secs(5), client.disconnect()).await;
    server.shutdown();
}

/// UA 写入 → 回写队列：只有真正落库的写入才下发，被拒的写入不能碰设备。
#[tokio::test]
async fn accepted_write_enqueues_device_write_back() {
    let store = PointStore::new(64);
    let points: PointsConfig = toml::from_str(POINTS_TOML).expect("测试点位配置解析失败");
    apply_points_store(&store, &points).expect("初始化 PointStore 失败");

    let queue = WriteBackQueue::new();
    let server = start_server_with_write_back(&store, POINTS_TOML, &queue);
    let client = wait_connectable(&server.endpoint()).await;
    let ns = resolve_namespace(&client, NAMESPACE_URI)
        .await
        .expect("解析命名空间失败");

    let temperature = ua::NodeId::string(ns, "Temperature");
    write_typed_value(&client, &temperature, "35")
        .await
        .expect("写入 Temperature 失败");

    let requests = queue.drain();
    assert_eq!(requests.len(), 1, "一次接受写入应产生一条回写请求");
    assert_eq!(requests[0].point_id, "Temperature");
    assert_eq!(requests[0].value, PointValue::Double(35.0));

    // 只读点位（Pressure）写入被拒，不能产生回写请求。
    let pressure = ua::NodeId::string(ns, "Pressure");
    assert!(write_typed_value(&client, &pressure, "9.9").await.is_err());
    assert!(queue.drain().is_empty(), "被拒的写入不能下发到设备");

    server.shutdown();
}

/// 传输层抖动不应丢订阅：客户端对象不销毁时，open62541 重连后会用
/// `ActivateSession` 复用原会话，服务端订阅与本地监控项都不重建。
///
/// 用 TCP 中继模拟「链路断 1.5s 后恢复」：断开期间不销毁 server，客户端也不重建；
/// 恢复后继续收到同一订阅的通知（20、30），证明订阅衔接而不是重新订阅后的新值。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn subscription_survives_transport_cut_without_resubscribe() {
    use open62541::SubscriptionBuilder;
    use std::sync::Mutex;
    use tokio::net::{TcpListener, TcpStream};

    /// 双向 TCP 中继；`cut` 掐掉当前连接，监听器保留以便客户端重连。
    struct Relay {
        addr: std::net::SocketAddr,
        tasks: Arc<Mutex<Vec<tokio::task::JoinHandle<()>>>>,
        _accept: tokio::task::JoinHandle<()>,
    }

    impl Relay {
        async fn start(target: std::net::SocketAddr) -> Self {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let tasks: Arc<Mutex<Vec<tokio::task::JoinHandle<()>>>> =
                Arc::new(Mutex::new(Vec::new()));
            let accept_tasks = Arc::clone(&tasks);
            let accept = tokio::spawn(async move {
                loop {
                    let Ok((mut inbound, _)) = listener.accept().await else {
                        break;
                    };
                    let Ok(mut outbound) = TcpStream::connect(target).await else {
                        continue;
                    };
                    let handle = tokio::spawn(async move {
                        let _ = tokio::io::copy_bidirectional(&mut inbound, &mut outbound).await;
                    });
                    accept_tasks.lock().unwrap().push(handle);
                }
            });
            Self {
                addr,
                tasks,
                _accept: accept,
            }
        }

        fn cut(&self) {
            for task in self.tasks.lock().unwrap().drain(..) {
                task.abort();
            }
        }
    }

    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let store = PointStore::new(64);
            let points: PointsConfig = toml::from_str(POINTS_TOML).expect("点位配置解析失败");
            apply_points_store(&store, &points).expect("初始化 PointStore 失败");
            let server = start_server(&store);
            let relay = Relay::start(format!("127.0.0.1:{}", server.port).parse().unwrap()).await;

            let client = wait_connectable(&format!("opc.tcp://{}", relay.addr)).await;
            let ns = resolve_namespace(&client, NAMESPACE_URI).await.unwrap();
            let temperature = ua::NodeId::string(ns, "Temperature");

            let (_, subscription) = SubscriptionBuilder::default()
                .requested_publishing_interval(Some(Duration::from_millis(100)))
                .create(&client)
                .await
                .unwrap();
            let mut item = subscription
                .create_monitored_item(&temperature)
                .await
                .unwrap();
            let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
            let reader = tokio::task::spawn_local(async move {
                while let Some(value) = item.next().await {
                    let _ = tx.send(value.value().map(|value| format!("{value:?}")));
                }
            });

            let writer = wait_connectable(&server.endpoint()).await;
            write_typed_value(&writer, &temperature, "10")
                .await
                .unwrap();
            tokio::time::timeout(Duration::from_secs(5), rx.recv())
                .await
                .expect("首次通知超时")
                .expect("订阅通道关闭");

            relay.cut();
            tokio::time::sleep(Duration::from_millis(1500)).await;

            // 断链期间写入；重连后应当收到这个值，说明会话与订阅被复用。
            write_typed_value(&writer, &temperature, "20")
                .await
                .unwrap();
            let received = tokio::time::timeout(Duration::from_secs(15), async {
                while let Some(value) = rx.recv().await {
                    if value.as_deref().is_some_and(|value| value.contains("20")) {
                        return true;
                    }
                }
                false
            })
            .await;
            assert_eq!(received, Ok(true), "断链恢复后未收到 20");

            write_typed_value(&writer, &temperature, "30")
                .await
                .unwrap();
            let received = tokio::time::timeout(Duration::from_secs(10), async {
                while let Some(value) = rx.recv().await {
                    if value.as_deref().is_some_and(|value| value.contains("30")) {
                        return true;
                    }
                }
                false
            })
            .await;
            assert_eq!(received, Ok(true), "恢复后订阅已不再推送");

            reader.abort();
            drop(subscription);
            client.disconnect().await;
            writer.disconnect().await;
            server.shutdown();
        })
        .await;
}

async fn namespace_array(client: &ClientHandle) -> Vec<String> {
    let value = client
        .read_value(&ua::NodeId::numeric(0, crate::NAMESPACE_ARRAY_NODE_ID))
        .await
        .expect("读取 NamespaceArray 失败");
    value
        .value()
        .expect("NamespaceArray 无值")
        .to_array::<ua::String>()
        .expect("NamespaceArray 非字符串数组")
        .iter()
        .filter_map(|name| name.as_str().map(str::to_owned))
        .collect()
}

/// T1：旧单 `namespace_uri` 配置的 NamespaceArray、节点数量与 NodeId 保持原样。
#[tokio::test]
async fn single_namespace_keeps_legacy_layout() {
    let store = PointStore::new(64);
    let points: PointsConfig = toml::from_str(POINTS_TOML).expect("测试点位配置解析失败");
    apply_points_store(&store, &points).expect("初始化 PointStore 失败");
    let server = start_server(&store);
    let client = wait_connectable(&server.endpoint()).await;

    let uris = namespace_array(&client).await;
    // 与改造前一致：ns0 + application_uri（open62541 注册）+ 业务 namespace_uri。
    assert_eq!(
        uris,
        vec![
            "http://opcfoundation.org/UA/".to_owned(),
            "urn:dtsp:opcua:server".to_owned(),
            NAMESPACE_URI.to_owned()
        ],
        "单 ns 的 NamespaceArray 必须保持原样"
    );

    let ns = resolve_namespace(&client, NAMESPACE_URI).await.unwrap();
    let discovered = browse_objects(&client, ns).await.unwrap();
    assert_eq!(
        discovered.len(),
        4,
        "发现键数量应与改造前一致: {discovered:?}"
    );
    assert!(
        discovered.contains_key("Process.Temperature"),
        "{discovered:?}"
    );
    assert_eq!(
        discovered["Process.Temperature"],
        ua::NodeId::string(ns, "Temperature")
    );
    assert_eq!(
        read_typed_value(&client, &ua::NodeId::string(ns, "Temperature"))
            .await
            .unwrap(),
        "25.000"
    );

    client.disconnect().await;
    server.shutdown();
}

const MULTI_POINTS_TOML: &str = r#"[[objects]]
id = "LabProcess"
namespace = "urn:dtsp:opcua:lab"
browse_name = "Process"
display_name = "Lab Process"

[[objects]]
id = "DemoProcess"
namespace = "urn:dtsp:opcua:demo"
browse_name = "Process"
display_name = "Demo Process"

[[points]]
id = "LabTemperature"
namespace = "urn:dtsp:opcua:lab"
parent = "LabProcess"
browse_name = "Temperature"
display_name = "Lab Temperature"
data_type = "double"
initial_value = 11.0
access = "read_write"

[[points]]
id = "DemoTemperature"
namespace = "urn:dtsp:opcua:demo"
parent = "DemoProcess"
browse_name = "Temperature"
display_name = "Demo Temperature"
data_type = "double"
initial_value = 22.0
access = "read_write"

[[views]]
id = "LabView"
namespace = "urn:dtsp:opcua:lab"
browse_name = "LabView"
display_name = "Lab View"
nodes = ["LabTemperature"]
"#;

/// T2 / T12：双 ns 节点落在各自索引，同名对象不互相覆盖；同 ns View 可浏览。
#[tokio::test]
async fn multi_namespace_nodes_and_view_are_registered_per_namespace() {
    let store = PointStore::new(64);
    let points: PointsConfig = toml::from_str(MULTI_POINTS_TOML).expect("测试点位配置解析失败");
    apply_points_store(&store, &points).expect("初始化 PointStore 失败");
    let uris = vec![
        "urn:dtsp:opcua:lab".to_owned(),
        "urn:dtsp:opcua:demo".to_owned(),
    ];
    let server = start_server_with_namespaces(&store, MULTI_POINTS_TOML, uris.clone(), None);
    let client = wait_connectable(&server.endpoint()).await;

    let array = namespace_array(&client).await;
    assert_eq!(array.len(), 4, "{array:?}");
    assert!(
        array.contains(&uris[0]) && array.contains(&uris[1]),
        "{array:?}"
    );

    let indices = resolve_namespaces(&client, &uris).await.unwrap();
    let scope = NamespaceScope::new(&uris, &indices, &Default::default()).unwrap();
    let discovered = browse_objects_scoped(&client, &scope).await.unwrap();
    assert_eq!(discovered.len(), 2, "{discovered:?}");
    assert!(
        discovered.contains_key("lab#Process.Temperature"),
        "{discovered:?}"
    );
    assert!(
        discovered.contains_key("demo#Process.Temperature"),
        "{discovered:?}"
    );

    let lab = ua::NodeId::string(indices[0], "LabTemperature");
    let demo = ua::NodeId::string(indices[1], "DemoTemperature");
    assert_eq!(read_typed_value(&client, &lab).await.unwrap(), "11.000");
    assert_eq!(read_typed_value(&client, &demo).await.unwrap(), "22.000");

    let view = ua::NodeId::string(indices[0], "LabView");
    let tree = crate::client::browse_tree(&client, view, indices[0], 2)
        .await
        .expect("同 ns View 应可浏览");
    assert!(
        tree.iter().any(|node| node.node_id == lab),
        "View 子节点应引用 LabTemperature: {tree:?}"
    );

    client.disconnect().await;
    server.shutdown();
}

/// T3：点位 namespace 不在端点列表时跳过该点位，服务仍正常启动。
#[tokio::test]
async fn point_from_unexposed_namespace_is_skipped_without_blocking_startup() {
    let toml = r#"[[objects]]
id = "Process"
browse_name = "Process"
display_name = "Process"

[[points]]
id = "Temperature"
parent = "Process"
browse_name = "Temperature"
display_name = "Temperature"
data_type = "double"
initial_value = 25.0
access = "read_only"

[[points]]
id = "Outside"
namespace = "urn:dtsp:opcua:missing"
parent = "Process"
browse_name = "Outside"
display_name = "Outside"
data_type = "double"
initial_value = 1.0
access = "read_only"
"#;
    let store = PointStore::new(64);
    let points: PointsConfig = toml::from_str(toml).expect("测试点位配置解析失败");
    apply_points_store(&store, &points).expect("初始化 PointStore 失败");
    let server = start_server_with(&store, toml);
    let client = wait_connectable(&server.endpoint()).await;

    let ns = resolve_namespace(&client, NAMESPACE_URI).await.unwrap();
    let discovered = browse_objects(&client, ns).await.unwrap();
    assert!(
        discovered.contains_key("Process.Temperature"),
        "{discovered:?}"
    );
    assert!(
        !discovered
            .values()
            .any(|id| id.to_string().contains("Outside")),
        "未暴露的 point 不应注册: {discovered:?}"
    );

    client.disconnect().await;
    server.shutdown();
}

/// 用真实 `configure_server` 触发端点级校验，返回带上下文的错误文本。
fn configure_error(points_toml: &str, namespace_uris: Vec<String>) -> String {
    let points: PointsConfig = toml::from_str(points_toml).expect("测试点位配置解析失败");
    let opcua = test_opcua_config(
        format!("opc.tcp://127.0.0.1:{}", free_port()),
        namespace_uris,
    );
    let store = PointStore::new(16);
    let write_stats = Arc::new(WriteStats::default());
    let history = Arc::new(std::sync::RwLock::new(Arc::new(HistoryStore::new(
        DEFAULT_HISTORY_CAPACITY,
    ))));
    let error = match configure_server(
        "server-a",
        &opcua,
        &points,
        &store,
        &write_stats,
        &history,
        None,
    ) {
        Ok(_) => panic!("跨 ns 配置应在启动阶段失败"),
        Err(error) => error,
    };
    format!("{error:#}")
}

/// T4：点位父对象跨 ns 时，真实启动路径必须失败，并同时带出端点、点位、父对象和两端 URI。
#[test]
fn cross_namespace_point_parent_is_rejected_at_startup() {
    let toml = r#"[[objects]]
id = "LabObject"
namespace = "urn:dtsp:opcua:lab"
browse_name = "LabObject"
display_name = "Lab Object"

[[points]]
id = "DemoTemperature"
namespace = "urn:dtsp:opcua:demo"
parent = "LabObject"
browse_name = "DemoTemperature"
display_name = "Demo Temperature"
data_type = "double"
initial_value = 25.0
access = "read_only"
"#;
    let error = configure_error(
        toml,
        vec![
            "urn:dtsp:opcua:lab".to_owned(),
            "urn:dtsp:opcua:demo".to_owned(),
        ],
    );
    for expected in [
        "server-a",
        "DemoTemperature",
        "LabObject",
        "urn:dtsp:opcua:demo",
        "urn:dtsp:opcua:lab",
    ] {
        assert!(error.contains(expected), "错误缺少 {expected}: {error}");
    }
}

/// T12：View 引用跨 ns 目标时，真实启动路径必须失败。
#[test]
fn cross_namespace_view_reference_is_rejected_at_startup() {
    let toml = r#"[[objects]]
id = "LabObject"
namespace = "urn:dtsp:opcua:lab"
browse_name = "LabObject"
display_name = "Lab Object"

[[objects]]
id = "DemoObject"
namespace = "urn:dtsp:opcua:demo"
browse_name = "DemoObject"
display_name = "Demo Object"

[[points]]
id = "LabTemperature"
namespace = "urn:dtsp:opcua:lab"
parent = "LabObject"
browse_name = "LabTemperature"
display_name = "Lab Temperature"
data_type = "double"
initial_value = 25.0
access = "read_only"

[[views]]
id = "CrossView"
namespace = "urn:dtsp:opcua:lab"
browse_name = "CrossView"
display_name = "Cross View"
nodes = ["LabTemperature", "DemoObject"]
"#;
    let error = configure_error(
        toml,
        vec![
            "urn:dtsp:opcua:lab".to_owned(),
            "urn:dtsp:opcua:demo".to_owned(),
        ],
    );
    for expected in [
        "server-a",
        "CrossView",
        "DemoObject",
        "urn:dtsp:opcua:lab",
        "urn:dtsp:opcua:demo",
    ] {
        assert!(error.contains(expected), "错误缺少 {expected}: {error}");
    }
}

/// T9：客户端配置了服务端不存在的 URI 时，一次列出全部缺失项。
#[tokio::test]
async fn resolve_namespaces_reports_every_missing_uri() {
    let store = PointStore::new(16);
    let points: PointsConfig = toml::from_str(POINTS_TOML).unwrap();
    apply_points_store(&store, &points).unwrap();
    let server = start_server(&store);
    let client = wait_connectable(&server.endpoint()).await;

    let error = resolve_namespaces(
        &client,
        &[
            NAMESPACE_URI.to_owned(),
            "urn:missing:one".to_owned(),
            "urn:missing:two".to_owned(),
        ],
    )
    .await
    .expect_err("缺失 URI 应报错");
    let text = error.to_string();
    assert!(
        text.contains("urn:missing:one") && text.contains("urn:missing:two"),
        "{text}"
    );
    assert!(text.contains("可用"), "错误应列出服务端可用 URI: {text}");

    client.disconnect().await;
    server.shutdown();
}

/// T10：服务端调换 `namespace_uris` 顺序后，重新解析的索引与 URI 映射必须跟着变。
#[tokio::test]
async fn reconnect_after_namespace_reorder_remaps_indices() {
    let store = PointStore::new(64);
    let points: PointsConfig = toml::from_str(MULTI_POINTS_TOML).unwrap();
    apply_points_store(&store, &points).unwrap();
    let port = free_port();
    let lab = "urn:dtsp:opcua:lab".to_owned();
    let demo = "urn:dtsp:opcua:demo".to_owned();

    let first = start_server_on_port(
        port,
        &store,
        MULTI_POINTS_TOML,
        vec![lab.clone(), demo.clone()],
        None,
    );
    let client = wait_connectable(&first.endpoint()).await;
    let first_indices = resolve_namespaces(&client, &[lab.clone(), demo.clone()])
        .await
        .unwrap();
    assert!(first_indices[0] < first_indices[1], "lab 应排在 demo 前");
    let first_scope = NamespaceScope::new(
        &[lab.clone(), demo.clone()],
        &first_indices,
        &Default::default(),
    )
    .unwrap();
    let first_mapper = crate::node_mapping::NodeMapper::from_scope(first.endpoint(), &first_scope);
    assert_eq!(
        first_mapper
            .identity(&ua::NodeId::string(first_indices[0], "LabTemperature"))
            .unwrap()
            .namespace_uri(),
        Some(lab.as_str())
    );
    client.disconnect().await;
    first.shutdown();

    // 同一端口重启，调换声明顺序：原 lab 索引现在属于 demo。
    let second = start_server_on_port(
        port,
        &store,
        MULTI_POINTS_TOML,
        vec![demo.clone(), lab.clone()],
        None,
    );
    let client = wait_connectable(&second.endpoint()).await;
    let second_indices = resolve_namespaces(&client, &[lab.clone(), demo.clone()])
        .await
        .unwrap();
    assert!(
        second_indices[0] > second_indices[1],
        "重启后 lab 索引应大于 demo: {second_indices:?}"
    );
    let second_scope = NamespaceScope::new(
        &[lab.clone(), demo.clone()],
        &second_indices,
        &Default::default(),
    )
    .unwrap();
    let second_mapper =
        crate::node_mapping::NodeMapper::from_scope(second.endpoint(), &second_scope);
    assert_eq!(
        second_mapper
            .identity(&ua::NodeId::string(second_indices[0], "LabTemperature"))
            .unwrap()
            .namespace_uri(),
        Some(lab.as_str())
    );
    assert_eq!(
        second_mapper
            .identity(&ua::NodeId::string(second_indices[1], "DemoTemperature"))
            .unwrap()
            .namespace_uri(),
        Some(demo.as_str())
    );

    client.disconnect().await;
    second.shutdown();
}

/// T11：多 ns 下订阅（两个命名空间各一个点位）与写入同时回归。
#[tokio::test]
async fn multi_namespace_subscription_and_write_round_trip() {
    let store = PointStore::new(64);
    let points: PointsConfig = toml::from_str(MULTI_POINTS_TOML).unwrap();
    apply_points_store(&store, &points).unwrap();
    let uris = vec![
        "urn:dtsp:opcua:lab".to_owned(),
        "urn:dtsp:opcua:demo".to_owned(),
    ];
    let server = start_server_with_namespaces(&store, MULTI_POINTS_TOML, uris.clone(), None);
    let client = wait_connectable(&server.endpoint()).await;
    let indices = resolve_namespaces(&client, &uris).await.unwrap();
    let lab = ua::NodeId::string(indices[0], "LabTemperature");
    let demo = ua::NodeId::string(indices[1], "DemoTemperature");

    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
            let subscription = crate::client::SubscriptionSession::start(
                &client,
                &[
                    ("LabTemperature".into(), lab.clone()),
                    ("DemoTemperature".into(), demo.clone()),
                ],
                tx,
                crate::client::SubscriptionOptions::default(),
            )
            .await
            .expect("多 ns 订阅应建立成功");

            let mut initial = std::collections::HashSet::new();
            tokio::time::timeout(Duration::from_secs(10), async {
                while initial.len() < 2 {
                    let update = rx.recv().await.expect("订阅通道关闭");
                    initial.insert(update.point_id);
                }
            })
            .await
            .expect("等待两个 ns 的初始值超时");
            assert!(initial.contains("LabTemperature") && initial.contains("DemoTemperature"));

            write_typed_value(&client, &lab, "31").await.unwrap();
            write_typed_value(&client, &demo, "32").await.unwrap();

            let mut updated = std::collections::HashSet::new();
            tokio::time::timeout(Duration::from_secs(10), async {
                while updated.len() < 2 {
                    let update = rx.recv().await.expect("订阅通道关闭");
                    if matches!(update.value.as_deref(), Some("31.000" | "32.000")) {
                        updated.insert(update.point_id);
                    }
                }
            })
            .await
            .expect("两个 ns 的写入推送超时");
            assert!(updated.contains("LabTemperature") && updated.contains("DemoTemperature"));

            drop(subscription);
        })
        .await;

    assert_eq!(
        store.get("LabTemperature").unwrap().value,
        PointValue::Double(31.0)
    );
    assert_eq!(
        store.get("DemoTemperature").unwrap().value,
        PointValue::Double(32.0)
    );

    client.disconnect().await;
    server.shutdown();
}

const TYPE_POINTS_TOML: &str = r#"[[objects]]
id = "Process"
browse_name = "Process"
display_name = "Process"

[[objects]]
id = "Tank1"
parent = "Process"
browse_name = "Tank1"
display_name = "1 号罐"
type_definition = "TankType"

[[object_types]]
id = "TankType"
display_name = "储罐类型"
description = "带液位与温度的储罐"
super_type = "i=58"

[[variable_types]]
id = "TemperatureType"
display_name = "温度类型"
super_type = "i=63"
data_type = "double"

[[enums]]
id = "ProcessMode"
display_name = "过程模式"
variants = [
  { name = "Idle", value = 0 },
  { name = "Run", value = 1 },
]

[[struct_types]]
id = "PidParam"
display_name = "PID 参数"
fields = [
  { name = "Kp", data_type = "double" },
]

[[variable_types]]
id = "ModeType"
display_name = "模式类型"
super_type = "i=63"
data_type = "enum"
enum_type = "ProcessMode"

[[variable_types]]
id = "PidParamType"
display_name = "参数类型"
super_type = "i=63"
data_type = "structure"
struct_type = "PidParam"

[[points]]
id = "Temperature"
parent = "Process"
browse_name = "Temperature"
display_name = "温度"
data_type = "double"
initial_value = 25.0
access = "read_only"
type_definition = "TemperatureType"

[[points]]
id = "ModeValue"
parent = "Process"
browse_name = "ModeValue"
display_name = "模式值"
data_type = "enum"
enum_type = "ProcessMode"
initial_value = "Run"
access = "read_only"
type_definition = "ModeType"
"#;

/// 配置级 ObjectType / VariableType：创建 HasSubtype 子类型节点，并可被对象/点位引用。
#[tokio::test]
async fn configured_type_definitions_are_registered_and_referenced() {
    let store = PointStore::new(64);
    let points: PointsConfig = toml::from_str(TYPE_POINTS_TOML).expect("类型点位配置解析失败");
    apply_points_store(&store, &points).expect("初始化 PointStore 失败");

    let server = start_server_with(&store, TYPE_POINTS_TOML);
    let client = wait_connectable(&server.endpoint()).await;
    let ns = resolve_namespace(&client, NAMESPACE_URI)
        .await
        .expect("解析命名空间失败");

    // ObjectType 节点：NodeClass = ObjectType，DisplayName/Description 取配置。
    let object_type = ua::NodeId::string(ns, "TankType");
    let node_class = client
        .read_attribute(&object_type, ua::AttributeId::NODECLASS_T)
        .await
        .expect("读取 ObjectType NodeClass 失败");
    assert_eq!(
        node_class.value().and_then(|variant| variant.to_enum_i32()),
        Some(ua::NodeClass::OBJECTTYPE_U32 as i32)
    );
    let display = client
        .read_attribute(&object_type, ua::AttributeId::DISPLAYNAME_T)
        .await
        .expect("读取 ObjectType DisplayName 失败");
    assert_eq!(
        display
            .value()
            .and_then(|variant| variant.to_scalar::<ua::LocalizedText>())
            .and_then(|text| text.text().as_str().map(str::to_owned)),
        Some("储罐类型".to_owned())
    );

    // VariableType 节点：NodeClass = VariableType，DataType = Double，ValueRank = -1。
    let variable_type = ua::NodeId::string(ns, "TemperatureType");
    let node_class = client
        .read_attribute(&variable_type, ua::AttributeId::NODECLASS_T)
        .await
        .expect("读取 VariableType NodeClass 失败");
    assert_eq!(
        node_class.value().and_then(|variant| variant.to_enum_i32()),
        Some(ua::NodeClass::VARIABLETYPE_U32 as i32)
    );
    assert_eq!(
        read_data_type(&client, &variable_type)
            .await
            .expect("读取 VariableType DataType 失败"),
        ua::NodeId::ns0(UA_NS0ID_DOUBLE)
    );
    let rank = client
        .read_attribute(&variable_type, ua::AttributeId::VALUERANK_T)
        .await
        .expect("读取 VariableType ValueRank 失败");
    assert_eq!(
        rank.value()
            .and_then(|variant| variant.to_scalar::<ua::Int32>())
            .map(|value| value.value()),
        Some(-1)
    );

    // 自定义 VariableType 的 DataType 可指向配置内枚举或结构类型节点。
    let mode_type = ua::NodeId::string(ns, "ModeType");
    assert_eq!(
        read_data_type(&client, &mode_type)
            .await
            .expect("读取 ModeType DataType 失败"),
        ua::NodeId::string(ns, "ProcessMode")
    );
    let pid_param_type = ua::NodeId::string(ns, "PidParamType");
    assert_eq!(
        read_data_type(&client, &pid_param_type)
            .await
            .expect("读取 PidParamType DataType 失败"),
        ua::NodeId::string(ns, "PidParam")
    );

    // 对象与点位都引用到配置内的自定义类型。
    let type_of = async |node_id: ua::NodeId| {
        let browse = ua::BrowseDescription::default()
            .with_node_id(&node_id)
            .with_reference_type_id(&ua::NodeId::ns0(UA_NS0ID_HASTYPEDEFINITION));
        let (references, _) = client.browse(&browse).await.expect("浏览类型定义失败");
        references
            .first()
            .expect("节点必须有类型定义")
            .node_id()
            .node_id()
            .clone()
    };
    assert_eq!(type_of(ua::NodeId::string(ns, "Tank1")).await, object_type);
    assert_eq!(
        type_of(ua::NodeId::string(ns, "Temperature")).await,
        variable_type
    );
    assert_eq!(
        type_of(ua::NodeId::string(ns, "ModeValue")).await,
        mode_type
    );

    // 引用自定义 VariableType 的点位仍可正常读写。
    let mode_value = client
        .read_value(&ua::NodeId::string(ns, "ModeValue"))
        .await
        .expect("读取枚举点位值失败");
    assert_eq!(
        mode_value
            .value()
            .and_then(|variant| variant.to_scalar::<ua::Int32>())
            .map(|value| value.value()),
        Some(1)
    );
    let temperature = ua::NodeId::string(ns, "Temperature");
    let value = client
        .read_value(&temperature)
        .await
        .expect("读取点位值失败");
    assert_eq!(
        value
            .value()
            .and_then(|variant| variant.to_scalar::<ua::Double>())
            .map(|value| value.value()),
        Some(25.0)
    );

    let _ = tokio::time::timeout(Duration::from_secs(5), client.disconnect()).await;
    server.shutdown();
}

const INT_LIMITS_POINTS_TOML: &str = r#"[[objects]]
id = "Process"
browse_name = "Process"
display_name = "Process"

[[points]]
id = "Level"
parent = "Process"
browse_name = "Level"
display_name = "Level"
data_type = "int32"
initial_value = 50
access = "read_write"

[points.limits]
min = 0
max = 100
"#;

/// Int32 点位配置 limits：按 AnalogItemType 建模并暴露 EURange，写入同样受范围校验。
#[tokio::test]
async fn int_points_with_limits_are_analog_items_and_enforce_range() {
    let store = PointStore::new(32);
    let points: PointsConfig =
        toml::from_str(INT_LIMITS_POINTS_TOML).expect("int limits 配置解析失败");
    apply_points_store(&store, &points).expect("初始化 PointStore 失败");

    let server = start_server_with(&store, INT_LIMITS_POINTS_TOML);
    let client = wait_connectable(&server.endpoint()).await;
    let ns = resolve_namespace(&client, NAMESPACE_URI)
        .await
        .expect("解析命名空间失败");

    let level = ua::NodeId::string(ns, "Level");
    let browse = ua::BrowseDescription::default()
        .with_node_id(&level)
        .with_reference_type_id(&ua::NodeId::ns0(UA_NS0ID_HASTYPEDEFINITION));
    let (references, _) = client.browse(&browse).await.expect("浏览类型定义失败");
    assert_eq!(
        references
            .first()
            .expect("节点必须有类型定义")
            .node_id()
            .node_id(),
        &ua::NodeId::ns0(UA_NS0ID_ANALOGITEMTYPE)
    );

    let eurange = ua::NodeId::string(ns, "Level.__meta.EURange");
    let value = client
        .read_value(&eurange)
        .await
        .expect("读取 EURange 失败");
    let variant = value.value().expect("EURange 没有值");
    let range = if let Some(range) = variant.to_scalar::<ua::Range>() {
        (range.low(), range.high())
    } else {
        let extension = variant
            .to_scalar::<ua::ExtensionObject>()
            .expect("EURange 应为 Range 或 ExtensionObject");
        let range = extension
            .decoded_content::<ua::Range>()
            .expect("EURange 应解码为 Range 结构");
        (range.low(), range.high())
    };
    assert_eq!(range, (0.0, 100.0));

    write_typed_value(&client, &level, "60")
        .await
        .expect("范围内的 int32 写入应成功");
    assert_eq!(
        store.get("Level").expect("PointStore 缺少 Level").value,
        PointValue::Int32(60)
    );
    assert!(
        write_typed_value(&client, &level, "101").await.is_err(),
        "超出 limits 的 int32 写入应被拒绝"
    );
    assert!(
        write_typed_value(&client, &level, "-1").await.is_err(),
        "低于 limits 的 int32 写入应被拒绝"
    );
    assert_eq!(
        store.get("Level").expect("PointStore 缺少 Level").value,
        PointValue::Int32(60)
    );

    let _ = tokio::time::timeout(Duration::from_secs(5), client.disconnect()).await;
    server.shutdown();
}

const MEMBER_TYPE_POINTS_TOML: &str = r#"[[objects]]
id = "Process"
browse_name = "Process"
display_name = "Process"

[[enums]]
id = "ProcessMode"
browse_name = "ProcessMode"
display_name = "过程模式"
variants = [
  { name = "Idle", value = 0 },
  { name = "Run", value = 1 },
]

[[struct_types]]
id = "PidParam"
display_name = "PID 参数"
fields = [
  { name = "Kp", data_type = "double" },
  { name = "Mode", data_type = "enum", enum_type = "ProcessMode" },
]

[[object_types]]
id = "TankBase"
display_name = "储罐基类"
members = [
  { browse_name = "BaseTag", display_name = "BaseTag", data_type = "string" },
]

[[object_types]]
id = "TankType"
display_name = "储罐类型"
super_type = "TankBase"
members = [
  { browse_name = "Setpoint", display_name = "设定值", data_type = "double", access = "read_write", initial_value = 12.5 },
  { browse_name = "AlarmThreshold", display_name = "报警阈值", data_type = "double", property = true, engineering_unit = "°C", engineering_unit_id = 4408652 },
  { browse_name = "Mode", display_name = "模式", data_type = "enum", enum_type = "ProcessMode", initial_value = "Run" },
  { browse_name = "Pid", display_name = "PID 参数", data_type = "structure", struct_type = "PidParam", initial_value = { Kp = 1.0, Mode = "Run" } },
]

[[objects]]
id = "Tank1"
parent = "Process"
browse_name = "Tank1"
display_name = "1 号罐"
type_definition = "TankType"

[[variable_types]]
id = "TemperatureType"
display_name = "温度类型"
super_type = "i=63"
data_type = "double"
members = [
  { browse_name = "AlarmLevel", display_name = "报警等级", data_type = "int32", property = true, initial_value = 3 },
  { browse_name = "RunMode", display_name = "运行模式", data_type = "enum", enum_type = "ProcessMode", property = true, initial_value = "Run" },
  { browse_name = "RunPid", display_name = "运行 PID", data_type = "structure", struct_type = "PidParam", property = true, initial_value = { Kp = 2.0, Mode = "Idle" } },
]

[[points]]
id = "Temperature"
parent = "Process"
browse_name = "Temperature"
display_name = "温度"
data_type = "double"
initial_value = 25.0
access = "read_only"
type_definition = "TemperatureType"
"#;

/// 类型成员按 Mandatory 实例声明模板复制到实例；super_type 可指向配置内类型。
#[tokio::test]
async fn configured_types_instantiate_members_and_resolve_super_type() {
    let store = PointStore::new(64);
    let points: PointsConfig =
        toml::from_str(MEMBER_TYPE_POINTS_TOML).expect("类型成员配置解析失败");
    apply_points_store(&store, &points).expect("初始化 PointStore 失败");

    let server = start_server_with(&store, MEMBER_TYPE_POINTS_TOML);
    let client = wait_connectable(&server.endpoint()).await;
    let ns = resolve_namespace(&client, NAMESPACE_URI)
        .await
        .expect("解析命名空间失败");

    let children = async |node_id: &ua::NodeId| -> Vec<(String, ua::NodeId)> {
        let browse = ua::BrowseDescription::default()
            .with_node_id(node_id)
            .with_reference_type_id(&ua::NodeId::ns0(UA_NS0ID_AGGREGATES))
            .with_include_subtypes(true);
        let (references, _) = client.browse(&browse).await.expect("浏览子节点失败");
        references
            .iter()
            .map(|reference| {
                (
                    reference.browse_name().name().to_string(),
                    reference.node_id().node_id().clone(),
                )
            })
            .collect()
    };

    // 配置内 super_type：TankBase --HasSubtype--> TankType。
    let (subtypes, _) = client
        .browse(
            &ua::BrowseDescription::default()
                .with_node_id(&ua::NodeId::string(ns, "TankBase"))
                .with_reference_type_id(&ua::NodeId::ns0(UA_NS0ID_HASSUBTYPE)),
        )
        .await
        .expect("浏览子类型失败");
    assert!(
        subtypes
            .iter()
            .any(|reference| reference.node_id().node_id() == &ua::NodeId::string(ns, "TankType")),
        "TankBase 应包含子类型 TankType"
    );

    // Tank1 实例化 TankType：自身成员 Setpoint/AlarmThreshold + 继承自 TankBase 的 BaseTag。
    let tank = ua::NodeId::string(ns, "Tank1");
    let tank_children = children(&tank).await;
    let find = |children: &[(String, ua::NodeId)], name: &str| {
        children
            .iter()
            .find(|(browse_name, _)| browse_name == name)
            .map(|(_, node_id)| node_id.clone())
    };
    let setpoint = find(&tank_children, "Setpoint").expect("Tank1 应实例化 Setpoint");
    let threshold = find(&tank_children, "AlarmThreshold").expect("Tank1 应实例化 AlarmThreshold");
    assert!(
        find(&tank_children, "BaseTag").is_some(),
        "Tank1 应继承 super_type 的成员 BaseTag: {tank_children:?}"
    );
    assert_eq!(
        read_data_type(&client, &setpoint)
            .await
            .expect("读取 Setpoint DataType 失败"),
        ua::NodeId::ns0(UA_NS0ID_DOUBLE)
    );
    let enum_node = ua::NodeId::string(ns, "ProcessMode");
    let mode = find(&tank_children, "Mode").expect("Tank1 应实例化枚举成员 Mode");
    assert_eq!(
        read_data_type(&client, &mode)
            .await
            .expect("读取 Mode DataType 失败"),
        enum_node,
        "枚举成员的 DataType 应指向配置内枚举节点"
    );

    // initial_value 随成员复制到实例；read_write 成员可写并读回。
    let initial = client
        .read_value(&setpoint)
        .await
        .expect("读取 Setpoint 失败");
    assert_eq!(
        initial
            .value()
            .and_then(|variant| variant.to_scalar::<ua::Double>())
            .map(|value| value.value()),
        Some(12.5)
    );
    let mode_initial = client.read_value(&mode).await.expect("读取 Mode 失败");
    assert_eq!(
        mode_initial
            .value()
            .and_then(|variant| variant.to_scalar::<ua::Int32>())
            .map(|value| value.value()),
        Some(1),
        "枚举成员初始值应按枚举值写入实例"
    );
    let pid = find(&tank_children, "Pid").expect("Tank1 应实例化结构成员 Pid");
    assert_eq!(
        read_data_type(&client, &pid)
            .await
            .expect("读取 Pid DataType 失败"),
        ua::NodeId::string(ns, "PidParam"),
        "结构成员的 DataType 应指向配置内结构节点"
    );
    let pid_metadata = read_point_metadata(&client, &pid)
        .await
        .expect("读取结构成员元数据失败");
    let pid_schema = pid_metadata
        .struct_schema
        .as_ref()
        .expect("结构成员应带 struct_schema");
    let pid_text = crate::client::read_typed_value_with_schema(&client, &pid, Some(pid_schema))
        .await
        .expect("读取结构成员失败");
    let pid_json: serde_json::Value =
        serde_json::from_str(&pid_text).expect("结构成员初始值应为 JSON");
    assert_eq!(pid_json["Kp"], serde_json::json!(1.0));
    assert_eq!(pid_json["Mode"], serde_json::json!(1));
    client
        .write_value(
            &setpoint,
            &ua::DataValue::new(ua::Variant::scalar(ua::Double::new(42.5))),
        )
        .await
        .expect("写入 Setpoint 失败");
    let updated = client
        .read_value(&setpoint)
        .await
        .expect("读取 Setpoint 失败");
    assert_eq!(
        updated
            .value()
            .and_then(|variant| variant.to_scalar::<ua::Double>())
            .map(|value| value.value()),
        Some(42.5)
    );

    // 成员的 EngineeringUnits 属性随声明一起被复制，仍是 EUInformation。
    let threshold_children = children(&threshold).await;
    let units = find(&threshold_children, "EngineeringUnits")
        .expect("AlarmThreshold 应带 EngineeringUnits 属性");
    let units_value = client
        .read_value(&units)
        .await
        .expect("读取成员 EngineeringUnits 失败");
    let info = units_value
        .value()
        .and_then(|variant| variant.to_scalar::<ua::EUInformation>())
        .expect("EngineeringUnits 应为 EUInformation");
    assert_eq!(info.display_name().text().as_str(), Some("°C"));
    assert_eq!(info.unit_id().value(), 4408652);

    // VariableType 成员复制到引用它的点位：Temperature 获得 AlarmLevel 属性。
    let temperature = ua::NodeId::string(ns, "Temperature");
    let point_children = children(&temperature).await;
    let alarm_level = find(&point_children, "AlarmLevel")
        .expect("Temperature 应实例化 VariableType 成员 AlarmLevel");
    assert_eq!(
        read_data_type(&client, &alarm_level)
            .await
            .expect("读取 AlarmLevel DataType 失败"),
        ua::NodeId::ns0(UA_NS0ID_INT32)
    );
    let run_mode = find(&point_children, "RunMode").expect("Temperature 应实例化枚举成员 RunMode");
    assert_eq!(
        read_data_type(&client, &run_mode)
            .await
            .expect("读取 RunMode DataType 失败"),
        ua::NodeId::string(ns, "ProcessMode")
    );
    let alarm_initial = client
        .read_value(&alarm_level)
        .await
        .expect("读取 AlarmLevel 失败");
    assert_eq!(
        alarm_initial
            .value()
            .and_then(|variant| variant.to_scalar::<ua::Int32>())
            .map(|value| value.value()),
        Some(3)
    );
    let run_mode_initial = client
        .read_value(&run_mode)
        .await
        .expect("读取 RunMode 失败");
    assert_eq!(
        run_mode_initial
            .value()
            .and_then(|variant| variant.to_scalar::<ua::Int32>())
            .map(|value| value.value()),
        Some(1)
    );
    let run_pid =
        find(&point_children, "RunPid").expect("Temperature 应实例化 VariableType 结构成员 RunPid");
    assert_eq!(
        read_data_type(&client, &run_pid)
            .await
            .expect("读取 RunPid DataType 失败"),
        ua::NodeId::string(ns, "PidParam")
    );
    let run_pid_metadata = read_point_metadata(&client, &run_pid)
        .await
        .expect("读取 RunPid 元数据失败");
    let run_pid_schema = run_pid_metadata
        .struct_schema
        .as_ref()
        .expect("RunPid 应带 struct_schema");
    let run_pid_text =
        crate::client::read_typed_value_with_schema(&client, &run_pid, Some(run_pid_schema))
            .await
            .expect("读取 RunPid 失败");
    let run_pid_json: serde_json::Value =
        serde_json::from_str(&run_pid_text).expect("RunPid 初始值应为 JSON");
    assert_eq!(run_pid_json["Kp"], serde_json::json!(2.0));
    assert_eq!(run_pid_json["Mode"], serde_json::json!(0));

    let _ = tokio::time::timeout(Duration::from_secs(5), client.disconnect()).await;
    server.shutdown();
}

const STRUCTURE_POINTS_TOML: &str = r#"[[objects]]
id = "Process"
browse_name = "Process"
display_name = "Process"

[[enums]]
id = "ProcessMode"
display_name = "过程模式"
variants = [
  { name = "Idle", value = 0 },
  { name = "Run", value = 1 },
]

[[struct_types]]
id = "PidParam"
display_name = "PID 参数"
fields = [
  { name = "Kp", data_type = "double" },
  { name = "Ki", data_type = "double" },
  { name = "Enabled", data_type = "boolean" },
  { name = "Name", data_type = "string" },
  { name = "Mode", data_type = "int32" },
  { name = "Count", data_type = "int64" },
  { name = "ModeSwitch", data_type = "enum", enum_type = "ProcessMode" },
]

[[points]]
id = "Pid"
parent = "Process"
browse_name = "Pid"
display_name = "PID"
data_type = "structure"
struct_type = "PidParam"
initial_value = { Kp = 1.0, Ki = 0.1, Enabled = true, Name = "pid-1", Mode = 2, Count = 10000000000, ModeSwitch = "Run" }
access = "read_write"
"#;

/// 自定义 Structure DataType：整值读写（JSON 文本交互），结构点不记历史。
#[tokio::test]
async fn structure_point_round_trips_via_json_and_extension_object() {
    let store = PointStore::new(32);
    let points: PointsConfig = toml::from_str(STRUCTURE_POINTS_TOML).expect("结构点位配置解析失败");
    apply_points_store(&store, &points).expect("初始化 PointStore 失败");
    let initial = store.get("Pid").expect("结构点位应注册").value;
    let PointValue::Structure(structure) = &initial else {
        panic!("初始值应为 Structure: {initial:?}");
    };
    assert_eq!(
        structure
            .fields
            .iter()
            .map(|f| f.name.as_str())
            .collect::<Vec<_>>(),
        vec!["Kp", "Ki", "Enabled", "Name", "Mode", "Count", "ModeSwitch"]
    );

    let server = start_server_with(&store, STRUCTURE_POINTS_TOML);
    let client = wait_connectable(&server.endpoint()).await;
    let ns = resolve_namespace(&client, NAMESPACE_URI)
        .await
        .expect("解析命名空间失败");

    let pid = ua::NodeId::string(ns, "Pid");
    assert_eq!(
        read_data_type(&client, &pid)
            .await
            .expect("读取结构点位 DataType 失败"),
        ua::NodeId::string(ns, "PidParam")
    );

    let metadata = read_point_metadata(&client, &pid)
        .await
        .expect("读取结构元数据失败");
    let schema = metadata
        .struct_schema
        .as_ref()
        .expect("结构点位应带 struct_schema");
    assert_eq!(
        schema
            .fields
            .iter()
            .map(|f| f.name.as_str())
            .collect::<Vec<_>>(),
        vec!["Kp", "Ki", "Enabled", "Name", "Mode", "Count", "ModeSwitch"]
    );
    let mode_switch = schema
        .fields
        .iter()
        .find(|f| f.name == "ModeSwitch")
        .expect("应包含 ModeSwitch 字段");
    assert_eq!(mode_switch.kind, crate::client::StructFieldKind::Enum);
    assert_eq!(
        mode_switch.enum_values,
        vec![
            EnumValue {
                value: 0,
                label: "Idle".into()
            },
            EnumValue {
                value: 1,
                label: "Run".into()
            },
        ],
        "枚举字段应携带 EnumValues 标签"
    );
    assert_eq!(mode_switch.enum_label(1), Some("Run"));
    assert_eq!(
        schema.encoding_id,
        Some(crate::client::NodeRef::string(
            ns,
            "PidParam__Encoding_DefaultBinary"
        ))
    );

    // 原始 Variant 经 metadata 格式化为 JSON。
    let raw = client.read_value(&pid).await.expect("读取结构点位失败");
    let json: serde_json::Value =
        serde_json::from_str(&metadata.format_variant(raw.value().expect("结构值缺失")))
            .expect("结构值应解码为 JSON");
    assert_eq!(json["Kp"], serde_json::json!(1.0));
    assert_eq!(json["Ki"], serde_json::json!(0.1));
    assert_eq!(json["Enabled"], serde_json::json!(true));
    assert_eq!(json["Name"], serde_json::json!("pid-1"));
    assert_eq!(json["Mode"], serde_json::json!(2));
    assert_eq!(json["Count"], serde_json::json!(10000000000i64));
    assert_eq!(json["ModeSwitch"], serde_json::json!(1));

    // 带 schema 的读取与整值 JSON 写入。
    let text = crate::client::read_typed_value_with_schema(&client, &pid, Some(schema))
        .await
        .expect("按 schema 读取失败");
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&text).expect("读取结果应为 JSON")["Name"],
        serde_json::json!("pid-1")
    );

    assert_eq!(
        read_struct_field(&client, &pid, "ModeSwitch")
            .await
            .expect("读取枚举结构字段失败"),
        "1"
    );
    write_typed_value(
        &client,
        &pid,
        r#"{"Kp":2.5,"Ki":0.2,"Enabled":false,"Name":"pid-2","Mode":7,"Count":-5,"ModeSwitch":0}"#,
    )
    .await
    .expect("JSON 写入结构点位失败");
    let updated = store.get("Pid").expect("结构点位应仍在").value;
    let PointValue::Structure(structure) = &updated else {
        panic!("写入后仍应为 Structure: {updated:?}");
    };
    assert_eq!(
        structure.field("Kp"),
        Some(&comm_core::StructureFieldValue::Double(2.5))
    );
    assert_eq!(
        structure.field("Name"),
        Some(&comm_core::StructureFieldValue::String("pid-2".into()))
    );
    assert_eq!(
        structure.field("Mode"),
        Some(&comm_core::StructureFieldValue::Int32(7))
    );
    assert_eq!(
        structure.field("Count"),
        Some(&comm_core::StructureFieldValue::Int64(-5))
    );
    assert_eq!(
        structure.field("ModeSwitch"),
        Some(&comm_core::StructureFieldValue::Int32(0))
    );

    // 非法 JSON / 缺字段 / 未知字段 / 类型不符都应被客户端拒绝，值不变。
    for invalid in [
        "not-json",
        r#"{"Kp":1.0}"#,
        r#"{"Kp":1.0,"Ki":0.1,"Enabled":true,"Name":"x","Mode":1,"Count":1,"ModeSwitch":1,"Extra":1}"#,
        r#"{"Kp":"bad","Ki":0.1,"Enabled":true,"Name":"x","Mode":1,"Count":1,"ModeSwitch":1}"#,
        r#"{"Kp":1.0,"Ki":0.1,"Enabled":true,"Name":"x","Mode":1,"Count":1,"ModeSwitch":"Nope"}"#,
        r#"{"Kp":1.0,"Ki":0.1,"Enabled":true,"Name":"x","Mode":1,"Count":1,"ModeSwitch":2}"#,
        r#"{"Kp":1.0,"Ki":0.1,"Enabled":true,"Name":"x","Mode":1,"Count":1,"ModeSwitch":true}"#,
    ] {
        assert!(
            write_typed_value(&client, &pid, invalid).await.is_err(),
            "非法结构写入应被拒绝: {invalid}"
        );
    }
    assert_eq!(
        store.get("Pid").expect("结构点位应仍在").value,
        updated,
        "被拒绝的写入不应改变值"
    );

    // 整值 JSON 写入支持枚举变体标签。
    write_typed_value(
        &client,
        &pid,
        r#"{"Kp":2.5,"Ki":0.2,"Enabled":false,"Name":"pid-2","Mode":7,"Count":-5,"ModeSwitch":"Idle"}"#,
    )
    .await
    .expect("JSON 按枚举标签写入结构点位失败");
    let PointValue::Structure(structure) = &store.get("Pid").expect("结构点位应仍在").value
    else {
        panic!("写入后仍应为 Structure");
    };
    assert_eq!(
        structure.field("ModeSwitch"),
        Some(&comm_core::StructureFieldValue::Int32(0))
    );

    // 按字段写入枚举字段：数值与大小写不敏感的变体标签都接受，非法输入拒绝。
    let prepared = prepare_struct_field_write(&client, &pid, "ModeSwitch", "1")
        .await
        .expect("准备枚举字段整数写入失败");
    write_prepared(&client, &prepared)
        .await
        .expect("写入枚举字段失败");
    let PointValue::Structure(structure) = &store.get("Pid").expect("结构点位应仍在").value
    else {
        panic!("写入后仍应为 Structure");
    };
    assert_eq!(
        structure.field("ModeSwitch"),
        Some(&comm_core::StructureFieldValue::Int32(1))
    );
    let prepared = prepare_struct_field_write(&client, &pid, "ModeSwitch", " idle ")
        .await
        .expect("准备枚举字段标签写入失败");
    write_prepared(&client, &prepared)
        .await
        .expect("写入枚举字段标签失败");
    let PointValue::Structure(structure) = &store.get("Pid").expect("结构点位应仍在").value
    else {
        panic!("写入后仍应为 Structure");
    };
    assert_eq!(
        structure.field("ModeSwitch"),
        Some(&comm_core::StructureFieldValue::Int32(0))
    );
    let error = prepare_struct_field_write(&client, &pid, "ModeSwitch", "Nope")
        .await
        .expect_err("未知枚举标签应被拒绝");
    assert!(
        format!("{error:#}").contains("未知枚举值 Nope"),
        "{error:#}"
    );
    let error = prepare_struct_field_write(&client, &pid, "ModeSwitch", "2")
        .await
        .expect_err("未定义枚举值应被拒绝");
    assert!(
        format!("{error:#}").contains("枚举值 2 不在定义中"),
        "{error:#}"
    );

    // 结构点位 v1 不记录历史（未标记 Historizing）。
    let historizing = client
        .read_attribute(&pid, ua::AttributeId::HISTORIZING_T)
        .await
        .expect("读取 Historizing 失败");
    assert_eq!(
        historizing
            .value()
            .and_then(|variant| variant.to_scalar::<ua::Boolean>())
            .map(|value| value.value()),
        Some(false)
    );

    let _ = tokio::time::timeout(Duration::from_secs(5), client.disconnect()).await;
    server.shutdown();
}

const STRUCTURE_FIELD_POINTS_TOML: &str = r#"[[objects]]
id = "Process"
browse_name = "Process"
display_name = "Process"

[[struct_types]]
id = "PidParam"
display_name = "PID 参数"
fields = [
  { name = "Kp", data_type = "double" },
  { name = "Ki", data_type = "double" },
  { name = "Enabled", data_type = "boolean" },
  { name = "Name", data_type = "string" },
  { name = "Mode", data_type = "int32" },
  { name = "Count", data_type = "int64" },
]

[[points]]
id = "Pid"
parent = "Process"
browse_name = "Pid"
display_name = "PID"
data_type = "structure"
struct_type = "PidParam"
initial_value = { Kp = 1.0, Ki = 0.1, Enabled = true, Name = "pid-1", Mode = 2, Count = 10000000000 }
access = "read_write"

[[points]]
id = "PidReadOnly"
parent = "Process"
browse_name = "PidReadOnly"
display_name = "PID (read-only)"
data_type = "structure"
struct_type = "PidParam"
initial_value = { Kp = 1.0, Ki = 0.1, Enabled = true, Name = "ro", Mode = 2, Count = 1 }
access = "read_only"

[[points]]
id = "Setpoint"
parent = "Process"
browse_name = "Setpoint"
display_name = "Setpoint"
data_type = "double"
initial_value = 25.0
access = "read_write"
"#;

/// 结构点位按字段读写：读整值取字段；写字段是读-改-写，其余字段保持不变。
#[tokio::test]
async fn structure_point_supports_field_level_read_and_write() {
    let store = PointStore::new(32);
    let points: PointsConfig =
        toml::from_str(STRUCTURE_FIELD_POINTS_TOML).expect("结构点位配置解析失败");
    apply_points_store(&store, &points).expect("初始化 PointStore 失败");
    let server = start_server_with(&store, STRUCTURE_FIELD_POINTS_TOML);
    let client = wait_connectable(&server.endpoint()).await;
    let ns = resolve_namespace(&client, NAMESPACE_URI)
        .await
        .expect("解析命名空间失败");
    let pid = ua::NodeId::string(ns, "Pid");
    let readonly = ua::NodeId::string(ns, "PidReadOnly");
    let scalar = ua::NodeId::string(ns, "Setpoint");

    // 按字段读：字符串返回原文，数值/布尔返回文本。
    assert_eq!(
        read_struct_field(&client, &pid, "Name")
            .await
            .expect("读字段 Name 失败"),
        "pid-1"
    );
    assert_eq!(read_struct_field(&client, &pid, "Kp").await.unwrap(), "1.0");
    assert_eq!(
        read_struct_field(&client, &pid, "Enabled").await.unwrap(),
        "true"
    );
    assert_eq!(
        read_struct_field(&client, &pid, "Count").await.unwrap(),
        "10000000000"
    );
    let error = read_struct_field(&client, &pid, "Missing")
        .await
        .unwrap_err();
    let message = format!("{error:#}");
    assert!(
        message.contains("Missing") && message.contains("Kp"),
        "{message}"
    );

    // 按字段写 Kp：只改 Kp，其余字段保持。
    let prepared = prepare_struct_field_write(&client, &pid, "Kp", "2.5")
        .await
        .expect("准备字段写入失败");
    write_prepared(&client, &prepared)
        .await
        .expect("提交字段写入失败");
    let PointValue::Structure(structure) = store.get("Pid").expect("结构点位应仍在").value
    else {
        panic!("写入后应为 Structure");
    };
    assert_eq!(
        structure.field("Kp"),
        Some(&comm_core::StructureFieldValue::Double(2.5))
    );
    assert_eq!(
        structure.field("Ki"),
        Some(&comm_core::StructureFieldValue::Double(0.1)),
        "其它字段必须保持不变"
    );
    assert_eq!(
        structure.field("Name"),
        Some(&comm_core::StructureFieldValue::String("pid-1".into()))
    );
    assert_eq!(read_struct_field(&client, &pid, "Kp").await.unwrap(), "2.5");

    // 字符串字段保留原文（含空格）。
    let prepared = prepare_struct_field_write(&client, &pid, "Name", " pid 2 ")
        .await
        .expect("准备字符串字段写入失败");
    write_prepared(&client, &prepared).await.unwrap();
    assert_eq!(
        read_struct_field(&client, &pid, "Name").await.unwrap(),
        " pid 2 "
    );

    // 布尔字段大小写不敏感。
    let prepared = prepare_struct_field_write(&client, &pid, "Enabled", "FALSE")
        .await
        .unwrap();
    write_prepared(&client, &prepared).await.unwrap();
    assert_eq!(
        read_struct_field(&client, &pid, "Enabled").await.unwrap(),
        "false"
    );

    let before = store.get("Pid").expect("结构点位应仍在").value;

    // 只读点位拒绝（权限校验先于读写）。
    let error = prepare_struct_field_write(&client, &readonly, "Kp", "1.0")
        .await
        .unwrap_err();
    assert!(format!("{error:#}").contains("写权限"), "{error:#}");

    // 非结构节点拒绝。
    let error = prepare_struct_field_write(&client, &scalar, "Kp", "1.0")
        .await
        .unwrap_err();
    assert!(format!("{error:#}").contains("结构"), "{error:#}");

    // 未知字段、类型不符都拒绝且不改值。
    for (field, input) in [("Missing", "1.0"), ("Mode", "abc"), ("Kp", "NaN")] {
        let error = prepare_struct_field_write(&client, &pid, field, input)
            .await
            .unwrap_err();
        let message = format!("{error:#}");
        assert!(
            message.contains(field) || message.contains("字段"),
            "{message}"
        );
        assert_eq!(
            store.get("Pid").expect("结构点位应仍在").value,
            before,
            "被拒绝的字段写入不应改变值"
        );
    }

    let _ = tokio::time::timeout(Duration::from_secs(5), client.disconnect()).await;
    server.shutdown();
}

const EVENT_FLOOD_POINTS_TOML: &str = r#"[[objects]]
id = "Process"
browse_name = "Process"
display_name = "Flood Process"

[[points]]
id = "Temperature"
parent = "Process"
browse_name = "Temperature"
display_name = "Temperature"
data_type = "double"
initial_value = 25.0
access = "read_write"

[[events]]
id = "Never"
display_name = "Never"
source = "Process"
point = "Temperature"
condition = "above"
threshold = 9999.0
severity = 600
message = "never"
"#;

/// 千条每秒事件压测：直接连续创建事件（绕过 250ms 规则轮询），验证订阅吞吐与服务端可用性。
#[tokio::test]
async fn event_burst_thousand_per_second_keeps_delivery_and_server_responsive() {
    let store = PointStore::new(32);
    let points: PointsConfig =
        toml::from_str(EVENT_FLOOD_POINTS_TOML).expect("事件压测点位配置解析失败");
    apply_points_store(&store, &points).expect("初始化 PointStore 失败");
    let server = start_server_with(&store, EVENT_FLOOD_POINTS_TOML);
    let client = wait_connectable(&server.endpoint()).await;
    let ns = resolve_namespace(&client, NAMESPACE_URI)
        .await
        .expect("解析命名空间失败");
    let process = ua::NodeId::string(ns, "Process");
    let temperature = ua::NodeId::string(ns, "Temperature");

    let max_queue_node =
        ua::NodeId::ns0(UA_NS0ID_SERVER_SERVERCAPABILITIES_MAXMONITOREDITEMSQUEUESIZE);
    assert_eq!(
        read_typed_value(&client, &max_queue_node)
            .await
            .expect("读取服务端 monitored item 队列上限失败"),
        "1000",
        "服务端应放开 monitored item 队列上限，避免 400 队列被静默压到 100"
    );

    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
            let _events = crate::client::EventSession::start(
                &client,
                &process,
                tx,
                crate::client::EventOptions {
                    publishing_interval: Duration::from_millis(100),
                    // 服务端队列上限已放宽到 1000；400 可吸收 1000 条/秒下 100ms 发布周期的抖动。
                    queue_size: 400,
                    ..Default::default()
                },
            )
            .await
            .expect("事件订阅应建立成功");

            const TOTAL: usize = 2000;
            const BATCH: usize = 50;
            let flood_done = Arc::new(AtomicBool::new(false));
            let flood_done_thread = Arc::clone(&flood_done);
            let flood_server = server.server.clone();
            let source = process.clone();
            let flood = thread::spawn(move || {
                let message =
                    ua::LocalizedText::new("zh-CN", "burst event").expect("构造事件消息");
                let event_type = ua::NodeId::ns0(UA_NS0ID_BASEEVENTTYPE);
                let started = Instant::now();
                let mut sent = 0usize;
                while sent < TOTAL {
                    for _ in 0..BATCH {
                        flood_server
                            .create_event(&source, &event_type, 600, &message)
                            .expect("周期事件应能创建");
                        sent += 1;
                    }
                    // 50 条 + 45ms ≈ 1100 条/秒，留出调度余量仍高于 1000 条/秒。
                    thread::sleep(Duration::from_millis(45));
                }
                flood_done_thread.store(true, Ordering::Relaxed);
                (sent, started.elapsed())
            });

            let receive_started = Instant::now();
            let mut received = 0usize;
            // 会话建立时 open62541 会补发自带审计事件（severity 201 等），与本次洪泛无关。
            let mut background = 0usize;
            let mut idle_since: Option<Instant> = None;
            loop {
                if received >= TOTAL || receive_started.elapsed() > Duration::from_secs(12) {
                    break;
                }
                match tokio::time::timeout(Duration::from_millis(200), rx.recv()).await {
                    Ok(Some(event)) => {
                        idle_since = None;
                        if event.severity == 600 {
                            assert_eq!(
                                event.message, "burst event",
                                "同一 severity 的洪泛事件消息不应损坏"
                            );
                            received += 1;
                        } else {
                            background += 1;
                        }
                    }
                    Ok(None) => break,
                    Err(_) => {
                        if flood_done.load(Ordering::Relaxed) {
                            let since = *idle_since.get_or_insert_with(Instant::now);
                            if since.elapsed() >= Duration::from_millis(800) {
                                break;
                            }
                        }
                    }
                }
            }
            let receive_elapsed = receive_started.elapsed();
            let (sent, flood_elapsed) = flood.join().expect("洪泛线程异常");
            let rate = sent as f64 / flood_elapsed.as_secs_f64();
            println!(
                "event burst: sent={sent} in {flood_elapsed:?} ({rate:.0}/s), received={received}, background={background}, receive_elapsed={receive_elapsed:?}"
            );
            assert!(
                rate >= 800.0,
                "事件发射速率应 >= 800 条/秒，实际 {rate:.0}/s（{sent} 条 / {flood_elapsed:?}）"
            );
            assert!(
                received * 10 >= sent * 9,
                "至少应收到 90% 的事件：sent={sent} received={received}"
            );
            assert!(
                background <= 10,
                "不应出现大量非洪泛事件：background={background}"
            );
            assert!(
                receive_elapsed <= Duration::from_secs(8),
                "洪泛 + 收完应在 8 秒内完成，实际 {receive_elapsed:?}"
            );

            // 洪泛后服务端仍能应答普通读取。
            assert_eq!(
                read_typed_value(&client, &temperature)
                    .await
                    .expect("洪泛后读取失败"),
                "25.000"
            );
            let _ = client.disconnect().await;
        })
        .await;
    server.shutdown();
}

/// 结构点位订阅：带 schema 的订阅把结构值解码成 JSON 文本。
#[tokio::test]
async fn structure_subscription_decodes_json_updates() {
    let store = PointStore::new(32);
    let points: PointsConfig = toml::from_str(STRUCTURE_POINTS_TOML).expect("结构点位配置解析失败");
    apply_points_store(&store, &points).expect("初始化 PointStore 失败");
    let server = start_server_with(&store, STRUCTURE_POINTS_TOML);
    let client = wait_connectable(&server.endpoint()).await;
    let ns = resolve_namespace(&client, NAMESPACE_URI)
        .await
        .expect("解析命名空间失败");
    let pid = ua::NodeId::string(ns, "Pid");
    let schema = read_point_metadata(&client, &pid)
        .await
        .expect("读取元数据失败")
        .struct_schema
        .expect("结构点位应有 schema");

    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
            let _subscription = crate::client::SubscriptionSession::start_with_schemas(
                &client,
                &[("Pid".into(), pid.clone())],
                tx,
                crate::client::SubscriptionOptions::default(),
                [(("Pid".to_owned()), schema)].into_iter().collect(),
            )
            .await
            .expect("结构点位订阅应建立成功");

            let mut first_payload = None;
            tokio::time::timeout(Duration::from_secs(10), async {
                while first_payload.is_none() {
                    let update = rx.recv().await.expect("订阅通道关闭");
                    if let Some(value) = update.value
                        && let Ok(json) = serde_json::from_str::<serde_json::Value>(&value)
                    {
                        first_payload = Some(json);
                    }
                }
            })
            .await
            .expect("等待结构初始值超时");
            assert_eq!(
                first_payload.expect("初始值")["Name"],
                serde_json::json!("pid-1")
            );

            write_typed_value(
                &client,
                &pid,
                r#"{"Kp":3.0,"Ki":0.3,"Enabled":true,"Name":"pid-3","Mode":1,"Count":3,"ModeSwitch":1}"#,
            )
            .await
            .expect("写入结构点位失败");
            tokio::time::timeout(Duration::from_secs(10), async {
                loop {
                    let update = rx.recv().await.expect("订阅通道关闭");
                    if let Some(value) = update.value
                        && value.contains("pid-3")
                    {
                        break;
                    }
                }
            })
            .await
            .expect("等待结构订阅更新超时");
        })
        .await;

    let _ = tokio::time::timeout(Duration::from_secs(5), client.disconnect()).await;
    server.shutdown();
}

/// T1.2：路径解析主路径与 Browse 回退在真实地址空间中返回同一个唯一节点。
#[tokio::test]
async fn translate_and_browse_path_resolve_same_target() {
    let store = PointStore::new(64);
    let points: PointsConfig = toml::from_str(POINTS_TOML).unwrap();
    apply_points_store(&store, &points).unwrap();
    let server = start_server(&store);
    let client = wait_connectable(&server.endpoint()).await;
    let ns = resolve_namespace(&client, NAMESPACE_URI).await.unwrap();

    let translated =
        crate::client::browse::translate_path(&client, ns, &["Process", "Temperature"])
            .await
            .expect("TranslateBrowsePaths 调用失败");
    let browsed = crate::client::browse::browse_path(&client, ns, &["Process", "Temperature"])
        .await
        .expect("Browse 调用失败");
    let crate::client::browse::PathResolution::Found(translated_id) = translated else {
        panic!("TranslateBrowsePaths 应找到唯一目标: {translated:?}");
    };
    let crate::client::browse::PathResolution::Found(browsed_id) = browsed else {
        panic!("Browse 应找到唯一目标: {browsed:?}");
    };
    assert_eq!(translated_id, browsed_id);

    let missing = crate::client::browse::browse_path(&client, ns, &["Process", "Missing"])
        .await
        .expect("Browse 调用失败");
    assert!(matches!(
        missing,
        crate::client::browse::PathResolution::NotFound(_)
    ));

    client.disconnect().await;
    server.shutdown();
}

/// 工程量程（engineering_range → EURange）与写入限制（write_limits）分离映射：
/// - 只有 engineering_range 时按 AnalogItemType 建模并暴露 EURange，但不限制写入；
/// - 只有 write_limits 时不产生 EURange，保持 BaseDataVariableType，写入受该范围约束；
/// - 两者都存在时 EURange 只反映工程量程，写入只受 write_limits 约束；
/// - EUInformation 正确映射单位名、UNECE 编码与命名空间（无编码时命名空间为空）。
#[tokio::test]
async fn engineering_range_and_write_limits_are_mapped_separately() {
    const TOML: &str = r#"[[objects]]
id = "Process"
browse_name = "Process"
display_name = "Process"

[[points]]
id = "Temperature"
parent = "Process"
browse_name = "Temperature"
display_name = "Temperature"
io_type = "ai"
engineering_unit = "°C"
engineering_unit_id = 4408652
data_type = "double"
initial_value = 25.0
access = "read_write"

[points.engineering_range]
low = 0.0
high = 200.0

[points.write_limits]
min = 0.0
max = 150.0

[[points]]
id = "Flow"
parent = "Process"
browse_name = "Flow"
display_name = "Flow"
engineering_unit = "m³/h"
engineering_unit_id = 4738
data_type = "double"
initial_value = 50.0
access = "read_write"

[points.engineering_range]
low = 0.0
high = 500.0

[[points]]
id = "Count"
parent = "Process"
browse_name = "Count"
display_name = "Count"
data_type = "int32"
initial_value = 5
access = "read_write"

[points.write_limits]
min = 0.0
max = 100.0
"#;
    let store = PointStore::new(64);
    let points: PointsConfig = toml::from_str(TOML).expect("解析配置失败");
    comm_points::validate_points(&points).expect("配置校验失败");
    apply_points_store(&store, &points).expect("初始化 PointStore 失败");

    let server = start_server_with(&store, TOML);
    let client = wait_connectable(&server.endpoint()).await;
    let ns = resolve_namespace(&client, NAMESPACE_URI)
        .await
        .expect("解析命名空间失败");

    let type_definition = async |node_id: &ua::NodeId| {
        let browse = ua::BrowseDescription::default()
            .with_node_id(node_id)
            .with_reference_type_id(&ua::NodeId::ns0(UA_NS0ID_HASTYPEDEFINITION));
        let (references, _) = client.browse(&browse).await.expect("浏览类型定义失败");
        references
            .first()
            .expect("节点必须有类型定义")
            .node_id()
            .node_id()
            .clone()
    };
    let read_range = async |name: &str| {
        let eurange = ua::NodeId::string(ns, &format!("{name}.__meta.EURange"));
        let value = client
            .read_value(&eurange)
            .await
            .expect("读取 EURange 失败");
        let variant = value.value().expect("EURange 没有值");
        if let Some(range) = variant.to_scalar::<ua::Range>() {
            (range.low(), range.high())
        } else {
            let extension = variant
                .to_scalar::<ua::ExtensionObject>()
                .expect("EURange 应为 Range 或 ExtensionObject");
            let range = extension
                .decoded_content::<ua::Range>()
                .expect("EURange 应解码为 Range 结构");
            (range.low(), range.high())
        }
    };

    // Temperature：EURange 来自 engineering_range（0..200），不是 write_limits（0..150）。
    let temperature = ua::NodeId::string(ns, "Temperature");
    assert_eq!(
        type_definition(&temperature).await,
        ua::NodeId::ns0(UA_NS0ID_ANALOGITEMTYPE)
    );
    assert_eq!(read_range("Temperature").await, (0.0, 200.0));

    let units_node = ua::NodeId::string(ns, "Temperature.__meta.EngineeringUnits");
    let units_value = client
        .read_value(&units_node)
        .await
        .expect("读取 EngineeringUnits 失败");
    let info = units_value
        .value()
        .expect("EngineeringUnits 应有值")
        .to_scalar::<ua::EUInformation>()
        .expect("EngineeringUnits 应为 EUInformation 标量");
    assert_eq!(info.display_name().text().as_str(), Some("°C"));
    assert_eq!(info.unit_id().value(), 4408652);
    assert_eq!(
        info.namespace_uri().as_str(),
        Some("http://www.opcfoundation.org/UA/units/un/cefact")
    );

    // 写入限制：边界值 150 接受，150.1 越界，200（工程量程内、写入限制外）拒绝。
    write_typed_value(&client, &temperature, "150.0")
        .await
        .expect("150 为写入限制边界应允许");
    assert_eq!(
        store.get("Temperature").expect("点位存在").value,
        PointValue::Double(150.0)
    );
    assert!(
        write_typed_value(&client, &temperature, "150.1")
            .await
            .is_err(),
        "超过 write_limits 上限应拒绝"
    );
    assert!(
        write_typed_value(&client, &temperature, "200.0")
            .await
            .is_err(),
        "处于工程量程内但超过写入限制仍应拒绝"
    );
    assert!(
        write_typed_value(&client, &temperature, "-0.1")
            .await
            .is_err(),
        "低于 write_limits 下限应拒绝"
    );
    assert_eq!(
        store.get("Temperature").expect("点位存在").value,
        PointValue::Double(150.0),
        "被拒绝的写入不得改变 PointStore 中的值"
    );

    // Flow：只有工程量程，没有写入限制 → 写入 999 仍允许；单位映射正常。
    let flow = ua::NodeId::string(ns, "Flow");
    assert_eq!(
        type_definition(&flow).await,
        ua::NodeId::ns0(UA_NS0ID_ANALOGITEMTYPE)
    );
    assert_eq!(read_range("Flow").await, (0.0, 500.0));
    let flow_units = ua::NodeId::string(ns, "Flow.__meta.EngineeringUnits");
    let flow_info = client
        .read_value(&flow_units)
        .await
        .expect("读取 Flow 单位失败")
        .value()
        .expect("Flow 单位应有值")
        .to_scalar::<ua::EUInformation>()
        .expect("Flow 单位应为 EUInformation");
    assert_eq!(flow_info.unit_id().value(), 4738);
    write_typed_value(&client, &flow, "999.0")
        .await
        .expect("只有工程量程时不应限制写入");
    assert_eq!(
        store.get("Flow").expect("点位存在").value,
        PointValue::Double(999.0)
    );

    // Count：只有写入限制 → 无 EURange，保持 BaseDataVariableType；整数边界校验。
    let count = ua::NodeId::string(ns, "Count");
    assert_eq!(
        type_definition(&count).await,
        ua::NodeId::ns0(UA_NS0ID_BASEDATAVARIABLETYPE)
    );
    let count_range = ua::NodeId::string(ns, "Count.__meta.EURange");
    let count_range_value = client
        .read_value(&count_range)
        .await
        .expect("读取不存在节点的请求应返回 DataValue");
    assert!(
        count_range_value.value().is_none(),
        "只有 write_limits 的点位不应产生 EURange"
    );
    write_typed_value(&client, &count, "100")
        .await
        .expect("整数上限边界应允许");
    assert!(
        write_typed_value(&client, &count, "101").await.is_err(),
        "整数越界写入应拒绝"
    );
    assert!(
        write_typed_value(&client, &count, "-1").await.is_err(),
        "整数下界越界写入应拒绝"
    );
    assert_eq!(
        store.get("Count").expect("点位存在").value,
        PointValue::Int32(100)
    );

    let _ = tokio::time::timeout(Duration::from_secs(5), client.disconnect()).await;
    server.shutdown();
}
