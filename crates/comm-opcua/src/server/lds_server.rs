//! 内置 LDS：进程内再起一台 `applicationType = DiscoveryServer` 的 OPC UA Server。
//!
//! open62541 的 RegisterServer / FindServersOnNetwork 只对
//! `DiscoveryServer` 类型的服务端开放，普通数据 Server 一律回
//! `BadServiceUnsupported`。所以内置 LDS 必须是一个**独立实例**、监听独立端口，
//! 不能和主 Server 共用同一个 `UA_Server`。
//!
//! LDS 不承载业务点位，生命周期跟随进程：启动时改 `applicationType`，
//! 注册记录按 `cleanup_timeout_secs` 过期清理（0 表示不清理）。
//!
//! open62541 的 `Service_FindServers` 在请求带 `endpointUrl` 时（UaExpert 等标准
//! 客户端都会带）会把返回结果里**所有**服务器的 discoveryUrls 覆盖成该请求 URL，
//! 导致客户端通过 LDS 找到的服务器全都指向 LDS 端口。这里在进程内替换 FindServers
//! 服务回调：对内置 LDS 的请求清空副本里的 `endpointUrl` 再交给 open62541，
//! 保留各注册服务器真实的 discoveryUrls。

use crate::mdns::advertise_target;
use anyhow::{Context, Result, bail};
use comm_config::LdsServerConfig;
use open62541_sys::{self as sys, UA_NS0ID_FINDSERVERSREQUEST_ENCODING_DEFAULTBINARY};
use std::{
    ffi::{CString, c_void},
    net::SocketAddr,
    ptr,
    sync::{
        Arc, Once,
        atomic::{AtomicBool, AtomicPtr, Ordering},
    },
    thread::{self, JoinHandle},
    time::Duration,
};

type ServiceCallback =
    unsafe extern "C" fn(*mut c_void, *mut c_void, *const c_void, *mut c_void) -> bool;

/// open62541 内部 `UA_ServiceDescription` 的内存布局（`UA_ENABLE_DIAGNOSTICS=ON`）。
#[repr(C)]
struct ServiceDescription {
    request_type_id: u32,
    counter_offset: u16,
    session_required: bool,
    service_callback: Option<ServiceCallback>,
    request_type: *const c_void,
    response_type: *const c_void,
}

unsafe extern "C" {
    fn getServiceDescription(request_type_id: u32) -> *mut ServiceDescription;
}

static PATCH_FIND_SERVERS: Once = Once::new();
static ORIGINAL_FIND_SERVERS: AtomicPtr<c_void> = AtomicPtr::new(ptr::null_mut());
static LDS_SERVER: AtomicPtr<c_void> = AtomicPtr::new(ptr::null_mut());

/// 替换全局 FindServers 回调；只有内置 LDS 请求会去掉 `endpointUrl`。
fn patch_find_servers() {
    PATCH_FIND_SERVERS.call_once(|| unsafe {
        let description = getServiceDescription(UA_NS0ID_FINDSERVERSREQUEST_ENCODING_DEFAULTBINARY);
        if description.is_null() {
            return;
        }
        if let Some(original) = (*description).service_callback {
            ORIGINAL_FIND_SERVERS.store(original as *mut c_void, Ordering::Release);
        }
        (*description).service_callback = Some(lds_find_servers);
    });
}

unsafe extern "C" fn lds_find_servers(
    server: *mut c_void,
    session: *mut c_void,
    request: *const c_void,
    response: *mut c_void,
) -> bool {
    let original = ORIGINAL_FIND_SERVERS.load(Ordering::Acquire);
    if original.is_null() {
        return false;
    }
    let original: ServiceCallback = unsafe { std::mem::transmute(original) };
    let lds_server = LDS_SERVER.load(Ordering::Acquire);
    if request.is_null() || lds_server.is_null() || server != lds_server {
        return unsafe { original(server, session, request, response) };
    }
    let request = unsafe { &*(request.cast::<sys::UA_FindServersRequest>()) };
    // 浅拷贝请求只改 endpointUrl，不接管原请求的堆内存；原回调不会修改请求。
    let mut sanitized = unsafe { ptr::read(request) };
    sanitized.endpointUrl = sys::UA_String {
        length: 0,
        data: ptr::null_mut(),
    };
    unsafe {
        original(
            server,
            session,
            (&sanitized as *const sys::UA_FindServersRequest).cast(),
            response,
        )
    }
}

/// 替换 LDS 的 discoveryUrls，避免对远端宣告 `.local` 这类不可解析主机名。
unsafe fn replace_discovery_urls(server: *mut sys::UA_Server, port: u16) -> Result<()> {
    let mut urls = advertise_target(&format!("opc.tcp://0.0.0.0:{port}"))
        .map(|target| {
            target
                .addresses
                .into_iter()
                .map(|address| format!("opc.tcp://{}", SocketAddr::new(address, port)))
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    if urls.is_empty() {
        urls.push(format!("opc.tcp://127.0.0.1:{port}"));
    }
    let c_urls = urls
        .iter()
        .map(|url| CString::new(url.as_str()))
        .collect::<std::result::Result<Vec<_>, _>>()
        .context("LDS discoveryUrl 不能包含 NUL")?;
    let string_type = unsafe { &sys::UA_TYPES[sys::UA_TYPES_STRING as usize] };
    let array = unsafe { sys::UA_Array_new(c_urls.len(), string_type) }.cast::<sys::UA_String>();
    anyhow::ensure!(!array.is_null(), "分配 LDS discoveryUrls 失败");
    for (index, url) in c_urls.iter().enumerate() {
        unsafe {
            *array.add(index) = sys::UA_String_fromChars(url.as_ptr());
        }
    }
    unsafe {
        let config_ptr = sys::UA_Server_getConfig(server);
        let description = &mut (*config_ptr).applicationDescription;
        if !description.discoveryUrls.is_null() {
            sys::UA_Array_delete(
                description.discoveryUrls.cast(),
                description.discoveryUrlsSize,
                string_type,
            );
        }
        description.discoveryUrls = array;
        description.discoveryUrlsSize = urls.len();
    }
    Ok(())
}

/// 裸指针跨线程搬运：UA_Server 只被 worker 线程 iterate，Drop 在 join 后清理。
struct ServerPtr(*mut sys::UA_Server);
unsafe impl Send for ServerPtr {}

/// 运行中的内置 LDS；Drop 时停止 iterate 并释放 `UA_Server`。
pub struct LdsServer {
    stop: Arc<AtomicBool>,
    worker: Option<JoinHandle<()>>,
    endpoint: String,
}

impl LdsServer {
    /// 按配置启动 LDS；端口被占用/启动失败会直接返回错误。
    pub fn start(config: &LdsServerConfig) -> Result<Self> {
        anyhow::ensure!(config.enabled, "LDS 未启用（lds_server.enabled = false）");
        let port = config.port();
        let application_uri =
            CString::new(config.application_uri()).context("LDS application_uri 不能包含 NUL")?;
        let stop = Arc::new(AtomicBool::new(false));
        let worker_stop = Arc::clone(&stop);

        // 创建与 startup 在调用线程完成，确保端口就绪后才返回。
        let server = unsafe {
            let server = sys::UA_Server_new();
            anyhow::ensure!(!server.is_null(), "UA_Server_new 返回空指针");

            let config_ptr = sys::UA_Server_getConfig(server);
            anyhow::ensure!(!config_ptr.is_null(), "UA_Server_getConfig 返回空指针");
            let status = sys::UA_ServerConfig_setMinimal(config_ptr, port, ptr::null());
            if status != sys::UA_STATUSCODE_GOOD {
                sys::UA_Server_delete(server);
                bail!("初始化 LDS 配置失败（端口 {port}）: {status:#x}");
            }

            let description = &mut (*config_ptr).applicationDescription;
            description.applicationType =
                sys::UA_ApplicationType::UA_APPLICATIONTYPE_DISCOVERYSERVER;
            sys::UA_String_clear(&mut description.applicationUri);
            description.applicationUri = sys::UA_String_fromChars(application_uri.as_ptr());

            // 过期清理交给 open62541 的 DiscoveryManager：注册记录超过 TTL 未刷新就删除。
            (*config_ptr).discoveryCleanupTimeout = config.cleanup_timeout_secs();

            patch_find_servers();
            LDS_SERVER.store(server.cast(), Ordering::Release);

            let status = sys::UA_Server_run_startup(server);
            if status != sys::UA_STATUSCODE_GOOD {
                LDS_SERVER.store(ptr::null_mut(), Ordering::Release);
                sys::UA_Server_delete(server);
                bail!("LDS 启动失败（端口 {port}）: {status:#x}");
            }
            // startup 会把监听地址（主机名 .local）自动加入 discoveryUrls，替换成本机可达地址。
            if let Err(error) = replace_discovery_urls(server, port) {
                LDS_SERVER.store(ptr::null_mut(), Ordering::Release);
                sys::UA_Server_run_shutdown(server);
                sys::UA_Server_delete(server);
                return Err(error);
            }
            ServerPtr(server)
        };

        let worker = thread::spawn(move || {
            // 先整体搬进闭包再解构：直接解构会让闭包按字段捕获裸指针，绕过 Send 包装。
            let server = server;
            let ServerPtr(server) = server;
            while !worker_stop.load(Ordering::Relaxed) {
                unsafe { sys::UA_Server_run_iterate(server, false) };
                thread::sleep(Duration::from_millis(10));
            }
            unsafe {
                sys::UA_Server_run_shutdown(server);
                sys::UA_Server_delete(server);
            }
        });

        Ok(Self {
            stop,
            worker: Some(worker),
            endpoint: format!("opc.tcp://127.0.0.1:{port}"),
        })
    }

    /// LDS 端点；只用于日志与同进程内的自动注册。
    #[must_use]
    pub fn endpoint(&self) -> &str {
        &self.endpoint
    }
}

impl Drop for LdsServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::LdsServer;
    use comm_config::LdsServerConfig;
    use std::{net::TcpListener, time::Duration};

    fn free_port() -> u16 {
        TcpListener::bind("127.0.0.1:0")
            .expect("绑定临时端口失败")
            .local_addr()
            .expect("读取临时端口失败")
            .port()
    }

    #[test]
    fn starts_and_stops_on_a_free_port() {
        let port = free_port();
        let config = LdsServerConfig {
            enabled: true,
            port: Some(port),
            application_uri: Some("urn:test:lds".into()),
            cleanup_timeout_secs: Some(60),
        };
        let server = LdsServer::start(&config).expect("启动 LDS 失败");
        assert_eq!(server.endpoint(), format!("opc.tcp://127.0.0.1:{port}"));
        drop(server);
        // 端口应释放，可以再次绑定。
        std::thread::sleep(Duration::from_millis(100));
        TcpListener::bind(("127.0.0.1", port)).expect("LDS 停止后端口未释放");
    }
}
