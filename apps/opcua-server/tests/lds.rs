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

/// 模拟 UaExpert 等标准客户端：FindServers 请求里带上 `endpointUrl`。
/// 返回 `(serverUri, discoveryUrls)` 列表。
fn find_servers_with_endpoint(lds_url: &str) -> Result<Vec<(String, Vec<String>)>> {
    use open62541_sys as sys;
    use std::ffi::{CString, c_void};

    struct Context {
        done: bool,
        servers: *mut sys::UA_ApplicationDescription,
        size: usize,
    }
    unsafe extern "C" fn callback(
        _client: *mut sys::UA_Client,
        userdata: *mut c_void,
        _request_id: sys::UA_UInt32,
        response: *mut c_void,
    ) {
        let context = unsafe { &mut *userdata.cast::<Context>() };
        let response = unsafe { &mut *response.cast::<sys::UA_FindServersResponse>() };
        context.servers = response.servers;
        context.size = response.serversSize;
        response.servers = std::ptr::null_mut();
        response.serversSize = 0;
        context.done = true;
    }

    unsafe {
        let client = sys::UA_Client_new();
        sys::UA_ClientConfig_setDefault(sys::UA_Client_getConfig(client));
        let url = CString::new(lds_url)?;
        let status = sys::UA_Client_connectSecureChannel(client, url.as_ptr());
        anyhow::ensure!(
            status == sys::UA_STATUSCODE_GOOD,
            "连接 LDS {lds_url} 失败: {status:#x}"
        );
        let mut request: sys::UA_FindServersRequest = std::mem::zeroed();
        sys::UA_FindServersRequest_init(&mut request);
        request.endpointUrl = sys::UA_String_fromChars(url.as_ptr());
        let mut context = Context {
            done: false,
            servers: std::ptr::null_mut(),
            size: 0,
        };
        let mut request_id = 0;
        let status = sys::__UA_Client_AsyncService(
            client,
            (&request as *const sys::UA_FindServersRequest).cast(),
            &sys::UA_TYPES[sys::UA_TYPES_FINDSERVERSREQUEST as usize],
            Some(callback),
            &sys::UA_TYPES[sys::UA_TYPES_FINDSERVERSRESPONSE as usize],
            (&mut context as *mut Context).cast(),
            &mut request_id,
        );
        anyhow::ensure!(
            status == sys::UA_STATUSCODE_GOOD,
            "发送 FindServers 失败: {status:#x}"
        );
        let deadline = std::time::Instant::now() + TIMEOUT;
        while !context.done && std::time::Instant::now() < deadline {
            sys::UA_Client_run_iterate(client, 50);
        }
        anyhow::ensure!(context.done, "FindServers 超时");
        let mut result = Vec::new();
        if !context.servers.is_null() {
            for index in 0..context.size {
                let server = &*context.servers.add(index);
                let text = |value: &sys::UA_String| -> String {
                    if value.length == 0 || value.data.is_null() {
                        return String::new();
                    }
                    String::from_utf8_lossy(std::slice::from_raw_parts(value.data, value.length))
                        .into_owned()
                };
                let urls =
                    std::slice::from_raw_parts(server.discoveryUrls, server.discoveryUrlsSize)
                        .iter()
                        .map(text)
                        .collect();
                result.push((text(&server.applicationUri), urls));
            }
            sys::UA_Array_delete(
                context.servers.cast(),
                context.size,
                &sys::UA_TYPES[sys::UA_TYPES_APPLICATIONDESCRIPTION as usize],
            );
        }
        sys::UA_FindServersRequest_clear(&mut request);
        sys::UA_Client_disconnect(client);
        sys::UA_Client_delete(client);
        Ok(result)
    }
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

/// 内置 LDS：服务端进程自己起 LDS，并把主 Server 自动注册进去。
///
/// 只配 `lds_server.enabled`（不配 `discovery.lds`），验证应用层自动注入注册配置，
/// 外部客户端通过 FindServers 能发现这台主 Server。
#[tokio::test]
async fn builtin_lds_registers_the_server_itself() -> Result<()> {
    let server_port = free_port()?;
    let lds_port = free_port()?;
    let config = common::TempConfig::write(
        server_port,
        &format!(
            r#"[application]
name = "OPC UA test server"
config_version = 1

[[connections]]
id = "opcua-main"
protocol = "opcua"
role = "server"
enabled = true

[connections.opcua]
endpoint = "opc.tcp://127.0.0.1:{server_port}"
application_uri = "urn:dtsp:opcua:server"
namespace_uri = "urn:dtsp:opcua:lab"
security_policy = "None"
security_mode = "None"

[connections.opcua.lds_server]
enabled = true
port = {lds_port}
cleanup_timeout_secs = 60
"#
        ),
        BASIC_POINTS,
    )?;
    let (endpoint, _server) = TestServer::start_from_config(server_port, config)?;
    common::wait_connectable(&endpoint).await?;

    let lds_endpoint = format!("opc.tcp://127.0.0.1:{lds_port}");
    let deadline = tokio::time::Instant::now() + Duration::from_secs(15);
    loop {
        match query(lds_endpoint.clone()).await {
            Ok(found)
                if found
                    .iter()
                    .any(|server| server.server_uri == "urn:dtsp:opcua:server") =>
            {
                break;
            }
            _ if tokio::time::Instant::now() < deadline => {
                tokio::time::sleep(Duration::from_millis(200)).await;
            }
            other => {
                anyhow::bail!("内置 LDS 未在 15s 内出现主 Server 注册记录: {other:?}");
            }
        }
    }

    // 标准客户端会在 FindServers 里带 endpointUrl；注册记录的 discoveryUrls 不能被覆盖成 LDS 端口。
    let found = tokio::task::spawn_blocking(move || find_servers_with_endpoint(&lds_endpoint))
        .await
        .context("FindServers 任务异常退出")??;
    let server_uri = "urn:dtsp:opcua:server";
    let (_, urls) = found
        .iter()
        .find(|(uri, _)| uri == server_uri)
        .context("带 endpointUrl 的 FindServers 应包含主 Server")?;
    assert!(
        urls.iter()
            .any(|url| url == &format!("opc.tcp://127.0.0.1:{server_port}")),
        "主 Server discoveryUrl 应保持业务端口 {server_port}: {urls:?}"
    );
    assert!(
        urls.iter()
            .all(|url| !url.contains(&format!(":{lds_port}"))),
        "主 Server discoveryUrl 不应被覆盖成 LDS 端口 {lds_port}: {urls:?}"
    );
    let (_, lds_urls) = found
        .iter()
        .find(|(uri, _)| uri == "urn:test:builtin-lds")
        .or_else(|| found.iter().find(|(uri, _)| uri == "urn:dtsp:opcua:lds"))
        .context("带 endpointUrl 的 FindServers 应包含 LDS 自身")?;
    assert!(
        lds_urls.iter().all(|url| !url.contains(".local")),
        "LDS 自身不应向远端宣告 .local 主机名: {lds_urls:?}"
    );
    Ok(())
}
