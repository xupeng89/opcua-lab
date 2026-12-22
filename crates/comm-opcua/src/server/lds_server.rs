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
    io::ErrorKind,
    net::{SocketAddr, TcpListener},
    ptr,
    sync::{
        Arc, Once,
        atomic::{AtomicBool, AtomicPtr, Ordering},
    },
    thread::{self, JoinHandle},
    time::Duration,
};

use super::service_hook::{ServiceCallback, replace_service_callback};

static PATCH_FIND_SERVERS: Once = Once::new();
static ORIGINAL_FIND_SERVERS: AtomicPtr<c_void> = AtomicPtr::new(ptr::null_mut());
static LDS_SERVER: AtomicPtr<c_void> = AtomicPtr::new(ptr::null_mut());
/// 进程内单例标记：同一进程里同时只允许一个运行中的内置 LDS。
static LDS_ACTIVE: AtomicBool = AtomicBool::new(false);

/// 进程内单例占用；Drop 时释放，允许停止后再次启动。
struct LdsActiveGuard;

impl LdsActiveGuard {
    fn acquire() -> Result<Self> {
        LDS_ACTIVE
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .map(|_| Self)
            .map_err(|_| anyhow::anyhow!("内置 LDS 已在运行，不能重复开启"))
    }
}

impl Drop for LdsActiveGuard {
    fn drop(&mut self) {
        LDS_ACTIVE.store(false, Ordering::Release);
    }
}

/// open62541 的监听 socket 带 `SO_REUSEPORT`：同一端口再起一台 UA_Server 不会报错，
/// 而是两台实例抢连接。启动前用普通 bind 探一次端口，确保同一主机只有一个内置 LDS。
fn ensure_port_free(port: u16) -> Result<()> {
    match TcpListener::bind(("0.0.0.0", port)) {
        Ok(listener) => {
            drop(listener);
            Ok(())
        }
        Err(error) if error.kind() == ErrorKind::AddrInUse => {
            bail!("内置 LDS 端口 {port} 已被占用，同一主机不能重复开启 LDS")
        }
        Err(error) => Err(error).with_context(|| format!("检查内置 LDS 端口 {port} 失败")),
    }
}

/// 替换全局 FindServers 回调；只有内置 LDS 请求会去掉 `endpointUrl`。
fn patch_find_servers() {
    PATCH_FIND_SERVERS.call_once(|| unsafe {
        if let Some(original) = replace_service_callback(
            UA_NS0ID_FINDSERVERSREQUEST_ENCODING_DEFAULTBINARY,
            lds_find_servers,
        ) {
            ORIGINAL_FIND_SERVERS.store(original as *mut c_void, Ordering::Release);
        }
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
    /// 进程内单例占用；必须放在最后，等 worker join 完、端口释放后才释放标记。
    _active: LdsActiveGuard,
}

impl LdsServer {
    /// 按配置启动 LDS；端口被占用/启动失败会直接返回错误。
    ///
    /// 同一进程只允许一个运行中的内置 LDS（重复调用返回错误）；
    /// 启动前还会探测端口，避免跨进程用 `SO_REUSEPORT` 静默叠起第二台 LDS。
    pub fn start(config: &LdsServerConfig) -> Result<Self> {
        anyhow::ensure!(config.enabled, "LDS 未启用（lds_server.enabled = false）");
        let active = LdsActiveGuard::acquire()?;
        let port = config.port();
        ensure_port_free(port)?;
        let application_uri =
            CString::new(config.application_uri()).context("LDS application_uri 不能包含 NUL")?;
        let stop = Arc::new(AtomicBool::new(false));
        let worker_stop = Arc::clone(&stop);

        // 创建与 startup 在调用线程完成，确保端口就绪后才返回。
        let server = unsafe {
            // 先自行建 config 并写入静默 logger：UA_Server_new() 会内置 C stdout 日志器，
            // TUI 每 2 秒轮询一次 FindServers 会把这部分日志刷进 Server log 面板。
            // `UA_Server_newWithConfig` 会浅拷贝并接管 config 的全部堆资源。
            let mut server_config = sys::UA_ServerConfig {
                logging: crate::lds::noop_logger(),
                ..Default::default()
            };
            let status = sys::UA_ServerConfig_setMinimal(&mut server_config, port, ptr::null());
            if status != sys::UA_STATUSCODE_GOOD {
                sys::UA_ServerConfig_clear(&mut server_config);
                bail!("初始化 LDS 配置失败（端口 {port}）: {status:#x}");
            }

            let description = &mut server_config.applicationDescription;
            description.applicationType =
                sys::UA_ApplicationType::UA_APPLICATIONTYPE_DISCOVERYSERVER;
            sys::UA_String_clear(&mut description.applicationUri);
            description.applicationUri = sys::UA_String_fromChars(application_uri.as_ptr());

            // 过期清理交给 open62541 的 DiscoveryManager：注册记录超过 TTL 未刷新就删除。
            server_config.discoveryCleanupTimeout = config.cleanup_timeout_secs();

            let server = sys::UA_Server_newWithConfig(&mut server_config);
            if server.is_null() {
                bail!("UA_Server_newWithConfig 返回空指针");
            }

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
            _active: active,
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
    use std::{
        net::TcpListener,
        sync::{Mutex, MutexGuard},
        time::Duration,
    };

    /// 内置 LDS 有进程级单例标记，模块内用例必须串行，避免并发互相占用。
    fn test_lock() -> MutexGuard<'static, ()> {
        static LOCK: Mutex<()> = Mutex::new(());
        LOCK.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn free_port() -> u16 {
        TcpListener::bind("127.0.0.1:0")
            .expect("绑定临时端口失败")
            .local_addr()
            .expect("读取临时端口失败")
            .port()
    }

    #[test]
    fn starts_and_stops_on_a_free_port() {
        let _guard = test_lock();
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

    #[test]
    fn second_start_is_rejected_until_first_is_dropped() {
        let _guard = test_lock();
        let first_port = free_port();
        let second_port = free_port();
        let config = |port| LdsServerConfig {
            enabled: true,
            port: Some(port),
            application_uri: Some("urn:test:lds".into()),
            cleanup_timeout_secs: Some(60),
        };
        let first = LdsServer::start(&config(first_port)).expect("首次启动 LDS 失败");
        let error = match LdsServer::start(&config(second_port)) {
            Ok(_) => panic!("重复启动应被拒绝"),
            Err(error) => error,
        };
        assert!(
            error.to_string().contains("不能重复开启"),
            "错误信息应明确提示重复开启: {error:#}"
        );
        drop(first);
        // 停止后允许重新开启（同一端口）。
        LdsServer::start(&config(first_port)).expect("停止后应允许重新启动 LDS");
    }

    #[test]
    fn occupied_port_is_rejected_before_binding() {
        let _guard = test_lock();
        let listener = TcpListener::bind(("0.0.0.0", 0)).expect("占位监听失败");
        let port = listener.local_addr().expect("读取端口失败").port();
        let config = LdsServerConfig {
            enabled: true,
            port: Some(port),
            application_uri: Some("urn:test:lds".into()),
            cleanup_timeout_secs: Some(60),
        };
        let error = match LdsServer::start(&config) {
            Ok(_) => panic!("端口被占用时应拒绝启动"),
            Err(error) => error,
        };
        let message = format!("{error:#}");
        assert!(message.contains("已被占用"), "{message}");
        assert!(message.contains("不能重复开启"), "{message}");
        drop(listener);
        // 失败启动不能遗留单例标记：端口释放后仍可正常开启。
        LdsServer::start(&config).expect("端口释放后应能启动");
    }
}
