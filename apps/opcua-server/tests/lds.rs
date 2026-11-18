//! LDS 发现的真实 Server 端到端测试。
//!
//! 注册目标用 `MiniLds`（`applicationType = DiscoveryServer` 的真实 OPC UA Server）：
//! open62541 只让 DiscoveryServer 接受 RegisterServer，普通 Server 直接回
//! BadServiceUnsupported。全部走真实 OPC UA TCP 与 `lds.rs` 的原始 FFI 路径。
//!
//! 覆盖：
//! - FindServers 返回 LDS 自身的 ApplicationDescription；
//! - RegisterServer 注册 → FindServers 能查到 → is_online=false 注销后消失；
//! - 普通 Server 拒绝 RegisterServer（按错误降级，不 panic）；
//! - FindServersOnNetwork 在无多播的 LDS 上按「不支持」降级；
//! - Server 侧周期注册线程：启动即注册、Drop 即注销。

mod common;

use anyhow::{Context, Result};
use comm_opcua::lds::{
    self, LdsConfig, LdsRegistration, LdsRegistrationInfo, find_servers, find_servers_on_network,
    register_server,
};
use common::{BASIC_POINTS, MiniLds, TestServer, free_port};
use std::time::Duration;

const TIMEOUT: Duration = Duration::from_secs(3);

fn registration(port: u16) -> LdsRegistrationInfo {
    LdsRegistrationInfo {
        server_uri: "urn:dtsp:opcua:registered".into(),
        product_uri: "urn:dtsp:opcua:registered".into(),
        server_name: "registered-server".into(),
        discovery_urls: vec![format!("opc.tcp://127.0.0.1:{port}")],
        is_online: true,
    }
}

/// 阻塞 FFI 放进 spawn_blocking，与 TUI/异步调用方同一路径。
async fn query(url: String) -> Result<Vec<lds::LdsServer>> {
    tokio::task::spawn_blocking(move || find_servers(&url, TIMEOUT))
        .await
        .context("FindServers 任务异常退出")?
}

async fn register(url: String, info: LdsRegistrationInfo) -> Result<()> {
    tokio::task::spawn_blocking(move || register_server(&url, &info, TIMEOUT))
        .await
        .context("RegisterServer 任务异常退出")?
}

/// FindServers 至少返回 LDS 自身；注册进来的服务器随后出现、注销后消失。
#[tokio::test]
async fn register_then_find_then_unregister_roundtrip() -> Result<()> {
    let lds = MiniLds::start(free_port()?)?;

    // LDS 自身在 FindServers 清单里。
    let initial = query(lds.endpoint.clone()).await?;
    assert!(
        initial
            .iter()
            .any(|server| server.server_uri == MiniLds::SERVER_URI),
        "FindServers 应包含 LDS 自身: {initial:?}"
    );
    assert!(
        !initial
            .iter()
            .any(|server| server.server_uri == "urn:dtsp:opcua:registered"),
        "注册前不应出现目标记录"
    );

    // RegisterServer → FindServers 能查到，discoveryUrl 原样保留。
    let target_port = free_port()?;
    let info = registration(target_port);
    register(lds.endpoint.clone(), info.clone()).await?;

    let found = query(lds.endpoint.clone()).await?;
    let record = found
        .iter()
        .find(|server| server.server_uri == info.server_uri)
        .context("注册后 FindServers 应包含目标记录")?;
    assert_eq!(
        record.discovery_urls,
        vec![format!("opc.tcp://127.0.0.1:{target_port}")]
    );
    assert_eq!(record.application_type, "Server");

    // is_online=false 注销 → 记录消失。
    let offline = LdsRegistrationInfo {
        is_online: false,
        ..info.clone()
    };
    register(lds.endpoint.clone(), offline).await?;

    let after = query(lds.endpoint.clone()).await?;
    assert!(
        !after
            .iter()
            .any(|server| server.server_uri == info.server_uri),
        "注销后记录应消失: {after:?}"
    );
    Ok(())
}

/// 普通 Server（applicationType = Server）拒绝 RegisterServer：
/// 这是协议语义，注册方按错误降级，不影响自身运行。
#[tokio::test]
async fn plain_server_rejects_register_server() -> Result<()> {
    let port = free_port()?;
    let (endpoint, _server) = TestServer::start(port, BASIC_POINTS)?;
    common::wait_connectable(&endpoint).await?;

    let error = register(endpoint, registration(free_port()?))
        .await
        .expect_err("普通 Server 不应接受 RegisterServer");
    assert!(
        error.to_string().contains("Unsupported"),
        "应报 BadServiceUnsupported: {error:#}"
    );
    Ok(())
}

/// 无多播的 LDS 不支持 FindServersOnNetwork：按错误降级，不 panic。
#[tokio::test]
async fn find_servers_on_network_degrades_on_plain_lds() -> Result<()> {
    let lds = MiniLds::start(free_port()?)?;
    let endpoint = lds.endpoint.clone();
    let outcome =
        tokio::task::spawn_blocking(move || find_servers_on_network(&endpoint, 100, TIMEOUT))
            .await
            .context("FindServersOnNetwork 任务异常退出")?;

    // 编译开关决定支持与否：支持则返回清单，不支持则报 BadServiceUnsupported。
    match outcome {
        Ok(records) => assert!(records.len() <= 100),
        Err(error) => assert!(
            error.to_string().contains("Unsupported"),
            "无多播 LDS 只应按不支持降级: {error:#}"
        ),
    }
    Ok(())
}

/// Server 侧周期注册句柄：启动即注册，Drop 即注销。
#[tokio::test]
async fn periodic_registration_handle_registers_and_deregisters() -> Result<()> {
    let lds = MiniLds::start(free_port()?)?;

    let target_port = free_port()?;
    let info = registration(target_port);
    let config = LdsConfig {
        enabled: true,
        url: Some(lds.endpoint.clone()),
        timeout_ms: Some(3_000),
        register_interval_secs: Some(5),
        max_records: None,
    };

    let handle = LdsRegistration::start(&config, info.clone());
    // 首次注册在线程里立即执行，轮询等待记录出现。
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    loop {
        let found = query(lds.endpoint.clone()).await?;
        if found
            .iter()
            .any(|server| server.server_uri == info.server_uri)
        {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "周期注册线程应在 10s 内完成首次注册"
        );
        tokio::time::sleep(Duration::from_millis(200)).await;
    }

    drop(handle);
    let after = query(lds.endpoint.clone()).await?;
    assert!(
        !after
            .iter()
            .any(|server| server.server_uri == info.server_uri),
        "Drop 后应注销: {after:?}"
    );
    Ok(())
}
