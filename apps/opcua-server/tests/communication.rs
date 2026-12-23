//! 基础 OPC UA 通信集成测试：Server 启动、Client 连接、浏览、单点/批量读写。
//!
//! 全部使用真实 opcua-server 二进制与真实 OPC UA TCP 通信，不使用 Mock。
//! 测试通过临时端口与临时配置隔离，不影响本地 8840 上可能正在运行的服务。
//!
//! Server 内部 PointStore 的直接断言（含 revision）在 comm-opcua 的进程内
//! 集成测试中完成：子进程方式拿不到 Server 的存储句柄。

mod common;

use anyhow::{Context, Result};
use comm_opcua::{
    client::{
        NodeClass, NodeRef, browse_objects, browse_tree, connect_checked, read_typed_value,
        read_values, resolve_namespace, write_typed_value, write_values,
    },
    security::SecuritySettings,
};
use common::{BASIC_POINTS, TestServer, disconnect, free_port, wait_connectable};
use open62541::ua;
use std::{collections::HashSet, time::Duration};
use tokio::time::timeout;

const NAMESPACE_URI: &str = "urn:dtsp:opcua:lab";
/// NS0 内置 Double 数据类型节点 ID。
const NS0_DOUBLE: u32 = 11;
/// 标准 ObjectsFolder 节点 ID。
const OBJECTS_FOLDER: u32 = 85;
/// 标准 NamespaceArray 节点 ID。
const NAMESPACE_ARRAY: u32 = 2255;

/// 4.1 Server 启动：配置加载、点位注册成功后 endpoint 可连接，进程不异常退出。
#[tokio::test]
async fn server_starts_and_keeps_serving() -> Result<()> {
    let port = free_port()?;
    let (endpoint, mut server) = TestServer::start(port, BASIC_POINTS)?;

    let client = wait_connectable(&endpoint).await?;
    // 读标准节点证明 Session 已建立且 Server 能正常响应服务请求。
    client
        .read_value(&ua::NodeId::numeric(0, NAMESPACE_ARRAY))
        .await?;
    assert!(server.try_wait()?.is_none(), "Server 启动后不应异常退出");

    disconnect(client).await;
    Ok(())
}

/// 4.2 Client 连接：可连接端点成功建连，不可达端点在超时内返回明确错误，
/// 失败连接不会影响后续正常连接。
#[tokio::test]
async fn client_connects_and_unreachable_endpoint_returns_error() -> Result<()> {
    let port = free_port()?;
    let (endpoint, _server) = TestServer::start(port, BASIC_POINTS)?;

    let client = wait_connectable(&endpoint).await?;
    disconnect(client).await;

    let dead_port = free_port()?;
    let dead_endpoint = format!("opc.tcp://127.0.0.1:{dead_port}");
    let outcome = timeout(
        Duration::from_secs(10),
        connect_checked(
            &dead_endpoint,
            Duration::from_secs(2),
            &SecuritySettings::default(),
        ),
    )
    .await
    .context("连接不可达端点未在超时内返回")?;
    assert!(outcome.is_err(), "不可达端点应返回连接错误");

    // 失败后再连真实端点仍能成功，客户端状态没有被失败尝试破坏。
    let client = wait_connectable(&endpoint).await?;
    disconnect(client).await;
    Ok(())
}

/// 4.3 节点浏览：从 Objects 找到 Process 及四个变量，校验 NodeId、BrowseName、数据类型。
#[tokio::test]
async fn browse_finds_process_variables_with_expected_attributes() -> Result<()> {
    let port = free_port()?;
    let (endpoint, _server) = TestServer::start(port, BASIC_POINTS)?;
    let client = wait_connectable(&endpoint).await?;

    let ns = resolve_namespace(&client, NAMESPACE_URI).await?;
    let discovered = browse_objects(&client, ns).await?;

    let expected = [
        ("Process.Temperature", "Temperature"),
        ("Process.Pressure", "Pressure"),
        ("Process.FlowRate", "FlowRate"),
        ("Process.ValveOpening", "ValveOpening"),
    ];
    assert_eq!(discovered.len(), expected.len(), "只应发现四个业务点位");
    for (path, point_id) in expected {
        let node_id = discovered
            .get(path)
            .with_context(|| format!("未发现预期点位 {path}"))?;
        assert_eq!(
            node_id,
            &ua::NodeId::string(ns, point_id),
            "{path} 的 NodeId 应与配置一致"
        );
    }

    // browse_tree 保留层级与属性：Process 是对象，其下四个变量均为 Double 标量。
    let tree = browse_tree(&client, ua::NodeId::numeric(0, OBJECTS_FOLDER), ns, 10).await?;
    let process = tree
        .iter()
        .find(|node| node.browse_name == format!("{ns}:Process"))
        .context("Objects 下未找到 Process 对象")?;
    assert_eq!(process.node_class, NodeClass::Object);
    assert_eq!(process.children.len(), 4, "Process 下应有四个变量");

    let mut names = HashSet::new();
    for variable in &process.children {
        assert_eq!(variable.node_class, NodeClass::Variable);
        assert_eq!(
            variable.data_type,
            Some(NodeRef::ns0(NS0_DOUBLE)),
            "{} 应为 Double 类型",
            variable.browse_name
        );
        names.insert(variable.browse_name.as_str());
    }
    for point_id in expected.map(|(_, id)| id) {
        assert!(
            names.contains(format!("{ns}:{point_id}").as_str()),
            "缺少 BrowseName {ns}:{point_id}"
        );
    }

    disconnect(client).await;
    Ok(())
}

/// 4.4 单点读取：四个点位返回配置的初始值；不存在的 NodeId 返回错误且不影响后续读取。
#[tokio::test]
async fn read_single_points_returns_initial_values_and_unknown_node_fails() -> Result<()> {
    let port = free_port()?;
    let (endpoint, _server) = TestServer::start(port, BASIC_POINTS)?;
    let client = wait_connectable(&endpoint).await?;
    let ns = resolve_namespace(&client, NAMESPACE_URI).await?;

    let cases = [
        ("Temperature", "25.000"),
        ("Pressure", "1.200"),
        ("FlowRate", "100.000"),
        ("ValveOpening", "50.000"),
    ];
    for (point_id, expected) in cases {
        let value = read_typed_value(&client, &ua::NodeId::string(ns, point_id)).await?;
        assert_eq!(value, expected, "点位 {point_id} 初始值不匹配");
    }

    let missing = read_typed_value(&client, &ua::NodeId::string(ns, "NoSuchPoint")).await;
    assert!(missing.is_err(), "不存在的 NodeId 应返回明确错误");

    // 失败读取后客户端仍可正常工作。
    assert_eq!(
        read_typed_value(&client, &ua::NodeId::string(ns, "Temperature")).await?,
        "25.000"
    );

    disconnect(client).await;
    Ok(())
}

/// 4.5 单点写入（协议侧）：Temperature 25.0 → 35.0，Write 成功后再次读取得到新值。
///
/// Server 内部 PointStore 的值与 revision 由 comm-opcua 进程内集成测试直接断言。
#[tokio::test]
async fn write_temperature_is_visible_on_repeat_read() -> Result<()> {
    let port = free_port()?;
    let (endpoint, _server) = TestServer::start(port, BASIC_POINTS)?;
    let client = wait_connectable(&endpoint).await?;
    let ns = resolve_namespace(&client, NAMESPACE_URI).await?;
    let temperature = ua::NodeId::string(ns, "Temperature");

    assert_eq!(read_typed_value(&client, &temperature).await?, "25.000");
    write_typed_value(&client, &temperature, "35").await?;
    assert_eq!(
        read_typed_value(&client, &temperature).await?,
        "35.000",
        "写入后 OPC UA 读回应为新值"
    );

    disconnect(client).await;
    Ok(())
}

/// 4.6 批量读取：一次请求读多个点位，结果按入参顺序映射；单个坏节点不覆盖其他结果。
#[tokio::test]
async fn batch_read_maps_nodes_and_isolates_missing_node() -> Result<()> {
    let port = free_port()?;
    let (endpoint, _server) = TestServer::start(port, BASIC_POINTS)?;
    let client = wait_connectable(&endpoint).await?;
    let ns = resolve_namespace(&client, NAMESPACE_URI).await?;

    let nodes = [
        ua::NodeId::string(ns, "Temperature"),
        ua::NodeId::string(ns, "Pressure"),
        ua::NodeId::string(ns, "FlowRate"),
        ua::NodeId::string(ns, "ValveOpening"),
        ua::NodeId::string(ns, "NoSuchPoint"),
    ];
    let reads = read_values(&client, &nodes).await?;
    assert_eq!(reads.len(), nodes.len());

    let expected = ["25.000", "1.200", "100.000", "50.000"];
    for (index, value) in expected.iter().enumerate() {
        assert_eq!(reads[index].node_id, nodes[index], "结果顺序应与请求一致");
        assert!(
            reads[index]
                .status
                .as_ref()
                .is_none_or(|status| status.is_good()),
            "点位 {} 读取状态应为 Good: {:?}",
            nodes[index],
            reads[index].status
        );
        assert_eq!(reads[index].value.as_deref(), Some(*value));
    }

    let bad = &reads[4];
    assert_eq!(bad.node_id, nodes[4]);
    assert!(
        bad.status.as_ref().is_some_and(|status| !status.is_good()),
        "不存在的节点应返回非 Good 状态"
    );
    assert!(bad.value.is_none(), "失败节点不应携带值");
    assert_eq!(
        reads[0].value.as_deref(),
        Some("25.000"),
        "坏节点不能影响同批次其他点位结果"
    );

    disconnect(client).await;
    Ok(())
}

/// 4.7 批量写入（协议侧）：可写点位成功、只读点位被拒，逐项结果独立且与读回一致。
///
/// PointStore 侧的一致性由 comm-opcua 进程内集成测试断言。
#[tokio::test]
async fn batch_write_isolates_read_only_rejection() -> Result<()> {
    let port = free_port()?;
    let (endpoint, _server) = TestServer::start(port, BASIC_POINTS)?;
    let client = wait_connectable(&endpoint).await?;
    let ns = resolve_namespace(&client, NAMESPACE_URI).await?;
    let temperature = ua::NodeId::string(ns, "Temperature");
    let valve = ua::NodeId::string(ns, "ValveOpening");

    let results = write_values(
        &client,
        &[
            (
                temperature.clone(),
                ua::DataValue::new(ua::Variant::scalar(ua::Double::new(30.0))),
            ),
            (
                valve.clone(),
                ua::DataValue::new(ua::Variant::scalar(ua::Double::new(60.0))),
            ),
        ],
    )
    .await?;
    assert_eq!(results.len(), 2);
    assert!(
        results[0].status.is_good(),
        "可写点位写入应成功: {:?}",
        results[0].status
    );
    assert!(
        !results[1].status.is_good(),
        "只读点位写入应被拒绝: {:?}",
        results[1].status
    );

    assert_eq!(
        read_typed_value(&client, &temperature).await?,
        "30.000",
        "成功的写入应生效"
    );
    assert_eq!(
        read_typed_value(&client, &valve).await?,
        "50.000",
        "被拒的写入不应改变原值"
    );

    disconnect(client).await;
    Ok(())
}
