//! 内置 LDS：进程内再起一台 `applicationType = DiscoveryServer` 的 OPC UA Server。
//!
//! open62541 的 RegisterServer / FindServersOnNetwork 只对
//! `DiscoveryServer` 类型的服务端开放，普通数据 Server 一律回
//! `BadServiceUnsupported`。所以内置 LDS 必须是一个**独立实例**、监听独立端口，
//! 不能和主 Server 共用同一个 `UA_Server`。
//!
//! LDS 不承载业务点位，生命周期跟随进程：启动时改 `applicationType`，
//! 注册记录按 `cleanup_timeout_secs` 过期清理（0 表示不清理）。

use anyhow::{Context, Result, bail};
use comm_config::LdsServerConfig;
use open62541_sys as sys;
use std::{
    ffi::CString,
    ptr,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    thread::{self, JoinHandle},
    time::Duration,
};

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

            let status = sys::UA_Server_run_startup(server);
            if status != sys::UA_STATUSCODE_GOOD {
                sys::UA_Server_delete(server);
                bail!("LDS 启动失败（端口 {port}）: {status:#x}");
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
