//! 服务端内存历史 + 客户端 HistoryRead Raw 端到端测试。

use std::{
    collections::HashMap,
    time::{Duration, UNIX_EPOCH},
};

use comm_config::OpcuaConfig;
use comm_core::{PointQuality, PointStore, PointValue};
use comm_opcua::{
    client::{
        ClientHandle, HistoryAggregate, HistoryAggregateConfiguration, HistoryProcessedOptions,
        HistoryReadError, HistoryReadOptions, HistoryReadPage, HistoryUpdateError, NodeRef,
        clear_modified_history, continue_history_modified, continue_history_raw,
        delete_raw_modified_history, history_source_time, prepare_typed_write, read_access_level,
        read_historizing, read_history_at_time, read_history_modified, read_history_processed,
        read_history_raw, read_point_metadata, read_user_access_level, update_history_data,
        write_typed_value,
    },
    mapping::system_time_to_datetime,
    security::SecuritySettings,
    server::{start_server_instance, start_server_instance_in, sync_points_to_store},
};
use comm_points::PointsConfig;
use opcua::types::{
    ByteString, DataValue, HistoryUpdateType, PerformUpdateType, StatusCode, TimestampsToReturn,
    Variant, custom::DynamicStructure,
};
use std::time::SystemTime;
use tokio_util::sync::CancellationToken;

fn free_port() -> u16 {
    std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

fn test_config(port: u16) -> OpcuaConfig {
    OpcuaConfig {
        endpoint: format!("opc.tcp://127.0.0.1:{port}/opcua-lab"),
        application_uri: "urn:opcua-lab:history-test".to_owned(),
        namespace_uris: vec!["urn:opcua-lab:history".to_owned()],
        namespace_aliases: HashMap::new(),
        security_policy: "None".to_owned(),
        security_mode: "None".to_owned(),
        subscription: None,
        reliability: None,
        security: None,
        discovery: None,
        events: None,
        lds_server: None,
        mapping_cache_path: None,
    }
}

fn points_with_history(history_header: &str, points: &str) -> PointsConfig {
    let source = format!("{history_header}\n{points}");
    toml::from_str(&source).expect("history e2e config")
}

fn double_value(page: &HistoryReadPage) -> Vec<f64> {
    page.values
        .iter()
        .map(|value| match value.value.as_ref() {
            Some(Variant::Double(value)) => *value,
            other => panic!("预期 Double 历史值，实际 {other:?}"),
        })
        .collect()
}

async fn wait_for_history_len(
    client: &ClientHandle,
    node: &NodeRef,
    expected: usize,
) -> HistoryReadPage {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    loop {
        let page = read_history_raw(client, node.clone(), &HistoryReadOptions::default())
            .await
            .expect("read history");
        if page.values.len() == expected {
            return page;
        }
        if tokio::time::Instant::now() >= deadline {
            panic!(
                "历史样本数量未达到预期: expected={expected} actual={}",
                page.values.len()
            );
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

const POINTS: &str = r#"
[[objects]]
id = "Plant"
browse_name = "Plant"
display_name = "Plant"

[[points]]
id = "temp"
parent = "Plant"
browse_name = "Temp"
display_name = "Temp"
data_type = "double"
initial_value = 0.0
access = "read_write"

[[points]]
id = "pump"
parent = "Plant"
browse_name = "Pump"
display_name = "Pump"
data_type = "boolean"
initial_value = false
access = "read_only"

[[points]]
id = "nohist"
parent = "Plant"
browse_name = "NoHist"
display_name = "NoHist"
data_type = "double"
initial_value = 0.0
access = "read_only"
history = false
"#;

#[tokio::test]
async fn server_history_raw_read_timestamps_bounds_and_pagination() {
    let port = free_port();
    let config = test_config(port);
    let points = points_with_history("[history]\nenabled = true\ncapacity = 8\n", POINTS);
    let store = PointStore::new(64);
    sync_points_to_store(&store, &points).unwrap();
    let cancel = CancellationToken::new();
    let server = start_server_instance(&config, &points, store.clone(), cancel.child_token())
        .await
        .expect("start server");
    let security = SecuritySettings::from_config(&config).unwrap();
    let client = ClientHandle::connect(&config, &security)
        .await
        .expect("connect client");
    let ns = *server
        .shared()
        .namespaces
        .read()
        .unwrap()
        .get("urn:opcua-lab:history")
        .expect("namespace registered");
    let temp = NodeRef::string(ns, "temp");
    let nohist = NodeRef::string(ns, "nohist");

    // 节点属性：启用历史的点位带 HistoryRead 位；关闭历史的点位不带。
    let access = read_access_level(&client, temp.clone()).await.unwrap();
    let user_access = read_user_access_level(&client, temp.clone()).await.unwrap();
    assert_ne!(
        access & 0x04,
        0,
        "AccessLevel 应含 HistoryRead 位: {access:#x}"
    );
    assert_ne!(
        user_access & 0x04,
        0,
        "UserAccessLevel 应含 HistoryRead 位: {user_access:#x}"
    );
    let nohist_access = read_access_level(&client, nohist.clone()).await.unwrap();
    assert_eq!(nohist_access & 0x04, 0);

    let base = UNIX_EPOCH + Duration::from_secs(1_700_000_000);
    for (index, value) in [10.0, 20.0, 30.0, 40.0].into_iter().enumerate() {
        store
            .update_with_quality_at(
                "temp",
                PointValue::Double(value),
                PointQuality::Good,
                Some(base + Duration::from_secs(index as u64)),
            )
            .unwrap();
    }

    let page = wait_for_history_len(&client, &temp, 4).await;
    assert_eq!(double_value(&page), vec![10.0, 20.0, 30.0, 40.0]);
    for (index, value) in page.values.iter().enumerate() {
        assert_eq!(
            value.status.bits() & 0x0000_0403,
            0x0000_0400,
            "raw HistoryRead 应设置 DataValue/Raw 信息位: {:#010x}",
            value.status.bits()
        );
        assert_eq!(
            history_source_time(value),
            Some(base + Duration::from_secs(index as u64)),
            "第 {index} 条源时间戳"
        );
        assert!(
            value.server_timestamp.is_some(),
            "默认 Both 应返回服务端时间戳"
        );
    }

    // 源时间范围过滤（闭区间）。
    let range = HistoryReadOptions {
        start_time: Some(base + Duration::from_secs(1)),
        end_time: Some(base + Duration::from_secs(2)),
        ..HistoryReadOptions::default()
    };
    let page = read_history_raw(&client, temp.clone(), &range)
        .await
        .expect("range read");
    assert_eq!(double_value(&page), vec![20.0, 30.0]);
    assert!(page.continuation_point.is_none());

    // return_bounds：起止边界各补一条最近样本。
    let bounds = HistoryReadOptions {
        return_bounds: true,
        ..range.clone()
    };
    let page = read_history_raw(&client, temp.clone(), &bounds)
        .await
        .expect("bounds read");
    assert_eq!(double_value(&page), vec![10.0, 20.0, 30.0, 40.0]);

    // TimestampsToReturn::Server：不返回源时间戳。
    let server_ts = HistoryReadOptions {
        timestamps_to_return: TimestampsToReturn::Server,
        ..HistoryReadOptions::default()
    };
    let page = read_history_raw(&client, temp.clone(), &server_ts)
        .await
        .expect("server timestamps read");
    assert_eq!(page.values.len(), 4);
    assert!(
        page.values
            .iter()
            .all(|value| value.source_timestamp.is_none())
    );
    assert!(
        page.values
            .iter()
            .all(|value| value.server_timestamp.is_some())
    );

    // 分页：每页 2 条，使用 continuation_point 连续读取。
    let paged = HistoryReadOptions {
        num_values_per_node: 2,
        ..HistoryReadOptions::default()
    };
    let first = read_history_raw(&client, temp.clone(), &paged)
        .await
        .expect("first page");
    assert_eq!(double_value(&first), vec![10.0, 20.0]);
    let token = first
        .continuation_point
        .clone()
        .expect("first page continuation point");
    let second = continue_history_raw(&client, temp.clone(), &paged, token)
        .await
        .expect("second page");
    assert_eq!(double_value(&second), vec![30.0, 40.0]);
    assert!(second.continuation_point.is_none());

    // 非法延续点由服务端拒绝。
    let error = read_history_raw(&client, temp.clone(), &HistoryReadOptions::default()).await;
    assert!(error.is_ok());
    let invalid = continue_history_raw(
        &client,
        temp.clone(),
        &paged,
        ByteString::from(vec![0xde, 0xad, 0xbe, 0xef]),
    )
    .await
    .expect_err("invalid continuation point");
    match invalid {
        HistoryReadError::Rejected { status_name, .. } => {
            assert!(
                status_name.starts_with("BadContinuationPointInvalid"),
                "{status_name}"
            );
        }
        other => panic!("预期 BadContinuationPointInvalid，实际 {other}"),
    }

    client.disconnect().await.expect("disconnect");
    server.shutdown().await.expect("server shutdown");
}

#[tokio::test]
async fn server_history_applies_sampling_interval_deadband_and_disabled_flag() {
    let port = free_port();
    let config = test_config(port);
    let points = points_with_history(
        "[history]\nenabled = true\ncapacity = 16\nsample_interval_ms = 1000\n",
        r#"
[[objects]]
id = "Plant"
browse_name = "Plant"
display_name = "Plant"

[[points]]
id = "sampled"
parent = "Plant"
browse_name = "Sampled"
display_name = "Sampled"
data_type = "double"
initial_value = 0.0
access = "read_only"

[[points]]
id = "dead"
parent = "Plant"
browse_name = "Dead"
display_name = "Dead"
data_type = "double"
initial_value = 0.0
access = "read_only"
deadband = 1.0

[[points]]
id = "off"
parent = "Plant"
browse_name = "Off"
display_name = "Off"
data_type = "double"
initial_value = 0.0
access = "read_only"
history = false
"#,
    );
    let store = PointStore::new(64);
    sync_points_to_store(&store, &points).unwrap();
    let cancel = CancellationToken::new();
    let server = start_server_instance(&config, &points, store.clone(), cancel.child_token())
        .await
        .expect("start server");
    let security = SecuritySettings::from_config(&config).unwrap();
    let client = ClientHandle::connect(&config, &security)
        .await
        .expect("connect client");
    let ns = *server
        .shared()
        .namespaces
        .read()
        .unwrap()
        .get("urn:opcua-lab:history")
        .expect("namespace registered");
    let sampled = NodeRef::string(ns, "sampled");
    let dead = NodeRef::string(ns, "dead");
    let off = NodeRef::string(ns, "off");

    let base = UNIX_EPOCH + Duration::from_secs(1_700_100_000);
    for (offset_ms, value) in [(0u64, 1.0), (500, 2.0), (1000, 3.0)] {
        store
            .update_with_quality_at(
                "sampled",
                PointValue::Double(value),
                PointQuality::Good,
                Some(base + Duration::from_millis(offset_ms)),
            )
            .unwrap();
    }
    for (offset_ms, value) in [(0u64, 100.0), (2000, 100.5), (4000, 102.0)] {
        store
            .update_with_quality_at(
                "dead",
                PointValue::Double(value),
                PointQuality::Good,
                Some(base + Duration::from_millis(offset_ms)),
            )
            .unwrap();
    }
    store
        .update_with_quality_at(
            "off",
            PointValue::Double(1.0),
            PointQuality::Good,
            Some(base),
        )
        .unwrap();

    let sampled_page = wait_for_history_len(&client, &sampled, 2).await;
    let dead_page = wait_for_history_len(&client, &dead, 2).await;
    assert_eq!(
        double_value(&sampled_page),
        vec![1.0, 3.0],
        "500ms 样本应被采样间隔过滤"
    );
    assert_eq!(
        double_value(&dead_page),
        vec![100.0, 102.0],
        "100.5 应被死区过滤"
    );

    // 关闭历史的点位即使在 store 中更新了，也不暴露历史读取。
    assert_eq!(
        read_access_level(&client, off.clone()).await.unwrap() & 0x04,
        0
    );
    let error = read_history_raw(&client, off, &HistoryReadOptions::default())
        .await
        .expect_err("history disabled point");
    match error {
        HistoryReadError::Rejected { status_name, .. } => {
            assert!(
                status_name.starts_with("BadUserAccessDenied")
                    || status_name.starts_with("BadHistoryOperationUnsupported"),
                "{status_name}"
            );
        }
        other => panic!("预期历史读取被拒绝，实际 {other}"),
    }

    client.disconnect().await.expect("disconnect");
    server.shutdown().await.expect("server shutdown");
}

#[tokio::test]
async fn server_history_global_disabled_does_not_mark_historizing() {
    let port = free_port();
    let config = test_config(port);
    let points = points_with_history("[history]\nenabled = false\n", POINTS);
    let store = PointStore::new(64);
    sync_points_to_store(&store, &points).unwrap();
    let cancel = CancellationToken::new();
    let server = start_server_instance(&config, &points, store, cancel.child_token())
        .await
        .expect("start server");
    let security = SecuritySettings::from_config(&config).unwrap();
    let client = ClientHandle::connect(&config, &security)
        .await
        .expect("connect client");
    let ns = *server
        .shared()
        .namespaces
        .read()
        .unwrap()
        .get("urn:opcua-lab:history")
        .expect("namespace registered");
    let temp = NodeRef::string(ns, "temp");
    assert_eq!(
        read_access_level(&client, temp.clone()).await.unwrap() & 0x04,
        0
    );
    let error = read_history_raw(&client, temp, &HistoryReadOptions::default())
        .await
        .expect_err("history globally disabled");
    assert!(matches!(error, HistoryReadError::Rejected { .. }));
    client.disconnect().await.expect("disconnect");
    server.shutdown().await.expect("server shutdown");
}

fn history_dv(timestamp: SystemTime, value: Variant) -> DataValue {
    DataValue {
        value: Some(value),
        status: Some(StatusCode::Good),
        source_timestamp: Some(system_time_to_datetime(timestamp)),
        ..Default::default()
    }
}

fn history_dv_with_status(timestamp: SystemTime, value: Variant, status: StatusCode) -> DataValue {
    DataValue {
        status: Some(status),
        ..history_dv(timestamp, value)
    }
}

#[tokio::test]
async fn server_history_update_data_and_delete_raw() {
    let port = free_port();
    let config = test_config(port);
    let points = points_with_history("[history]\nenabled = true\ncapacity = 8\n", POINTS);
    let store = PointStore::new(64);
    sync_points_to_store(&store, &points).unwrap();
    let cancel = CancellationToken::new();
    let server = start_server_instance(&config, &points, store, cancel.child_token())
        .await
        .expect("start server");
    let security = SecuritySettings::from_config(&config).unwrap();
    let client = ClientHandle::connect(&config, &security)
        .await
        .expect("connect client");
    let ns = *server
        .shared()
        .namespaces
        .read()
        .unwrap()
        .get("urn:opcua-lab:history")
        .expect("namespace registered");
    let temp = NodeRef::string(ns, "temp");
    let nohist = NodeRef::string(ns, "nohist");
    let base = UNIX_EPOCH + Duration::from_secs(1_700_200_000);
    let at = |secs: u64| base + Duration::from_secs(secs);

    assert_ne!(
        read_access_level(&client, temp.clone()).await.unwrap() & 0x08,
        0,
        "AccessLevel 应含 HistoryWrite 位"
    );
    assert_ne!(
        read_user_access_level(&client, temp.clone()).await.unwrap() & 0x08,
        0,
        "UserAccessLevel 应含 HistoryWrite 位"
    );
    assert_eq!(
        read_access_level(&client, nohist.clone()).await.unwrap() & 0x08,
        0
    );

    // Insert：写入两条。
    let outcome = update_history_data(
        &client,
        temp.clone(),
        PerformUpdateType::Insert,
        vec![
            history_dv(at(0), Variant::Double(11.0)),
            history_dv(at(1), Variant::Double(22.0)),
        ],
    )
    .await
    .expect("insert history");
    assert_eq!(outcome.status, StatusCode::Good);
    assert_eq!(
        outcome.operation_results,
        vec![StatusCode::Good, StatusCode::Good]
    );
    let page = wait_for_history_len(&client, &temp, 2).await;
    assert_eq!(double_value(&page), vec![11.0, 22.0]);

    // Insert 重复时间戳返回 BadEntryExists，新时间戳成功。
    let outcome = update_history_data(
        &client,
        temp.clone(),
        PerformUpdateType::Insert,
        vec![
            history_dv(at(1), Variant::Double(99.0)),
            history_dv(at(2), Variant::Double(33.0)),
        ],
    )
    .await
    .expect("insert duplicate");
    assert_eq!(
        outcome.operation_results,
        vec![StatusCode::BadEntryExists, StatusCode::Good]
    );
    let page = read_history_raw(&client, temp.clone(), &HistoryReadOptions::default())
        .await
        .unwrap();
    assert_eq!(double_value(&page), vec![11.0, 22.0, 33.0]);

    // Replace：缺失返回 BadNoEntryExists，已存在替换。
    let outcome = update_history_data(
        &client,
        temp.clone(),
        PerformUpdateType::Replace,
        vec![
            history_dv(at(5), Variant::Double(1.0)),
            history_dv(at(1), Variant::Double(25.0)),
        ],
    )
    .await
    .expect("replace history");
    assert_eq!(
        outcome.operation_results,
        vec![StatusCode::BadNoEntryExists, StatusCode::Good]
    );

    // Update：存在则替换，不存在则插入。
    let outcome = update_history_data(
        &client,
        temp.clone(),
        PerformUpdateType::Update,
        vec![
            history_dv(at(0), Variant::Double(15.0)),
            history_dv(at(3), Variant::Double(44.0)),
        ],
    )
    .await
    .expect("update history");
    assert_eq!(
        outcome.operation_results,
        vec![StatusCode::Good, StatusCode::Good]
    );
    let page = read_history_raw(&client, temp.clone(), &HistoryReadOptions::default())
        .await
        .unwrap();
    assert_eq!(double_value(&page), vec![15.0, 25.0, 33.0, 44.0]);

    // 逐条校验：类型不符/非有限值/缺源时间戳被拒绝，合法值仍写入。
    let mut missing_ts = history_dv(at(4), Variant::Double(1.0));
    missing_ts.source_timestamp = None;
    let outcome = update_history_data(
        &client,
        temp.clone(),
        PerformUpdateType::Insert,
        vec![
            history_dv(at(4), Variant::String("bad".into())),
            history_dv(at(4), Variant::Double(f64::NAN)),
            missing_ts,
            history_dv(at(4), Variant::Double(55.0)),
        ],
    )
    .await
    .expect("validation update");
    assert_eq!(
        outcome.operation_results,
        vec![
            StatusCode::BadTypeMismatch,
            StatusCode::BadInvalidArgument,
            StatusCode::BadInvalidArgument,
            StatusCode::Good
        ]
    );
    let page = read_history_raw(&client, temp.clone(), &HistoryReadOptions::default())
        .await
        .unwrap();
    assert_eq!(double_value(&page), vec![15.0, 25.0, 33.0, 44.0, 55.0]);

    // Remove：按源时间戳删除；缺失返回 BadNoEntryExists。
    let remove_ts = DataValue {
        source_timestamp: Some(system_time_to_datetime(at(4))),
        ..Default::default()
    };
    let outcome = update_history_data(
        &client,
        temp.clone(),
        PerformUpdateType::Remove,
        vec![remove_ts, history_dv(at(9), Variant::Double(0.0))],
    )
    .await
    .expect("remove history");
    assert_eq!(
        outcome.operation_results,
        vec![StatusCode::Good, StatusCode::BadNoEntryExists]
    );
    let page = read_history_raw(&client, temp.clone(), &HistoryReadOptions::default())
        .await
        .unwrap();
    assert_eq!(double_value(&page), vec![15.0, 25.0, 33.0, 44.0]);

    // deleteRawModified：闭区间删除，空范围再次删除仍成功。
    let outcome = delete_raw_modified_history(&client, temp.clone(), at(1), at(2))
        .await
        .expect("delete raw range");
    assert_eq!(outcome.status, StatusCode::Good);
    let page = read_history_raw(&client, temp.clone(), &HistoryReadOptions::default())
        .await
        .unwrap();
    assert_eq!(double_value(&page), vec![15.0, 44.0]);

    let error = delete_raw_modified_history(&client, temp.clone(), at(5), at(1))
        .await
        .expect_err("invalid delete range");
    assert!(matches!(error, HistoryUpdateError::Rejected { .. }));

    let empty = delete_raw_modified_history(&client, temp.clone(), at(1), at(2))
        .await
        .expect("empty delete");
    assert_eq!(empty.status, StatusCode::Good);

    // 未启用历史的点位拒绝历史写入。
    let error = update_history_data(
        &client,
        nohist,
        PerformUpdateType::Insert,
        vec![history_dv(at(0), Variant::Double(1.0))],
    )
    .await
    .expect_err("history disabled point update");
    assert!(matches!(error, HistoryUpdateError::Rejected { .. }));

    client.disconnect().await.expect("disconnect");
    server.shutdown().await.expect("server shutdown");
}

#[tokio::test]
async fn server_history_read_at_time() {
    let port = free_port();
    let config = test_config(port);
    let points = points_with_history("[history]\nenabled = true\ncapacity = 8\n", POINTS);
    let store = PointStore::new(64);
    sync_points_to_store(&store, &points).unwrap();
    let cancel = CancellationToken::new();
    let server = start_server_instance(&config, &points, store, cancel.child_token())
        .await
        .expect("start server");
    let security = SecuritySettings::from_config(&config).unwrap();
    let client = ClientHandle::connect(&config, &security)
        .await
        .expect("connect client");
    let ns = *server
        .shared()
        .namespaces
        .read()
        .unwrap()
        .get("urn:opcua-lab:history")
        .expect("namespace registered");
    let temp = NodeRef::string(ns, "temp");
    let base = UNIX_EPOCH + Duration::from_secs(1_700_300_000);
    let at = |secs: u64| base + Duration::from_secs(secs);
    let outcome = update_history_data(
        &client,
        temp.clone(),
        PerformUpdateType::Insert,
        vec![
            history_dv(at(0), Variant::Double(10.0)),
            history_dv(at(2), Variant::Double(20.0)),
        ],
    )
    .await
    .expect("insert history");
    assert_eq!(
        outcome.operation_results,
        vec![StatusCode::Good, StatusCode::Good]
    );

    let before = at(0) - Duration::from_secs(1);
    let request = [before, at(1), at(2), at(3)];
    let page = read_history_at_time(
        &client,
        temp.clone(),
        &request,
        false,
        TimestampsToReturn::Both,
    )
    .await
    .expect("read at time");
    assert_eq!(page.values.len(), 4);
    assert_eq!(page.values[0].status, StatusCode::BadNoData);
    assert!(page.values[0].value.is_none());
    assert_eq!(
        page.values[1].status.bits() & 0x0000_0403,
        0x0000_0402,
        "插值时刻应设置 DataValue/Interpolated 信息位"
    );
    assert_eq!(
        page.values[2].status.bits() & 0x0000_0403,
        0x0000_0400,
        "精确命中样本应设置 DataValue/Raw 信息位"
    );
    assert_eq!(
        page.values[3].status.bits() & 0x0000_0403,
        0x0000_0402,
        "保持值时刻应设置 DataValue/Interpolated 信息位"
    );
    let mut numbers = Vec::new();
    for value in &page.values[1..] {
        match value.value.as_ref() {
            Some(Variant::Double(number)) => numbers.push(*number),
            other => panic!("预期 Double，实际 {other:?}"),
        }
    }
    assert_eq!(numbers, vec![15.0, 20.0, 20.0]);
    assert_eq!(history_source_time(&page.values[1]), Some(at(1)));
    assert_eq!(history_source_time(&page.values[2]), Some(at(2)));

    let simple = read_history_at_time(
        &client,
        temp.clone(),
        &request,
        true,
        TimestampsToReturn::Both,
    )
    .await
    .expect("simple bounds read at time");
    match simple.values[1].value.as_ref() {
        Some(Variant::Double(number)) => assert_eq!(*number, 10.0),
        other => panic!("预期保持值 10.0，实际 {other:?}"),
    }
    assert_eq!(simple.values[0].status, StatusCode::BadNoData);
    assert_eq!(simple.values[0].status, StatusCode::BadNoData);
    assert_eq!(
        simple.values[1].status.bits() & 0x0000_0403,
        0x0000_0402,
        "useSimpleBounds 保持值应设置 DataValue/Interpolated 信息位"
    );

    client.disconnect().await.expect("disconnect");
    server.shutdown().await.expect("server shutdown");
}

#[tokio::test]
async fn server_history_read_modified_and_clear_modified() {
    let port = free_port();
    let config = test_config(port);
    let points = points_with_history("[history]\nenabled = true\ncapacity = 8\n", POINTS);
    let store = PointStore::new(64);
    sync_points_to_store(&store, &points).unwrap();
    let cancel = CancellationToken::new();
    let server = start_server_instance(&config, &points, store, cancel.child_token())
        .await
        .expect("start server");
    let security = SecuritySettings::from_config(&config).unwrap();
    let client = ClientHandle::connect(&config, &security)
        .await
        .expect("connect client");
    let ns = *server
        .shared()
        .namespaces
        .read()
        .unwrap()
        .get("urn:opcua-lab:history")
        .expect("namespace registered");
    let temp = NodeRef::string(ns, "temp");
    let base = UNIX_EPOCH + Duration::from_secs(1_700_400_000);
    let at = |secs: u64| base + Duration::from_secs(secs);

    update_history_data(
        &client,
        temp.clone(),
        PerformUpdateType::Insert,
        vec![
            history_dv(at(0), Variant::Double(10.0)),
            history_dv(at(1), Variant::Double(20.0)),
        ],
    )
    .await
    .expect("insert history");
    update_history_data(
        &client,
        temp.clone(),
        PerformUpdateType::Replace,
        vec![history_dv(at(1), Variant::Double(25.0))],
    )
    .await
    .expect("replace history");
    update_history_data(
        &client,
        temp.clone(),
        PerformUpdateType::Update,
        vec![history_dv(at(2), Variant::Double(30.0))],
    )
    .await
    .expect("update history");

    // 分页读取修改历史。
    let options = HistoryReadOptions {
        num_values_per_node: 2,
        ..HistoryReadOptions::default()
    };
    let first = read_history_modified(&client, temp.clone(), &options)
        .await
        .expect("read modified page 1");
    assert_eq!(first.values.len(), 2);
    assert_eq!(
        first
            .values
            .iter()
            .map(|value| value.modification.update_type)
            .collect::<Vec<_>>(),
        vec![HistoryUpdateType::Insert, HistoryUpdateType::Replace]
    );
    assert!(
        first
            .values
            .iter()
            .all(|value| value.modification.user_name.is_none())
    );
    assert!(
        first
            .values
            .iter()
            .all(|value| { value.value.status.bits() & 0x0000_0403 == 0x0000_0400 }),
        "readModified 应设置 DataValue/Raw 信息位"
    );
    let continuation = first.continuation_point.expect("next continuation point");
    let second = continue_history_modified(&client, temp.clone(), &options, continuation)
        .await
        .expect("read modified page 2");
    assert_eq!(second.values.len(), 1);
    assert_eq!(
        second.values[0].modification.update_type,
        HistoryUpdateType::Update
    );
    assert!(second.continuation_point.is_none());

    // 清除 [t0,t1] 的修改元信息：raw 样本仍保留，modified 只剩 t2。
    let outcome = clear_modified_history(&client, temp.clone(), at(0), at(1))
        .await
        .expect("clear modified");
    assert_eq!(outcome.status, StatusCode::Good);
    let raw = read_history_raw(&client, temp.clone(), &HistoryReadOptions::default())
        .await
        .unwrap();
    assert_eq!(double_value(&raw), vec![10.0, 25.0, 30.0]);
    let modified = read_history_modified(&client, temp.clone(), &HistoryReadOptions::default())
        .await
        .unwrap();
    assert_eq!(modified.values.len(), 1);
    assert_eq!(
        modified.values[0].modification.update_type,
        HistoryUpdateType::Update
    );
    match modified.values[0].value.value.as_ref() {
        Some(Variant::Double(number)) => assert_eq!(*number, 30.0),
        other => panic!("预期 Double，实际 {other:?}"),
    }

    client.disconnect().await.expect("disconnect");
    server.shutdown().await.expect("server shutdown");
}

#[tokio::test]
async fn server_history_read_processed_aggregates_and_pagination() {
    let port = free_port();
    let config = test_config(port);
    let points = points_with_history("[history]\nenabled = true\ncapacity = 16\n", POINTS);
    let store = PointStore::new(64);
    sync_points_to_store(&store, &points).unwrap();
    let cancel = CancellationToken::new();
    let server = start_server_instance(&config, &points, store, cancel.child_token())
        .await
        .expect("start server");
    let security = SecuritySettings::from_config(&config).unwrap();
    let client = ClientHandle::connect(&config, &security)
        .await
        .expect("connect client");
    let ns = *server
        .shared()
        .namespaces
        .read()
        .unwrap()
        .get("urn:opcua-lab:history")
        .expect("namespace registered");
    let temp = NodeRef::string(ns, "temp");
    let base = UNIX_EPOCH + Duration::from_secs(1_700_500_000);
    let at = |secs: u64| base + Duration::from_secs(secs);
    update_history_data(
        &client,
        temp.clone(),
        PerformUpdateType::Insert,
        vec![
            history_dv(at(0), Variant::Double(1.0)),
            history_dv(at(1), Variant::Double(2.0)),
            history_dv(at(2), Variant::Double(3.0)),
            history_dv(at(3), Variant::Double(4.0)),
        ],
    )
    .await
    .expect("insert history");

    let options = |aggregate, interval_ms| HistoryProcessedOptions {
        start_time: at(0),
        end_time: at(120),
        processing_interval_ms: interval_ms,
        aggregate,
        timestamps_to_return: TimestampsToReturn::Both,
        aggregate_configuration: HistoryAggregateConfiguration::default(),
    };
    let average = read_history_processed(
        &client,
        temp.clone(),
        &options(HistoryAggregate::Average, 120_000.0),
    )
    .await
    .expect("average");
    assert_eq!(average.values.len(), 1);
    assert_eq!(
        average.values[0].status.bits() & 0x0000_0403,
        0x0000_0401,
        "聚合结果应设置 DataValue/Calculated 信息位"
    );
    match average.values[0].value.as_ref() {
        Some(Variant::Double(value)) => assert!((value - 2.5).abs() < 1e-9),
        other => panic!("预期 Double，实际 {other:?}"),
    }
    let minimum = read_history_processed(
        &client,
        temp.clone(),
        &options(HistoryAggregate::Minimum, 120_000.0),
    )
    .await
    .expect("minimum");
    match minimum.values[0].value.as_ref() {
        Some(Variant::Double(value)) => assert_eq!(*value, 1.0),
        other => panic!("预期 Double，实际 {other:?}"),
    }
    let maximum = read_history_processed(
        &client,
        temp.clone(),
        &options(HistoryAggregate::Maximum, 120_000.0),
    )
    .await
    .expect("maximum");
    match maximum.values[0].value.as_ref() {
        Some(Variant::Double(value)) => assert_eq!(*value, 4.0),
        other => panic!("预期 Double，实际 {other:?}"),
    }
    let count = read_history_processed(
        &client,
        temp.clone(),
        &options(HistoryAggregate::Count, 120_000.0),
    )
    .await
    .expect("count");
    match count.values[0].value.as_ref() {
        Some(Variant::UInt32(value)) => assert_eq!(*value, 4),
        other => panic!("预期 UInt32，实际 {other:?}"),
    }
    let annotation_count = read_history_processed(
        &client,
        temp.clone(),
        &options(HistoryAggregate::AnnotationCount, 40_000.0),
    )
    .await
    .expect("annotation count");
    assert_eq!(annotation_count.values.len(), 3);
    for (index, value) in annotation_count.values.iter().enumerate() {
        assert_eq!(
            value.value,
            Some(Variant::UInt32(0)),
            "annotation count[{index}]"
        );
        assert_eq!(value.status.bits() & 0x0000_0403, 0x0000_0401);
        assert_eq!(
            value.source_timestamp,
            Some(system_time_to_datetime(at(index as u64 * 40)))
        );
    }
    for (aggregate, expected, label) in [
        (HistoryAggregate::Interpolative, 1.0, "interpolative"),
        (HistoryAggregate::Range, 3.0, "range"),
        (HistoryAggregate::Delta, 3.0, "delta"),
        (HistoryAggregate::Total, 474.0, "total"),
        (HistoryAggregate::TimeAverage2, 3.95, "time_average2"),
        (HistoryAggregate::Total2, 474.0, "total2"),
        (HistoryAggregate::DurationGood, 120_000.0, "duration_good"),
        (HistoryAggregate::DurationBad, 0.0, "duration_bad"),
        (HistoryAggregate::PercentGood, 100.0, "percent_good"),
        (HistoryAggregate::PercentBad, 0.0, "percent_bad"),
        (HistoryAggregate::Start, 1.0, "start"),
        (HistoryAggregate::End, 4.0, "end"),
        (HistoryAggregate::StartBound, 1.0, "start_bound"),
        (HistoryAggregate::EndBound, 4.0, "end_bound"),
        (HistoryAggregate::DeltaBounds, 3.0, "delta_bounds"),
        (HistoryAggregate::Minimum2, 1.0, "minimum2"),
        (HistoryAggregate::Maximum2, 4.0, "maximum2"),
        (HistoryAggregate::Range2, 3.0, "range2"),
        (
            HistoryAggregate::StandardDeviationSample,
            (5.0_f64 / 3.0).sqrt(),
            "std_sample",
        ),
        (
            HistoryAggregate::VarianceSample,
            5.0 / 3.0,
            "variance_sample",
        ),
        (
            HistoryAggregate::StandardDeviationPopulation,
            1.25_f64.sqrt(),
            "std_population",
        ),
        (
            HistoryAggregate::VariancePopulation,
            1.25,
            "variance_population",
        ),
    ] {
        let page = read_history_processed(&client, temp.clone(), &options(aggregate, 120_000.0))
            .await
            .unwrap_or_else(|error| panic!("{label} 失败: {error}"));
        assert_eq!(page.values.len(), 1, "{label}");
        assert_eq!(
            page.values[0].status.bits() & 0x0000_0403,
            0x0000_0401,
            "{label} 应设置 DataValue/Calculated 信息位"
        );
        match page.values[0].value.as_ref() {
            Some(Variant::Double(value)) => {
                assert!(
                    (value - expected).abs() < 1e-9,
                    "{label}: {value} != {expected}"
                )
            }
            other => panic!("{label} 预期 Double，实际 {other:?}"),
        }
    }

    for (aggregate, expected_secs, label) in [
        (HistoryAggregate::Start, 0, "start"),
        (HistoryAggregate::End, 3, "end"),
    ] {
        let page = read_history_processed(&client, temp.clone(), &options(aggregate, 120_000.0))
            .await
            .unwrap_or_else(|error| panic!("{label} 失败: {error}"));
        assert_eq!(
            page.values[0].source_timestamp,
            Some(system_time_to_datetime(at(expected_secs))),
            "{label} 应使用实际样本时间戳"
        );
    }
    for (aggregate, label) in [
        (HistoryAggregate::StartBound, "start_bound"),
        (HistoryAggregate::EndBound, "end_bound"),
        (HistoryAggregate::DeltaBounds, "delta_bounds"),
    ] {
        let page = read_history_processed(&client, temp.clone(), &options(aggregate, 120_000.0))
            .await
            .unwrap_or_else(|error| panic!("{label} 失败: {error}"));
        assert_eq!(
            page.values[0].source_timestamp,
            Some(system_time_to_datetime(at(0))),
            "{label} 应使用区间起点时间戳"
        );
    }

    for (aggregate, expected_secs, label) in [
        (
            HistoryAggregate::MinimumActualTime2,
            0,
            "minimum_actual_time2",
        ),
        (
            HistoryAggregate::MaximumActualTime2,
            3,
            "maximum_actual_time2",
        ),
    ] {
        let page = read_history_processed(&client, temp.clone(), &options(aggregate, 120_000.0))
            .await
            .unwrap_or_else(|error| panic!("{label} 失败: {error}"));
        assert_eq!(
            page.values[0].source_timestamp,
            Some(system_time_to_datetime(at(expected_secs))),
            "{label} 应使用极值实际样本时间戳"
        );
    }

    let minimum_actual = read_history_processed(
        &client,
        temp.clone(),
        &options(HistoryAggregate::MinimumActualTime, 120_000.0),
    )
    .await
    .expect("minimum actual time");
    assert_eq!(minimum_actual.values.len(), 1);
    match minimum_actual.values[0].value.as_ref() {
        Some(Variant::Double(value)) => assert_eq!(*value, 1.0),
        other => panic!("预期 Double，实际 {other:?}"),
    }
    assert_eq!(
        minimum_actual.values[0].source_timestamp,
        Some(system_time_to_datetime(at(0)))
    );
    let maximum_actual = read_history_processed(
        &client,
        temp.clone(),
        &options(HistoryAggregate::MaximumActualTime, 120_000.0),
    )
    .await
    .expect("maximum actual time");
    match maximum_actual.values[0].value.as_ref() {
        Some(Variant::Double(value)) => assert_eq!(*value, 4.0),
        other => panic!("预期 Double，实际 {other:?}"),
    }
    assert_eq!(
        maximum_actual.values[0].source_timestamp,
        Some(system_time_to_datetime(at(3)))
    );
    let worst = read_history_processed(
        &client,
        temp.clone(),
        &options(HistoryAggregate::WorstQuality, 120_000.0),
    )
    .await
    .expect("worst quality");
    assert_eq!(worst.values.len(), 1);
    match worst.values[0].value.as_ref() {
        Some(Variant::StatusCode(status)) => assert_eq!(*status, StatusCode::Good),
        other => panic!("预期 StatusCode，实际 {other:?}"),
    }
    assert_eq!(worst.values[0].status.bits() & 0x0000_0403, 0x0000_0401);
    let worst2 = read_history_processed(
        &client,
        temp.clone(),
        &options(HistoryAggregate::WorstQuality2, 120_000.0),
    )
    .await
    .expect("worst quality 2");
    assert_eq!(worst2.values.len(), 1);
    match worst2.values[0].value.as_ref() {
        Some(Variant::StatusCode(status)) => assert_eq!(*status, StatusCode::Good),
        other => panic!("预期 StatusCode，实际 {other:?}"),
    }
    assert_eq!(worst2.values[0].status.bits() & 0x0000_0403, 0x0000_0401);

    // 布尔点位状态聚合：区间前 false 保持，区间内 false -> true -> false。
    let pump = NodeRef::string(ns, "pump");
    update_history_data(
        &client,
        pump.clone(),
        PerformUpdateType::Insert,
        vec![
            history_dv(at(0), Variant::Boolean(false)),
            history_dv(at(10), Variant::Boolean(false)),
            history_dv(at(20), Variant::Boolean(true)),
            history_dv(at(30), Variant::Boolean(true)),
            history_dv(at(40), Variant::Boolean(false)),
        ],
    )
    .await
    .expect("insert pump history");
    let state_options = |aggregate| HistoryProcessedOptions {
        start_time: at(10),
        end_time: at(50),
        processing_interval_ms: 40_000.0,
        aggregate,
        timestamps_to_return: TimestampsToReturn::Both,
        aggregate_configuration: HistoryAggregateConfiguration::default(),
    };
    let transitions = read_history_processed(
        &client,
        pump.clone(),
        &state_options(HistoryAggregate::NumberOfTransitions),
    )
    .await
    .expect("number of transitions");
    assert_eq!(transitions.values.len(), 1);
    match transitions.values[0].value.as_ref() {
        Some(Variant::Int32(value)) => assert_eq!(*value, 2),
        other => panic!("预期 Int32，实际 {other:?}"),
    }
    assert_eq!(
        transitions.values[0].status.bits() & 0x0000_0403,
        0x0000_0401
    );
    for (aggregate, expected, label) in [
        (
            HistoryAggregate::DurationInStateZero,
            20_000.0,
            "duration_zero",
        ),
        (
            HistoryAggregate::DurationInStateNonZero,
            20_000.0,
            "duration_nonzero",
        ),
    ] {
        let page = read_history_processed(&client, pump.clone(), &state_options(aggregate))
            .await
            .unwrap_or_else(|error| panic!("{label} 失败: {error}"));
        assert_eq!(page.values.len(), 1, "{label}");
        match page.values[0].value.as_ref() {
            Some(Variant::Double(value)) => assert!((value - expected).abs() < 1e-6),
            other => panic!("{label} 预期 Double，实际 {other:?}"),
        }
        assert_eq!(page.values[0].status.bits() & 0x0000_0403, 0x0000_0401);
    }

    // 单样本 + 1ms 桶 + TimeAverage：1005 个结果，客户端自动跟随 continuation point。
    let single_port = free_port();
    let single_config = test_config(single_port);
    let single_store = PointStore::new(64);
    sync_points_to_store(&single_store, &points).unwrap();
    let single_cancel = CancellationToken::new();
    let single_server = start_server_instance(
        &single_config,
        &points,
        single_store,
        single_cancel.child_token(),
    )
    .await
    .expect("start single server");
    let single_security = SecuritySettings::from_config(&single_config).unwrap();
    let single_client = ClientHandle::connect(&single_config, &single_security)
        .await
        .expect("connect single client");
    let single_ns = *single_server
        .shared()
        .namespaces
        .read()
        .unwrap()
        .get("urn:opcua-lab:history")
        .expect("namespace registered");
    let single_temp = NodeRef::string(single_ns, "temp");
    update_history_data(
        &single_client,
        single_temp.clone(),
        PerformUpdateType::Insert,
        vec![history_dv(base, Variant::Double(7.0))],
    )
    .await
    .expect("insert single");
    let time_average = read_history_processed(
        &single_client,
        single_temp,
        &HistoryProcessedOptions {
            start_time: base,
            end_time: base + Duration::from_millis(1005),
            processing_interval_ms: 1.0,
            aggregate: HistoryAggregate::TimeAverage,
            timestamps_to_return: TimestampsToReturn::Both,
            aggregate_configuration: HistoryAggregateConfiguration::default(),
        },
    )
    .await
    .expect("time average");
    assert_eq!(time_average.values.len(), 1005);
    match time_average.values[0].value.as_ref() {
        Some(Variant::Double(value)) => assert!((value - 7.0).abs() < 1e-9),
        other => panic!("预期 Double，实际 {other:?}"),
    }
    single_client.disconnect().await.expect("disconnect");
    single_server.shutdown().await.expect("shutdown");

    client.disconnect().await.expect("disconnect");
    server.shutdown().await.expect("server shutdown");
}

#[tokio::test]
async fn history_sqlite_persists_across_server_restart() {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!(
        "opcua-lab-history-e2e-{}-{nanos}",
        std::process::id()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let points = points_with_history(
        "[history]\nenabled = true\ncapacity = 8\nsqlite_path = \"data/history.sqlite3\"\n",
        POINTS,
    );
    let base = UNIX_EPOCH + Duration::from_secs(1_700_800_000);
    let at = |secs: u64| base + Duration::from_secs(secs);

    let port1 = free_port();
    let config1 = test_config(port1);
    let store1 = PointStore::new(64);
    sync_points_to_store(&store1, &points).unwrap();
    let cancel1 = CancellationToken::new();
    let server1 = start_server_instance_in(&config1, &points, store1, cancel1.child_token(), &dir)
        .await
        .expect("start server 1");
    let security1 = SecuritySettings::from_config(&config1).unwrap();
    let client1 = ClientHandle::connect(&config1, &security1)
        .await
        .expect("connect client 1");
    let ns = *server1
        .shared()
        .namespaces
        .read()
        .unwrap()
        .get("urn:opcua-lab:history")
        .expect("namespace registered");
    let temp = NodeRef::string(ns, "temp");
    update_history_data(
        &client1,
        temp.clone(),
        PerformUpdateType::Insert,
        vec![
            history_dv(at(0), Variant::Double(11.0)),
            history_dv(at(1), Variant::Double(22.0)),
        ],
    )
    .await
    .expect("insert persisted history");
    client1.disconnect().await.expect("disconnect client 1");
    server1.shutdown().await.expect("shutdown server 1");

    let port2 = free_port();
    let config2 = test_config(port2);
    let store2 = PointStore::new(64);
    sync_points_to_store(&store2, &points).unwrap();
    let cancel2 = CancellationToken::new();
    let server2 = start_server_instance_in(&config2, &points, store2, cancel2.child_token(), &dir)
        .await
        .expect("start server 2");
    let security2 = SecuritySettings::from_config(&config2).unwrap();
    let client2 = ClientHandle::connect(&config2, &security2)
        .await
        .expect("connect client 2");
    let page = read_history_raw(&client2, temp, &HistoryReadOptions::default())
        .await
        .expect("read persisted history after restart");
    assert_eq!(double_value(&page), vec![11.0, 22.0]);
    let modified = read_history_modified(
        &client2,
        NodeRef::string(ns, "temp"),
        &HistoryReadOptions::default(),
    )
    .await
    .expect("read persisted modified history");
    assert_eq!(modified.values.len(), 2);
    assert!(
        modified
            .values
            .iter()
            .all(|value| value.modification.update_type == HistoryUpdateType::Insert)
    );
    client2.disconnect().await.expect("disconnect client 2");
    server2.shutdown().await.expect("shutdown server 2");
    let _ = std::fs::remove_dir_all(dir);
}

#[tokio::test]
async fn history_processed_aggregate_configuration_round_trips() {
    let port = free_port();
    let config = test_config(port);
    let points = points_with_history(
        "[history]
enabled = true
capacity = 32
",
        POINTS,
    );
    let store = PointStore::new(64);
    sync_points_to_store(&store, &points).unwrap();
    let cancel = CancellationToken::new();
    let server = start_server_instance(&config, &points, store, cancel.child_token())
        .await
        .expect("start server");
    let security = SecuritySettings::from_config(&config).unwrap();
    let client = ClientHandle::connect(&config, &security)
        .await
        .expect("connect client");
    let ns = *server
        .shared()
        .namespaces
        .read()
        .unwrap()
        .get("urn:opcua-lab:history")
        .expect("namespace registered");
    let temp = NodeRef::string(ns, "temp");
    let base = UNIX_EPOCH + Duration::from_secs(1_700_900_000);
    let at = |millis: u64| base + Duration::from_millis(millis);
    update_history_data(
        &client,
        temp.clone(),
        PerformUpdateType::Insert,
        vec![
            history_dv_with_status(at(0), Variant::Double(1.0), StatusCode::Good),
            history_dv_with_status(at(10), Variant::Double(10.0), StatusCode::Bad),
            history_dv_with_status(at(20), Variant::Double(3.0), StatusCode::Good),
        ],
    )
    .await
    .expect("insert mixed quality history");

    let options = |aggregate, end, configuration| HistoryProcessedOptions {
        start_time: base,
        end_time: end,
        processing_interval_ms: 100.0,
        aggregate,
        timestamps_to_return: TimestampsToReturn::Both,
        aggregate_configuration: configuration,
    };

    let default = read_history_processed(
        &client,
        temp.clone(),
        &options(
            HistoryAggregate::Average,
            at(100),
            HistoryAggregateConfiguration::default(),
        ),
    )
    .await
    .expect("default aggregate");
    assert_eq!(default.values.len(), 1);
    assert!(default.values[0].status.is_uncertain());
    match default.values[0].value.as_ref() {
        Some(Variant::Double(value)) => assert!((value - 2.0).abs() < 1e-9),
        other => panic!("预期 Double，实际 {other:?}"),
    }

    let bad = read_history_processed(
        &client,
        temp.clone(),
        &options(
            HistoryAggregate::Average,
            at(100),
            HistoryAggregateConfiguration {
                use_server_capabilities_defaults: false,
                percent_data_bad: 10,
                ..HistoryAggregateConfiguration::default()
            },
        ),
    )
    .await
    .expect("bad aggregate");
    assert!(bad.values[0].status.is_bad());

    let good = read_history_processed(
        &client,
        temp.clone(),
        &options(
            HistoryAggregate::Average,
            at(100),
            HistoryAggregateConfiguration {
                use_server_capabilities_defaults: false,
                percent_data_good: 50,
                ..HistoryAggregateConfiguration::default()
            },
        ),
    )
    .await
    .expect("good aggregate");
    assert!(good.values[0].status.is_good());

    // TimeAverage 的斜率外推配置：样本 1@0ms、2@50ms，桶 [0,100ms]。
    let slope_base = base + Duration::from_secs(60);
    let slope_at = |millis: u64| slope_base + Duration::from_millis(millis);
    update_history_data(
        &client,
        temp.clone(),
        PerformUpdateType::Insert,
        vec![
            history_dv(slope_at(0), Variant::Double(1.0)),
            history_dv(slope_at(50), Variant::Double(2.0)),
        ],
    )
    .await
    .expect("insert slope history");
    let slope_options = |use_sloped_extrapolation| HistoryProcessedOptions {
        start_time: slope_base,
        end_time: slope_at(100),
        processing_interval_ms: 100.0,
        aggregate: HistoryAggregate::TimeAverage,
        timestamps_to_return: TimestampsToReturn::Both,
        aggregate_configuration: HistoryAggregateConfiguration {
            use_server_capabilities_defaults: false,
            use_sloped_extrapolation,
            ..HistoryAggregateConfiguration::default()
        },
    };
    let stepped = read_history_processed(&client, temp.clone(), &slope_options(false))
        .await
        .expect("stepped time average");
    match stepped.values[0].value.as_ref() {
        Some(Variant::Double(value)) => assert!((value - 1.5).abs() < 1e-9),
        other => panic!("预期 Double，实际 {other:?}"),
    }
    let sloped = read_history_processed(&client, temp.clone(), &slope_options(true))
        .await
        .expect("sloped time average");
    match sloped.values[0].value.as_ref() {
        Some(Variant::Double(value)) => assert!((value - 1.75).abs() < 1e-9),
        other => panic!("预期 Double，实际 {other:?}"),
    }

    client.disconnect().await.expect("disconnect");
    server.shutdown().await.expect("server shutdown");
}

#[tokio::test]
async fn reload_history_swaps_stores_updates_attributes_and_preserves_window() {
    let port = free_port();
    let config = test_config(port);
    let points = points_with_history("[history]\nenabled = false\n", POINTS);
    let store = PointStore::new(64);
    sync_points_to_store(&store, &points).unwrap();
    let cancel = CancellationToken::new();
    let server = start_server_instance(&config, &points, store.clone(), cancel.child_token())
        .await
        .expect("start server");
    let security = SecuritySettings::from_config(&config).unwrap();
    let client = ClientHandle::connect(&config, &security)
        .await
        .expect("connect client");
    let ns = *server
        .shared()
        .namespaces
        .read()
        .unwrap()
        .get("urn:opcua-lab:history")
        .expect("namespace registered");
    let temp = NodeRef::string(ns, "temp");
    let nohist = NodeRef::string(ns, "nohist");

    let base = UNIX_EPOCH + Duration::from_secs(1_700_100_000);
    assert_eq!(
        read_access_level(&client, temp.clone()).await.unwrap() & 0x0c,
        0
    );
    assert!(!read_historizing(&client, temp.clone()).await.unwrap());
    store
        .update_with_quality_at(
            "temp",
            PointValue::Double(10.0),
            PointQuality::Good,
            Some(base),
        )
        .unwrap();
    // 等待 PointStore 监听任务在关闭状态下消费该次变化，避免它落到热更新后的新存储。
    tokio::time::sleep(Duration::from_millis(50)).await;

    // 全局关闭 → 开启：存储被替换，节点属性与历史权限同步更新，旧窗口数据不混入。
    let enabled = points_with_history("[history]\nenabled = true\ncapacity = 4\n", POINTS);
    server.reload_history(&enabled).expect("reload history on");
    let access = read_access_level(&client, temp.clone()).await.unwrap();
    assert_eq!(
        access & 0x0c,
        0x0c,
        "启用历史后应具备 HistoryRead/Write 位: {access:#x}"
    );
    assert_eq!(
        read_user_access_level(&client, temp.clone()).await.unwrap() & 0x0c,
        0x0c
    );
    assert!(read_historizing(&client, temp.clone()).await.unwrap());
    assert_eq!(
        read_access_level(&client, nohist.clone()).await.unwrap() & 0x0c,
        0
    );
    assert!(!read_historizing(&client, nohist.clone()).await.unwrap());

    store
        .update_with_quality_at(
            "temp",
            PointValue::Double(20.0),
            PointQuality::Good,
            Some(base + Duration::from_secs(1)),
        )
        .unwrap();
    let page = wait_for_history_len(&client, &temp, 1).await;
    assert_eq!(double_value(&page), vec![20.0]);

    // 容量收缩热更新：新旧存储合并保留窗口，并按新容量裁剪。
    let compact = points_with_history("[history]\nenabled = true\ncapacity = 1\n", POINTS);
    server
        .reload_history(&compact)
        .expect("reload history compact");
    let page = read_history_raw(&client, temp.clone(), &HistoryReadOptions::default())
        .await
        .expect("read preserved history");
    assert_eq!(double_value(&page), vec![20.0]);

    // 点位级历史开关从 false → true。
    let enable_nohist_points = points_with_history(
        "[history]\nenabled = true\ncapacity = 4\n",
        &POINTS.replace("history = false", "history = true"),
    );
    server
        .reload_history(&enable_nohist_points)
        .expect("reload nohist on");
    let nohist_access = read_access_level(&client, nohist.clone()).await.unwrap();
    assert_eq!(nohist_access & 0x0c, 0x0c);
    assert!(read_historizing(&client, nohist.clone()).await.unwrap());

    // 再次全局关闭：属性清除，HistoryRead 被权限校验拒绝。
    let disabled = points_with_history("[history]\nenabled = false\n", POINTS);
    server
        .reload_history(&disabled)
        .expect("reload history off");
    assert_eq!(
        read_access_level(&client, temp.clone()).await.unwrap() & 0x0c,
        0
    );
    assert!(!read_historizing(&client, temp.clone()).await.unwrap());
    let rejected = read_history_raw(&client, temp.clone(), &HistoryReadOptions::default())
        .await
        .expect_err("history read should be rejected after disabling");
    assert!(
        matches!(
            rejected,
            HistoryReadError::Rejected {
                ref status_name,
                ..
            } if status_name.contains("BadUserAccessDenied")
                || status_name.contains("BadHistoryOperationUnsupported")
        ),
        "unexpected error: {rejected:?}"
    );

    client.disconnect().await.expect("disconnect");
    server.shutdown().await.expect("server shutdown");
}

#[tokio::test]
async fn server_history_supports_structure_samples_and_history_update() {
    const STRUCT_POINTS: &str = r#"
[[objects]]
id = "Plant"
browse_name = "Plant"
display_name = "Plant"

[[enums]]
id = "ProcessMode"
display_name = "过程模式"
variants = [
  { name = "Idle", value = 0 },
  { name = "Running", value = 10, display_name = "运行" },
]

[[struct_types]]
id = "ControllerConfig"
display_name = "控制器配置"
fields = [
  { name = "Enabled", data_type = "boolean" },
  { name = "Gain", data_type = "double" },
  { name = "Mode", data_type = "enum", enum_type = "ProcessMode" },
  { name = "Label", data_type = "string" },
  { name = "Count", data_type = "int64" },
]

[[points]]
id = "controller"
parent = "Plant"
browse_name = "Controller"
display_name = "Controller"
data_type = "structure"
struct_type = "ControllerConfig"
initial_value = { Enabled = true, Gain = 1.5, Mode = "Idle", Label = "main", Count = 7 }
access = "read_write"
"#;
    let port = free_port();
    let config = test_config(port);
    let points = points_with_history("[history]\nenabled = true\ncapacity = 8\n", STRUCT_POINTS);
    let store = PointStore::new(64);
    sync_points_to_store(&store, &points).unwrap();
    let cancel = CancellationToken::new();
    let server = start_server_instance(&config, &points, store.clone(), cancel.child_token())
        .await
        .expect("start server");
    let security = SecuritySettings::from_config(&config).unwrap();
    let client = ClientHandle::connect(&config, &security)
        .await
        .expect("connect client");
    let ns = *server
        .shared()
        .namespaces
        .read()
        .unwrap()
        .get("urn:opcua-lab:history")
        .expect("namespace index");
    let controller = NodeRef::string(ns, "controller");

    // 读取元数据会安装客户端动态结构加载器，历史响应中的 ExtensionObject 才能解码为 DynamicStructure。
    let metadata = read_point_metadata(&client, controller.clone())
        .await
        .expect("read controller metadata");
    assert!(metadata.struct_schema.is_some());

    write_typed_value(
        &client,
        controller.clone(),
        r#"{"Enabled":true,"Gain":2.5,"Mode":"运行","Label":"first","Count":1}"#,
    )
    .await
    .expect("write first structure value");
    tokio::time::sleep(Duration::from_millis(30)).await;
    write_typed_value(
        &client,
        controller.clone(),
        r#"{"Enabled":false,"Gain":3.5,"Mode":"Idle","Label":"second","Count":2}"#,
    )
    .await
    .expect("write second structure value");

    let page = wait_for_history_len(&client, &controller, 2).await;
    let dynamic_samples: Vec<&DynamicStructure> = page
        .values
        .iter()
        .map(|value| {
            let Some(Variant::ExtensionObject(object)) = value.value.as_ref() else {
                panic!("结构历史样本应为 ExtensionObject，实际 {:?}", value.value);
            };
            object
                .inner_as::<DynamicStructure>()
                .expect("历史响应的结构 ExtensionObject 应按 schema 解码")
        })
        .collect();
    assert_eq!(dynamic_samples.len(), 2);
    assert_eq!(
        dynamic_samples[0].get_field_by_name("Gain"),
        Some(&Variant::Double(2.5))
    );
    assert_eq!(
        dynamic_samples[0].get_field_by_name("Label"),
        Some(&Variant::String("first".into()))
    );
    assert_eq!(
        dynamic_samples[1].get_field_by_name("Gain"),
        Some(&Variant::Double(3.5))
    );
    assert_eq!(
        dynamic_samples[1].get_field_by_name("Mode"),
        Some(&Variant::Int32(0))
    );

    // HistoryUpdate：插入结构样本（ExtensionObject 经服务端类型加载器解码后入库）。
    let prepared = prepare_typed_write(
        &client,
        controller.clone(),
        r#"{"Enabled":true,"Gain":9.5,"Mode":"运行","Label":"inserted","Count":3}"#,
    )
    .await
    .expect("prepare structure history insert");
    let variant = prepared.variant().cloned().expect("prepared variant");
    let inserted_at = SystemTime::now() + Duration::from_secs(5);
    let outcome = update_history_data(
        &client,
        controller.clone(),
        PerformUpdateType::Insert,
        vec![history_dv(inserted_at, variant)],
    )
    .await
    .expect("insert structure history");
    assert_eq!(outcome.status, StatusCode::Good);
    let page = wait_for_history_len(&client, &controller, 3).await;
    let last = page.values.last().expect("inserted sample");
    let Some(Variant::ExtensionObject(object)) = last.value.as_ref() else {
        panic!("插入的结构历史样本应为 ExtensionObject");
    };
    let dynamic = object
        .inner_as::<DynamicStructure>()
        .expect("插入后读回的结构样本应可解码");
    assert_eq!(
        dynamic.get_field_by_name("Gain"),
        Some(&Variant::Double(9.5))
    );
    assert_eq!(
        dynamic.get_field_by_name("Label"),
        Some(&Variant::String("inserted".into()))
    );
    assert_eq!(dynamic.get_field_by_name("Mode"), Some(&Variant::Int32(10)));

    // 数值聚合不适用于结构点位，应明确返回不支持。
    let base = SystemTime::now();
    let options = HistoryProcessedOptions {
        start_time: base,
        end_time: base + Duration::from_secs(10),
        processing_interval_ms: 60_000.0,
        aggregate: HistoryAggregate::Average,
        timestamps_to_return: TimestampsToReturn::Both,
        aggregate_configuration: HistoryAggregateConfiguration::default(),
    };
    let rejected = read_history_processed(&client, controller.clone(), &options)
        .await
        .expect_err("structure processed history should be rejected");
    assert!(
        matches!(
            rejected,
            HistoryReadError::Rejected {
                ref status_name,
                ..
            } if status_name.contains("BadHistoryOperationUnsupported")
        ),
        "unexpected processed error: {rejected:?}"
    );

    client.disconnect().await.expect("disconnect");
    server.shutdown().await.expect("server shutdown");
}
