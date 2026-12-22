//! 标准 LDS（Local Discovery Server）发现：FindServers / FindServersOnNetwork 查询
//! 与 RegisterServer 周期注册。
//!
//! 安全封装 `open62541` 0.12 只导出了 `get_endpoints`，这里直接调 `open62541-sys`
//! 的原始 C API 补齐三个发现服务。每次调用新建一个独立的阻塞 `UA_Client`
//! （None 安全策略、匿名、不建会话——发现服务只要求 SecureChannel），
//! 异步调用方必须放进 `spawn_blocking`。
//!
//! LDS 本身是一台普通 OPC UA Server（默认端口 4840）。本工程 Server 编译时
//! 开了 `UA_ENABLE_DISCOVERY`，自己就能充当小型 LDS：接受 RegisterServer、
//! 在 FindServers 里返回注册进来的服务器清单。

use crate::client::discovery::{EndpointInfo, discover_endpoints};
use crate::mdns::advertise_target;
use anyhow::{Context, Result, bail, ensure};
pub use comm_config::LdsConfig;
use open62541_sys as sys;
use std::{
    ffi::{CStr, CString},
    net::IpAddr,
    ptr,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

/// FindServers 返回的一条服务器记录（`UA_ApplicationDescription`）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LdsServer {
    pub server_uri: String,
    pub product_uri: String,
    /// 本地化名称清单（可能多语言）。
    pub names: Vec<String>,
    /// `Server` / `Client` / `ClientAndServer` / `DiscoveryServer`。
    pub application_type: String,
    pub discovery_urls: Vec<String>,
}

impl LdsServer {
    /// 展示名：第一个非空本地化名称，缺省回退 server_uri。
    pub fn display_name(&self) -> &str {
        self.names
            .iter()
            .find(|name| !name.is_empty())
            .map_or(&self.server_uri, String::as_str)
    }
}

/// FindServersOnNetwork 返回的一条 mDNS 记录（`UA_ServerOnNetwork`，仅 LDS-ME 支持）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LdsNetworkRecord {
    pub record_id: u32,
    pub server_name: String,
    pub discovery_url: String,
    pub capabilities: Vec<String>,
}

/// RegisterServer 请求携带的服务器信息。
#[derive(Clone, Debug)]
pub struct LdsRegistrationInfo {
    pub server_uri: String,
    pub product_uri: String,
    pub server_name: String,
    pub discovery_urls: Vec<String>,
    /// `false` 表示注销（LDS 立即删除该记录）。
    pub is_online: bool,
}

/// LDS 查询到的一台设备：服务器记录 + 对其 discoveryUrl 补做的 `GetEndpoints`。
#[derive(Clone, Debug)]
pub struct LdsDevice {
    pub server_uri: String,
    pub name: String,
    /// 供 TUI 直接连接的端点 URL（该记录的第一个 discoveryUrl）。
    pub endpoint: String,
    /// `GetEndpoints` 拿到的端点清单；对端拒绝/超时时为空。
    pub endpoints: Vec<EndpointInfo>,
}

impl LdsDevice {
    pub fn policy_label(&self) -> String {
        self.endpoints
            .first()
            .map(EndpointInfo::policy_label)
            .unwrap_or_else(|| "未知策略".to_owned())
    }

    pub fn summary(&self) -> String {
        format!("{}  [LDS · {}]", self.endpoint, self.name)
    }
}

/// 一次 LDS 查询的结果。
#[derive(Clone, Debug)]
pub struct LdsReport {
    pub lds_url: String,
    /// FindServers 往返耗时（不含逐台补 GetEndpoints）。
    pub elapsed: Duration,
    pub devices: Vec<LdsDevice>,
}

impl LdsReport {
    pub fn summary(&self) -> String {
        format!(
            "LDS {} → {} server(s), {}ms",
            self.lds_url,
            self.devices.len(),
            self.elapsed.as_millis()
        )
    }
}

// ---------------------------------------------------------------------------
// 原始 FFI 辅助
// ---------------------------------------------------------------------------

/// 独立阻塞客户端：RAII 管理 `UA_Client`，默认 None/None 匿名配置。
/// 静默 logger：open62541 的 `UA_ClientConfig_setDefault` 在 logging 为空时会装一个
/// 直接向 stdout 打印的 C 日志器；TUI 后台轮询 LDS 时这些日志会打到终端破坏界面。
/// 预先塞入 `log = None` 的静态 logger，让 open62541 跳过所有日志（无堆分配、无泄漏）。
pub(crate) struct NoopLogger(sys::UA_Logger);

// SAFETY: 结构只含空函数指针与空上下文；open62541 在 `log` 为空时直接跳过，不会写入。
unsafe impl Sync for NoopLogger {}

static NOOP_LOGGER: NoopLogger = NoopLogger(sys::UA_Logger {
    log: None,
    context: ptr::null_mut(),
    clear: None,
});

/// 返回静默 logger 指针，供原生 `UA_ServerConfig` / `UA_ClientConfig` 在
/// `setMinimal` / `setDefault` 之前写入 `logging`，避免 C 默认日志器向 stdout 刷屏。
pub(crate) fn noop_logger() -> *mut sys::UA_Logger {
    &NOOP_LOGGER.0 as *const sys::UA_Logger as *mut sys::UA_Logger
}

struct RawClient(*mut sys::UA_Client);

impl RawClient {
    fn new(timeout: Duration) -> Result<Self> {
        unsafe {
            // 注意：`UA_Client_newWithConfig` 浅拷贝配置并把指针所有权交给 client，
            // 成功创建后不能对栈上的 config 调 `UA_ClientConfig_clear`。
            let mut config = sys::UA_ClientConfig {
                logging: noop_logger(),
                ..Default::default()
            };
            let status = sys::UA_ClientConfig_setDefault(&mut config);
            if status != sys::UA_STATUSCODE_GOOD {
                sys::UA_ClientConfig_clear(&mut config);
                bail!("初始化客户端配置失败: {}", status_name(status));
            }
            config.timeout = u32::try_from(timeout.as_millis()).unwrap_or(u32::MAX);
            let client = sys::UA_Client_newWithConfig(&config);
            ensure!(!client.is_null(), "UA_Client_newWithConfig 返回空指针");
            Ok(Self(client))
        }
    }

    /// 只建 SecureChannel，不建会话：发现服务不需要会话。
    fn connect_secure_channel(&self, url: &CStr) -> Result<()> {
        let status = unsafe { sys::UA_Client_connectSecureChannel(self.0, url.as_ptr()) };
        ensure!(
            status == sys::UA_STATUSCODE_GOOD,
            "连接 LDS SecureChannel 失败: {}",
            status_name(status)
        );
        Ok(())
    }
}

impl Drop for RawClient {
    fn drop(&mut self) {
        unsafe {
            sys::UA_Client_disconnect(self.0);
            sys::UA_Client_delete(self.0);
        }
    }
}

fn status_name(status: sys::UA_StatusCode) -> String {
    unsafe { CStr::from_ptr(sys::UA_StatusCode_name(status)) }
        .to_string_lossy()
        .into_owned()
}

/// `UA_String` → Rust String（空串/空指针都归一为空）。
unsafe fn ua_string(value: &sys::UA_String) -> String {
    if value.data.is_null() || value.length == 0 {
        return String::new();
    }
    String::from_utf8_lossy(unsafe { std::slice::from_raw_parts(value.data, value.length) })
        .into_owned()
}

/// Rust &str → 新分配的 `UA_String`（调用方负责 `UA_String_clear`）。
unsafe fn ua_string_from(value: &str) -> Result<sys::UA_String> {
    let cstr = CString::new(value).context("字符串包含 NUL 字节")?;
    Ok(unsafe { sys::UA_String_fromChars(cstr.as_ptr()) })
}

fn endpoint_cstring(url: &str) -> Result<CString> {
    CString::new(url).with_context(|| format!("端点 URL 包含 NUL 字节: {url}"))
}

fn application_type_label(value: sys::UA_ApplicationType) -> &'static str {
    match value {
        sys::UA_ApplicationType::UA_APPLICATIONTYPE_SERVER => "Server",
        sys::UA_ApplicationType::UA_APPLICATIONTYPE_CLIENT => "Client",
        sys::UA_ApplicationType::UA_APPLICATIONTYPE_CLIENTANDSERVER => "ClientAndServer",
        sys::UA_ApplicationType::UA_APPLICATIONTYPE_DISCOVERYSERVER => "DiscoveryServer",
        _ => "Unknown",
    }
}

// ---------------------------------------------------------------------------
// 三个发现服务（阻塞；异步调用方放 spawn_blocking）
// ---------------------------------------------------------------------------

/// 向 LDS 发 FindServers，返回其登记的服务器清单（含 LDS 自身）。
pub fn find_servers(lds_url: &str, timeout: Duration) -> Result<Vec<LdsServer>> {
    let url = endpoint_cstring(lds_url)?;
    let client = RawClient::new(timeout)?;
    let mut size: usize = 0;
    let mut array: *mut sys::UA_ApplicationDescription = ptr::null_mut();
    // findServers 内部会在未连接时自动建 SecureChannel。
    let status = unsafe {
        sys::UA_Client_findServers(
            client.0,
            url.as_ptr(),
            0,
            ptr::null_mut(),
            0,
            ptr::null_mut(),
            &mut size,
            &mut array,
        )
    };
    ensure!(
        status == sys::UA_STATUSCODE_GOOD,
        "FindServers 失败: {}",
        status_name(status)
    );

    let mut servers = Vec::with_capacity(size);
    if !array.is_null() {
        for index in 0..size {
            let description = unsafe { &*array.add(index) };
            // ApplicationDescription 只带一个本地化名称。
            let names = vec![unsafe { ua_string(&description.applicationName.text) }];
            let discovery_urls = unsafe {
                std::slice::from_raw_parts(description.discoveryUrls, description.discoveryUrlsSize)
            }
            .iter()
            .map(|value| unsafe { ua_string(value) })
            .filter(|value| !value.is_empty())
            .collect();
            servers.push(LdsServer {
                server_uri: unsafe { ua_string(&description.applicationUri) },
                product_uri: unsafe { ua_string(&description.productUri) },
                names,
                application_type: application_type_label(description.applicationType.clone())
                    .to_owned(),
                discovery_urls,
            });
        }
        unsafe {
            sys::UA_Array_delete(
                array.cast(),
                size,
                &sys::UA_TYPES[sys::UA_TYPES_APPLICATIONDESCRIPTION as usize],
            );
        }
    }
    Ok(servers)
}

/// 向 LDS-ME 发 FindServersOnNetwork。普通 LDS（无多播）会返回
/// `BadServiceUnsupported`，调用方按「不支持」降级即可，不算故障。
pub fn find_servers_on_network(
    lds_url: &str,
    max_records: u32,
    timeout: Duration,
) -> Result<Vec<LdsNetworkRecord>> {
    let url = endpoint_cstring(lds_url)?;
    let client = RawClient::new(timeout)?;
    let mut size: usize = 0;
    let mut array: *mut sys::UA_ServerOnNetwork = ptr::null_mut();
    let status = unsafe {
        sys::UA_Client_findServersOnNetwork(
            client.0,
            url.as_ptr(),
            0,
            max_records,
            0,
            ptr::null_mut(),
            &mut size,
            &mut array,
        )
    };
    ensure!(
        status == sys::UA_STATUSCODE_GOOD,
        "FindServersOnNetwork 失败: {}",
        status_name(status)
    );

    let mut records = Vec::with_capacity(size);
    if !array.is_null() {
        for index in 0..size {
            let record = unsafe { &*array.add(index) };
            records.push(LdsNetworkRecord {
                record_id: record.recordId,
                server_name: unsafe { ua_string(&record.serverName) },
                discovery_url: unsafe { ua_string(&record.discoveryUrl) },
                capabilities: unsafe {
                    std::slice::from_raw_parts(
                        record.serverCapabilities,
                        record.serverCapabilitiesSize,
                    )
                }
                .iter()
                .map(|value| unsafe { ua_string(value) })
                .collect(),
            });
        }
        unsafe {
            sys::UA_Array_delete(
                array.cast(),
                size,
                &sys::UA_TYPES[sys::UA_TYPES_SERVERONNETWORK as usize],
            );
        }
    }
    Ok(records)
}

/// RegisterServer 异步回调上下文：只取服务结果码。
struct RegisterContext {
    done: bool,
    status: sys::UA_StatusCode,
}

unsafe extern "C" fn register_callback(
    _client: *mut sys::UA_Client,
    userdata: *mut std::ffi::c_void,
    _request_id: sys::UA_UInt32,
    response: *mut std::ffi::c_void,
) {
    let context = unsafe { &mut *userdata.cast::<RegisterContext>() };
    let response = unsafe { &*response.cast::<sys::UA_RegisterServerResponse>() };
    context.status = response.responseHeader.serviceResult;
    context.done = true;
}

/// 向 LDS 发一次 RegisterServer（`is_online = false` 即注销）。
///
/// 安全封装未导出该服务，这里用 `__UA_Client_AsyncService` + `UA_Client_run_iterate`
/// 组成同步调用；只建 SecureChannel，不建会话。
pub fn register_server(
    lds_url: &str,
    registration: &LdsRegistrationInfo,
    timeout: Duration,
) -> Result<()> {
    ensure!(
        !registration.discovery_urls.is_empty(),
        "RegisterServer 至少需要一个 discoveryUrl"
    );
    let url = endpoint_cstring(lds_url)?;
    let client = RawClient::new(timeout)?;
    client.connect_secure_channel(&url)?;

    unsafe {
        // 请求体的 UA_String 都是新分配的副本，结束后统一 clear。
        let mut server: sys::UA_RegisteredServer = std::mem::zeroed();
        sys::UA_RegisteredServer_init(&mut server);
        server.serverUri = ua_string_from(&registration.server_uri)?;
        server.productUri = ua_string_from(&registration.product_uri)?;
        server.serverType = sys::UA_ApplicationType::UA_APPLICATIONTYPE_SERVER;
        server.isOnline = registration.is_online;

        let mut names = vec![sys::UA_LocalizedText {
            locale: ua_string_from("")?,
            text: ua_string_from(&registration.server_name)?,
        }];
        server.serverNames = names.as_mut_ptr();
        server.serverNamesSize = names.len();

        let mut urls: Vec<sys::UA_String> = registration
            .discovery_urls
            .iter()
            .map(|value| ua_string_from(value))
            .collect::<Result<_>>()?;
        server.discoveryUrls = urls.as_mut_ptr();
        server.discoveryUrlsSize = urls.len();

        let mut request: sys::UA_RegisterServerRequest = std::mem::zeroed();
        sys::UA_RegisterServerRequest_init(&mut request);
        request.requestHeader.timeoutHint = u32::try_from(timeout.as_millis()).unwrap_or(u32::MAX);
        request.server = server;

        let mut context = RegisterContext {
            done: false,
            status: sys::UA_STATUSCODE_GOOD,
        };
        let mut request_id: sys::UA_UInt32 = 0;
        let status = sys::__UA_Client_AsyncService(
            client.0,
            (&request as *const sys::UA_RegisterServerRequest).cast(),
            &sys::UA_TYPES[sys::UA_TYPES_REGISTERSERVERREQUEST as usize],
            Some(register_callback),
            &sys::UA_TYPES[sys::UA_TYPES_REGISTERSERVERRESPONSE as usize],
            (&mut context as *mut RegisterContext).cast(),
            &mut request_id,
        );

        // 请求已同步编码进发送缓冲，字符串副本可以在退出前统一释放。
        let result = if status != sys::UA_STATUSCODE_GOOD {
            Err(anyhow::anyhow!(
                "发送 RegisterServer 失败: {}",
                status_name(status)
            ))
        } else {
            // 多留 1s 余量：timeoutHint 是服务端提示，本端轮询窗口略宽。
            let deadline = Instant::now() + timeout + Duration::from_secs(1);
            while !context.done && Instant::now() < deadline {
                let iterate = sys::UA_Client_run_iterate(client.0, 50);
                if iterate != sys::UA_STATUSCODE_GOOD {
                    break;
                }
            }
            if !context.done {
                Err(anyhow::anyhow!("等待 RegisterServer 响应超时"))
            } else if context.status != sys::UA_STATUSCODE_GOOD {
                Err(anyhow::anyhow!(
                    "RegisterServer 被拒绝: {}",
                    status_name(context.status)
                ))
            } else {
                Ok(())
            }
        };

        sys::UA_String_clear(&mut request.server.serverUri);
        sys::UA_String_clear(&mut request.server.productUri);
        for name in &mut names {
            sys::UA_String_clear(&mut name.locale);
            sys::UA_String_clear(&mut name.text);
        }
        for value in &mut urls {
            sys::UA_String_clear(value);
        }
        result
    }
}

// ---------------------------------------------------------------------------
// 异步查询（Client 侧）
// ---------------------------------------------------------------------------

/// 查询 LDS 并对每台服务器补 `GetEndpoints`（供 TUI 分组展示）。
///
/// 同一 discoveryUrl 只探一次；补端点失败降级为空清单，不影响设备条目。
pub async fn query_lds(config: &LdsConfig, endpoint_timeout: Duration) -> Result<LdsReport> {
    let lds_url = config.url();
    let timeout = config.timeout();

    let url_for_query = lds_url.clone();
    let started = Instant::now();
    let servers = tokio::task::spawn_blocking(move || find_servers(&url_for_query, timeout))
        .await
        .context("LDS 查询任务异常退出")??;
    let elapsed = started.elapsed();

    let devices = futures_util::future::join_all(servers.into_iter().filter_map(|server| {
        let endpoint = server.discovery_urls.first()?.clone();
        Some(async move {
            let endpoints = discover_endpoints(&endpoint, endpoint_timeout)
                .await
                .unwrap_or_default();
            LdsDevice {
                name: server.display_name().to_owned(),
                server_uri: server.server_uri,
                endpoint,
                endpoints,
            }
        })
    }))
    .await;

    Ok(LdsReport {
        lds_url,
        elapsed,
        devices,
    })
}

// ---------------------------------------------------------------------------
// 周期注册（Server 侧）
// ---------------------------------------------------------------------------

/// 一个连接的 LDS 周期注册句柄：后台线程按间隔重发 RegisterServer，
/// Drop 时停线程并向 LDS 注销（`is_online = false`）。
pub struct LdsRegistration {
    stop: Arc<AtomicBool>,
    worker: Option<std::thread::JoinHandle<()>>,
    lds_url: String,
    info: LdsRegistrationInfo,
    timeout: Duration,
}

impl LdsRegistration {
    /// 启动周期注册线程；首次注册立即执行，失败只打日志、按间隔重试。
    pub fn start(config: &LdsConfig, info: LdsRegistrationInfo) -> Self {
        let lds_url = config.url();
        let timeout = config.timeout();
        let interval = config.register_interval();
        let stop = Arc::new(AtomicBool::new(false));

        let worker_stop = Arc::clone(&stop);
        let worker_url = lds_url.clone();
        let worker_info = info.clone();
        let worker = std::thread::spawn(move || {
            let mut last_ok = false;
            while !worker_stop.load(Ordering::Relaxed) {
                let outcome = register_server(&worker_url, &worker_info, timeout);
                match (&outcome, last_ok) {
                    (Ok(()), false) => {
                        comm_core::log_out!(
                            "[LDS] 已注册 {} → {worker_url}",
                            worker_info.server_uri
                        );
                    }
                    (Err(error), true) => {
                        comm_core::log_err!("[LDS] 注册中断（{worker_url}）: {error:#}");
                    }
                    (Err(error), false) => {
                        comm_core::log_err!("[LDS] 注册失败（{worker_url}）: {error:#}");
                    }
                    (Ok(()), true) => {}
                }
                last_ok = outcome.is_ok();

                // 分片睡眠，停机时最多等 200ms 就能退出。
                let mut slept = Duration::ZERO;
                while slept < interval && !worker_stop.load(Ordering::Relaxed) {
                    let step = Duration::from_millis(200).min(interval - slept);
                    std::thread::sleep(step);
                    slept += step;
                }
            }
        });

        Self {
            stop,
            worker: Some(worker),
            lds_url,
            info,
            timeout,
        }
    }
}

impl Drop for LdsRegistration {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
        // 注销是 best-effort：LDS 不可达时记录靠 TTL 过期兜底。
        let offline = LdsRegistrationInfo {
            is_online: false,
            ..self.info.clone()
        };
        if let Err(error) = register_server(&self.lds_url, &offline, self.timeout) {
            comm_core::log_err!("[LDS] 注销失败（{}）: {error:#}", self.lds_url);
        }
    }
}

/// 为所有启用了 `discovery.lds` 的 Server 连接启动周期注册（best-effort）。
///
/// 返回的句柄必须活到这一代 Server 结束（Drop 时注销）。
/// discoveryUrl 里的通配地址（`0.0.0.0` / `::`）换成本机真实地址，
/// 否则注册出去的 URL 别人连不上。
pub fn register_servers(connections: &comm_config::OpcuaConnections) -> Vec<LdsRegistration> {
    connections
        .iter()
        .filter_map(|connection| {
            let config = connection
                .opcua
                .discovery
                .as_ref()
                .and_then(|discovery| discovery.lds.as_ref())
                .filter(|lds| lds.enabled)?;

            let discovery_urls = match advertise_target(&connection.opcua.endpoint) {
                Ok(target) => target
                    .addresses
                    .iter()
                    .map(|address| match address {
                        IpAddr::V4(address) => {
                            format!("opc.tcp://{address}:{}", target.port)
                        }
                        IpAddr::V6(address) => {
                            format!("opc.tcp://[{address}]:{}", target.port)
                        }
                    })
                    .collect(),
                Err(error) => {
                    comm_core::log_err!("[LDS] 解析注册端点失败（{}）: {error:#}", connection.id);
                    return None;
                }
            };

            let info = LdsRegistrationInfo {
                server_uri: connection.opcua.application_uri.clone(),
                product_uri: connection.opcua.application_uri.clone(),
                server_name: connection.id.clone(),
                discovery_urls,
                is_online: true,
            };
            Some(LdsRegistration::start(config, info))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::{LdsConfig, LdsDevice, LdsReport, LdsServer};
    use std::time::Duration;

    #[test]
    fn lds_config_defaults_and_clamps() {
        let config = LdsConfig::default();
        assert_eq!(config.url(), "opc.tcp://127.0.0.1:4840");
        assert_eq!(config.timeout(), Duration::from_secs(3));
        assert_eq!(config.register_interval(), Duration::from_secs(30));
        assert_eq!(config.max_records(), 100);

        let tuned = LdsConfig {
            enabled: true,
            url: Some(" opc.tcp://10.0.0.5:4840 ".into()),
            timeout_ms: Some(1),
            register_interval_secs: Some(1),
            max_records: Some(0),
        };
        assert_eq!(tuned.url(), "opc.tcp://10.0.0.5:4840");
        assert_eq!(tuned.timeout(), Duration::from_millis(100));
        assert_eq!(tuned.register_interval(), Duration::from_secs(5));
        assert_eq!(tuned.max_records(), 1);
    }

    #[test]
    fn display_name_falls_back_to_server_uri() {
        let server = LdsServer {
            server_uri: "urn:lab:server".into(),
            product_uri: String::new(),
            names: vec![String::new(), "车间服务器".into()],
            application_type: "Server".into(),
            discovery_urls: vec!["opc.tcp://127.0.0.1:8840".into()],
        };
        assert_eq!(server.display_name(), "车间服务器");

        let unnamed = LdsServer {
            names: vec![],
            ..server
        };
        assert_eq!(unnamed.display_name(), "urn:lab:server");
    }

    #[test]
    fn report_summary_counts_devices() {
        let report = LdsReport {
            lds_url: "opc.tcp://127.0.0.1:4840".into(),
            elapsed: Duration::from_millis(12),
            devices: vec![LdsDevice {
                server_uri: "urn:lab:server".into(),
                name: "lab".into(),
                endpoint: "opc.tcp://127.0.0.1:8840".into(),
                endpoints: vec![],
            }],
        };
        assert_eq!(
            report.summary(),
            "LDS opc.tcp://127.0.0.1:4840 → 1 server(s), 12ms"
        );
    }

    #[test]
    fn register_requires_discovery_url() {
        let info = super::LdsRegistrationInfo {
            server_uri: "urn:lab:server".into(),
            product_uri: "urn:lab:server".into(),
            server_name: "lab".into(),
            discovery_urls: vec![],
            is_online: true,
        };
        let error = super::register_server("opc.tcp://127.0.0.1:1", &info, Duration::from_secs(1))
            .unwrap_err();
        assert!(error.to_string().contains("discoveryUrl"));
    }
}
