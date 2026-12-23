mod access_control;
mod data_source;
mod method_callback;
mod node_context;
mod node_types;

use std::{
    any::Any,
    ffi::{CString, c_void},
    ops::Deref,
    ptr,
    sync::Arc,
    time::{Duration, Instant},
};

use derive_more::Debug;
use open62541_sys::{
    UA_Array_delete, UA_Array_new, UA_CertificateGroup_AcceptAll, UA_GlobalNodeLifecycle,
    UA_NodeClass, UA_NodeId, UA_STATUSCODE_BADNODEIDUNKNOWN, UA_STATUSCODE_BADNOTFOUND,
    UA_STATUSCODE_UNCERTAINREFERENCENOTDELETED, UA_TYPES, UA_TYPES_UINT32,
    UA_Server, UA_Server_addCallbackValueSourceVariableNode, UA_Server_addDataTypeNode,
    UA_Server_addMethodNodeEx, UA_Server_addNamespace, UA_Server_addNode_begin,
    UA_Server_addNode_finish, UA_Server_addReference, UA_Server_browse, UA_Server_browseNext,
    UA_Server_browseRecursive, UA_Server_browseSimplifiedBrowsePath, UA_Server_createEvent,
    UA_Server_deleteNode, UA_Server_deleteReference, UA_Server_getConfig,
    UA_NodeId_clear, UA_NodeId_copy, UA_Server_getNamespaceByIndex, UA_Server_getNamespaceByName,
    UA_Server_getNodeContext, UA_Server_getStatistics,
    UA_Server_read, UA_Server_readDataType, UA_Server_readObjectProperty, UA_Server_readValue, UA_Server_run_iterate,
    UA_Server_run_shutdown,
    UA_Server_setNodeContext, UA_Server_setVariableNode_callbackValueSource,
    UA_Server_setVariableNode_internalValueSource,
    UA_Server_writeAccessLevel,
    UA_Server_writeDataType,
    UA_Server_writeDescription, UA_Server_writeDisplayName, UA_Server_writeEventNotifier,
    UA_Server_writeHistorizing, UA_Server_writeIsAbstract,
    UA_Server_run_startup, UA_Server_runUntilInterrupt, UA_Server_translateBrowsePathToNodeIds,
    UA_Server_writeDataValue, UA_Server_writeObjectProperty, UA_Server_writeValue, UA_ServerConfig,
    UA_Server_addRepeatedCallback, UA_Server_removeCallback,
};
use parking_lot::{Condvar, Mutex, MutexGuard};

// open62541 内部节点锁；与 `UA_Server_*` 公开写接口一样，直接访问 nodestore 前必须持有。
unsafe extern "C" {
    fn lockServer(server: *mut UA_Server);
    fn unlockServer(server: *mut UA_Server);
}

struct RawServerLock(*mut UA_Server);

impl Drop for RawServerLock {
    fn drop(&mut self) {
        // SAFETY: 配对持有 `lockServer` 时由本 guard 释放；server 生命周期由调用方保证。
        unsafe { unlockServer(self.0) };
    }
}

/// `UA_NodeHead` 到 `UA_VariableNode` 形状属性（dataType / valueRank / arrayDimensions）
/// 的内存布局前缀；字段顺序与 open62541 `plugin/nodestore.h` 一致。
#[repr(C)]
struct RawNodeHeadPrefix {
    node_id: open62541_sys::UA_NodeId,
    node_class: open62541_sys::UA_NodeClass,
    browse_name: open62541_sys::UA_QualifiedName,
    _display_name: *mut c_void,
    _description: *mut c_void,
    _write_mask: u32,
    _references_size: usize,
    _references: *mut c_void,
    _context: *mut c_void,
    _constructed: bool,
    _monitored_items: *mut c_void,
}

#[repr(C)]
struct RawVariableNodePrefix {
    head: RawNodeHeadPrefix,
    _data_type: open62541_sys::UA_NodeId,
    value_rank: i32,
    array_dimensions_size: usize,
    array_dimensions: *mut u32,
}

/// `UA_Nodestore` 函数表到 `removeNode` 为止的内存布局前缀。
///
/// `open62541-sys` 未包含 `plugin/nodestore.h`，这里按 C 头文件布局声明所需回调；
/// 其余函数指针槽位用不透明指针占位，保证各回调偏移一致。
#[repr(C)]
struct RawNodestorePrefix {
    _free: *const c_void,
    _new_node: *const c_void,
    delete_node: unsafe extern "C" fn(*mut open62541_sys::UA_Nodestore, *mut c_void),
    _get_node: *const c_void,
    _get_node_from_ptr: *const c_void,
    _get_edit_node: *const c_void,
    _get_edit_node_from_ptr: *const c_void,
    _release_node: *const c_void,
    get_node_copy: unsafe extern "C" fn(
        *mut open62541_sys::UA_Nodestore,
        *const open62541_sys::UA_NodeId,
        *mut *mut c_void,
    ) -> open62541_sys::UA_StatusCode,
    insert_node: unsafe extern "C" fn(
        *mut open62541_sys::UA_Nodestore,
        *mut c_void,
        *mut open62541_sys::UA_NodeId,
    ) -> open62541_sys::UA_StatusCode,
    replace_node: unsafe extern "C" fn(
        *mut open62541_sys::UA_Nodestore,
        *mut c_void,
    ) -> open62541_sys::UA_StatusCode,
    remove_node: unsafe extern "C" fn(
        *mut open62541_sys::UA_Nodestore,
        *const open62541_sys::UA_NodeId,
    ) -> open62541_sys::UA_StatusCode,
}

use crate::{
    Attribute, Attributes, BrowseResult, DEFAULT_PORT_NUMBER, DataType, DataValue, Error, Result,
    UaIterExt as _, ua,
};

pub(crate) use self::node_context::NodeContext;
pub use self::{
    access_control::{AccessControl, DefaultAccessControl, DefaultAccessControlWithLoginCallback},
    data_source::{
        DataSource, DataSourceError, DataSourceReadContext, DataSourceResult,
        DataSourceWriteContext,
    },
    method_callback::{
        MethodCallback, MethodCallbackContext, MethodCallbackError, MethodCallbackResult,
    },
    node_types::{DataTypeNode, MethodNode, Node, ObjectNode, VariableNode},
};

/// Builder for [`Server`].
///
/// Use this to specify additional options when building an OPC UA server.
///
/// # Examples
///
/// ```
/// use open62541::ServerBuilder;
///
/// # #[tokio::main]
/// # async fn main() -> anyhow::Result<()> {
/// #
/// let (server, runner) = ServerBuilder::default()
///     .server_urls(&["opc.tcp://localhost:4840"])
///     .build();
/// #
/// # Ok(())
/// # }
/// ```
#[derive(Debug)]
pub struct ServerBuilder {
    config: ua::ServerConfig,

    /// Heap-allocated set of callbacks in `config.nodeLifecycle`.
    global_node_lifecycle: Box<UA_GlobalNodeLifecycle>,

    /// [`AccessControl`] instances may hold additional data that must be kept alive until server is
    /// shut down. The sentinel value cleans this up when it is dropped.
    access_control_sentinel: Option<Box<dyn Any + Send>>,
}

impl ServerBuilder {
    fn new(config: ua::ServerConfig) -> Self {
        Self {
            config,
            global_node_lifecycle: Box::default(),
            access_control_sentinel: None,
        }
    }

    /// Creates builder from minimal server config.
    // Method name refers to call of `UA_ServerConfig_setMinimal()`.
    #[must_use]
    pub fn minimal(port_number: u16, certificate: Option<&[u8]>) -> Self {
        Self::new(ua::ServerConfig::minimal(port_number, certificate))
    }

    /// Creates builder from default server config with security policies.
    ///
    /// This enables both secure and non-secure (i.e. unencrypted) security policies. If only secure
    /// security policies should be activated, use [`Self::default_with_secure_security_policies()`]
    /// instead.
    ///
    /// This requires certificate and associated private key data in [DER] or [PEM] format. Data may
    /// be read from local files or created with [`crate::create_certificate()`].
    ///
    /// ```
    /// use open62541::{Certificate, DEFAULT_PORT_NUMBER, PrivateKey, ServerBuilder};
    ///
    /// const CERTIFICATE_PEM: &[u8] = include_bytes!("../examples/server_certificate.pem");
    /// const PRIVATE_KEY_PEM: &[u8] = include_bytes!("../examples/server_private_key.pem");
    ///
    /// let certificate = Certificate::from_bytes(CERTIFICATE_PEM);
    /// let private_key = PrivateKey::from_bytes(PRIVATE_KEY_PEM);
    ///
    /// let server = ServerBuilder::default_with_security_policies(
    ///     DEFAULT_PORT_NUMBER,
    ///     &certificate,
    ///     &private_key,
    /// )
    /// .expect("should create builder with security policies")
    /// .build();
    /// ```
    ///
    /// # Errors
    ///
    /// This fails when the certificate is invalid or the private key cannot be decrypted (e.g. when
    /// it has been protected by a password).
    ///
    /// [DER]: https://en.wikipedia.org/wiki/X.690#DER_encoding
    /// [PEM]: https://en.wikipedia.org/wiki/Privacy-Enhanced_Mail
    // Method name refers to call of `UA_ServerConfig_setDefaultWithSecurityPolicies()`.
    #[cfg(feature = "mbedtls")]
    pub fn default_with_security_policies(
        port_number: u16,
        certificate: &crate::Certificate,
        private_key: &crate::PrivateKey,
    ) -> Result<Self> {
        Ok(Self::new(ua::ServerConfig::default_with_security_policies(
            port_number,
            certificate,
            private_key,
        )?))
    }

    /// Creates builder from default server config with secure security policies.
    ///
    /// This enables only secure (i.e. encrypted) security policies.
    ///
    /// See also [`Self::default_with_security_policies()`].
    ///
    /// # Errors
    ///
    /// This fails when the certificate is invalid or the private key cannot be decrypted (e.g. when
    /// it has been protected by a password).
    // Method name refers to call of `UA_ServerConfig_setDefaultWithSecureSecurityPolicies()`.
    #[cfg(feature = "mbedtls")]
    pub fn default_with_secure_security_policies(
        port_number: u16,
        certificate: &[u8],
        private_key: &[u8],
    ) -> Result<Self> {
        Ok(Self::new(
            ua::ServerConfig::default_with_secure_security_policies(
                port_number,
                certificate,
                private_key,
            )?,
        ))
    }

    /// Sets server port number.
    ///
    /// This is a shortcut for setting the corresponding server URL `opc.tcp://:<port>` and thus may
    /// overwrite any previously set server URLs from [`server_urls()`](Self::server_urls).
    #[must_use]
    pub fn port(self, port_number: u16) -> Self {
        self.server_urls(&[&format!("opc.tcp://:{port_number}")])
    }

    /// Sets server URLs.
    ///
    /// # Panics
    ///
    /// The strings must not contain any NUL bytes.
    #[must_use]
    pub fn server_urls(mut self, server_urls: &[&str]) -> Self {
        let config = self.config_mut();
        server_urls
            .iter()
            .map(|server_url| ua::String::new(server_url).unwrap())
            .collect_ua_array()
            .move_into_raw(&mut config.serverUrlsSize, &mut config.serverUrls);
        self
    }

    /// Sets the server application URI advertised by `GetEndpoints` / `FindServers`.
    ///
    /// The URI must match the URI in the server certificate's SubjectAltName.
    ///
    /// # Panics
    ///
    /// The string must not contain any NUL bytes.
    #[must_use]
    pub fn application_uri(mut self, application_uri: &str) -> Self {
        let config = self.config_mut();
        ua::String::new(application_uri)
            .unwrap()
            .move_into_raw(&mut config.applicationDescription.applicationUri);
        self
    }

    /// Sets the maximum queue size accepted for monitored items.
    ///
    /// Client requests above this limit are revised down to it. open62541 defaults to 100.
    #[must_use]
    pub fn max_monitored_item_queue_size(mut self, max_queue_size: u32) -> Self {
        let config = self.config_mut();
        config.queueSizeLimits.max = max_queue_size.max(config.queueSizeLimits.min);
        self
    }

    /// Disables client certificate checks.
    ///
    /// Note that this disables all certificate verification of client communications. Use only when
    /// clients can be identified in some other way, or identity is not relevant.
    #[must_use]
    pub fn accept_all(mut self) -> Self {
        let config = self.config_mut();
        unsafe {
            UA_CertificateGroup_AcceptAll(&raw mut config.secureChannelPKI);
            UA_CertificateGroup_AcceptAll(&raw mut config.sessionPKI);
        }
        self
    }

    /// Applies access control.
    ///
    /// See [`AccessControl`] for available implementations.
    ///
    /// # Errors
    ///
    /// This fails when the access control instance cannot be applied.
    pub fn access_control(mut self, access_control: impl AccessControl) -> Result<Self> {
        let config = self.config_mut();

        // SAFETY: We keep track of the returned sentinel value and drop it only when the server (to
        // be created from this config) is shut down and does not access this data anymore. If we do
        // not create a server from this config, the data can be released when dropping the builder.
        let sentinel = unsafe { access_control.apply(config) }?;

        // This may replace previously tracked sentinels. This is okay because `apply()` always must
        // replace the entire access control config. Thus, dropping the sentinel and cleaning up any
        // _previously_ set access control instance is okay.
        self.access_control_sentinel = Some(Box::new(sentinel));

        Ok(self)
    }

    /// Builds OPC UA server.
    #[must_use]
    pub fn build(self) -> (Server, ServerRunner) {
        unsafe extern "C" fn destructor_c(
            _server: *mut UA_Server,
            _session_id: *const UA_NodeId,
            _session_context: *mut c_void,
            node_id: *const UA_NodeId,
            node_context: *mut c_void,
        ) {
            // When associating dynamically allocated data with nodes created by this server, we
            // always use `NodeContext`. Therefore, if `node_context` is set at all, we can/must
            // call `NodeContext::consume()` to release that data. No other data must have been
            // stored inside `node_context`.
            //
            // Note: The above assumption is not correct. See issue for more details:
            // <https://github.com/HMIProject/open62541/issues/125>
            //
            // FIXME: Find solution to prevent memory leak.
            if !node_context.is_null() {
                if let Some(node_id) = unsafe { node_id.as_ref() }.map(ua::NodeId::raw_ref) {
                    log::debug!("Destroying node {node_id}, freeing associated data");
                } else {
                    log::debug!("Destroying node, freeing associated data");
                }
                // SAFETY: The node destructor is run only once and we never consume the context
                // outside of it.
                //
                // Note: We must not consume the node context because we cannot be sure that it
                // points to valid memory (see above). We leak memory here. Fix this soon.
                //
                // unsafe {
                //     let _unused = NodeContext::consume(node_context);
                // }
            }
        }

        let Self {
            mut config,
            mut global_node_lifecycle,
            access_control_sentinel,
        } = self;

        // PANIC: We never set lifecycle hooks elsewhere in config.
        debug_assert!(global_node_lifecycle.destructor.is_none());
        global_node_lifecycle.destructor = Some(destructor_c);

        // Point the server configuration at the heap-allocated callbacks. The `Box` is moved into the
        // shared `SharedServer` below, which keeps it alive for as long as any `Server` or
        // `ServerRunner` handle exists.
        unsafe { set_global_node_lifecycle(&mut config, &mut global_node_lifecycle) };

        // `SharedServer` owns the `UA_Server` together with the node lifecycle callbacks that its
        // configuration borrows via `config.nodeLifecycle`. Sharing it through `Arc` ties the lifetime
        // of those callbacks to the server itself, not to the `ServerRunner`. This matters because
        // `Server` and `ServerRunner` share ownership of the server and either one may outlive the
        // other (e.g. `let (server, _) = builder.build();` drops the runner immediately).
        let server = Arc::new(SharedServer {
            server: ua::Server::new_with_config(config),
            global_node_lifecycle,
            custom_data_types: Mutex::new(Vec::new()),
        });
        let state = Arc::new(RunnerState::new());

        // The access control sentinel is kept by the runner: access control is only consulted while
        // the server is running, which requires the runner to be alive.
        let runner = ServerRunner::new(
            Arc::clone(&server),
            access_control_sentinel,
            Arc::clone(&state),
        );
        let server = Server { server, state };
        (server, runner)
    }

    /// Access server configuration.
    fn config_mut(&mut self) -> &mut UA_ServerConfig {
        // SAFETY: Ownership is not given away.
        unsafe { self.config.as_mut() }
    }
}

impl Default for ServerBuilder {
    fn default() -> Self {
        Self::minimal(DEFAULT_PORT_NUMBER, None)
    }
}

#[derive(Debug)]
struct RunnerState {
    mutex: Mutex<RunnerStateInner>,
    condvar: Condvar,
}

impl RunnerState {
    #[must_use]
    const fn new() -> Self {
        Self {
            mutex: Mutex::new(RunnerStateInner::Idle),
            condvar: Condvar::new(),
        }
    }

    #[must_use]
    fn lock(&self) -> RunnerStateGuard<'_> {
        RunnerStateGuard {
            guard: self.mutex.lock(),
            condvar: &self.condvar,
        }
    }
}

#[derive(Debug)]
struct RunnerStateGuard<'a> {
    guard: MutexGuard<'a, RunnerStateInner>,
    condvar: &'a Condvar,
}

impl RunnerStateGuard<'_> {
    #[must_use]
    fn state(&self) -> RunnerStateInner {
        *self.guard
    }

    fn set_state(&mut self, state: RunnerStateInner) {
        *self.guard = state;
        self.condvar.notify_all();
        // Fairly unlock mutex to allow another thread to pick up the update, then relock the mutex.
        // This is a fast operation when there are no threads waiting.
        MutexGuard::bump(&mut self.guard);
    }

    fn yield_now(&mut self) {
        // Fairly unlock mutex to allow another thread to read current state, then relock the mutex.
        // This is a fast operation when there are no threads waiting.
        MutexGuard::bump(&mut self.guard);
    }

    fn wait_while(&mut self, mut f: impl FnMut(RunnerStateInner) -> bool) {
        // Unlock mutex when waiting for condition to be signalled, then relock it before returning.
        self.condvar.wait_while(&mut self.guard, |state| f(*state));
    }
}

#[derive(Debug, Clone, Copy)]
enum RunnerStateInner {
    Idle,
    /// An error has occurred.
    Error,
    /// `UA_Server_run_startup()` has returned successfully.
    Startup,
    /// `UA_Server_run_shutdown()` has returned successfully.
    Shutdown,
}

#[derive(Debug)]
struct ServerConfigGuard<'a> {
    #[debug(skip)]
    config: &'a UA_ServerConfig,
    guard: RunnerStateGuard<'a>,
}

impl ServerConfigGuard<'_> {
    #[must_use]
    const fn config(&self) -> &UA_ServerConfig {
        self.config
    }

    #[must_use]
    fn state(&self) -> RunnerStateInner {
        self.guard.state()
    }
}

/// 自管理自定义 `UA_DataType` 的稳定堆内存：数组节点挂在 `config.customDataTypes` 链表上，
/// `UA_DataType` 指针在 Server 生命周期内保持不变（旧版本也保留），因此已有 Variant、订阅缓存
/// 与指针引用不会因结构布局更新而悬空；Server 删除后再统一清理。
struct CustomDataTypeAllocation {
    array: Box<open62541_sys::UA_DataTypeArray>,
    data_type: Box<open62541_sys::UA_DataType>,
}

// SAFETY: 分配由 Server 独占并通过递归服务器锁访问；裸指针只指向本结构自身的 Box，
// 在 Server 删除前保持稳定。结构本身只在持有锁或销毁阶段整体移动/清理。
unsafe impl Send for CustomDataTypeAllocation {}
unsafe impl Sync for CustomDataTypeAllocation {}

impl std::fmt::Debug for CustomDataTypeAllocation {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CustomDataTypeAllocation")
            .field("types", &(self.array.types as usize))
            .finish()
    }
}

impl Drop for CustomDataTypeAllocation {
    fn drop(&mut self) {
        unsafe {
            open62541_sys::UA_DataType_clear(&mut *self.data_type);
        }
    }
}

/// Owns the [`ua::Server`] together with the heap-allocated node lifecycle callbacks that its
/// configuration borrows through a raw pointer.
///
/// The server configuration's `nodeLifecycle` field is a raw pointer into Rust-owned memory (see
/// [`set_global_node_lifecycle()`]). That memory must stay valid for as long as the `UA_Server`
/// exists and must only be freed *after* [`UA_Server_delete()`](open62541_sys::UA_Server_delete) has
/// run, because deleting the server also deletes its nodes, which invokes the node destructor
/// callback.
///
/// Both [`Server`] and [`ServerRunner`] share ownership of this value through [`Arc`], so the
/// borrowed data outlives every server handle regardless of which one is dropped first. The fields
/// are declared so that `server` (and thus `UA_Server_delete()`) is dropped *before*
/// `global_node_lifecycle`.
#[derive(Debug)]
struct SharedServer {
    server: ua::Server,

    /// Heap-allocated set of callbacks pointed at by `config.nodeLifecycle`. Never read directly; it
    /// exists solely to keep the callbacks alive for the configuration's raw pointer.
    #[expect(dead_code, reason = "kept alive for `config.nodeLifecycle` to borrow")]
    global_node_lifecycle: Box<UA_GlobalNodeLifecycle>,

    /// 注册过的全部自定义 `UA_DataType`（含被新版本遮蔽的旧版本），保持地址稳定直到 Server 删除。
    custom_data_types: Mutex<Vec<CustomDataTypeAllocation>>,
}

impl Deref for SharedServer {
    type Target = ua::Server;

    fn deref(&self) -> &Self::Target {
        &self.server
    }
}

/// OPC UA server.
///
/// This represents an OPC UA server. Nodes can be added through the several methods below.
///
/// Note: The server must be started with [`ServerRunner::run()`] before it can accept connections
/// from clients.
#[derive(Debug, Clone)]
pub struct Server {
    server: Arc<SharedServer>,
    state: Arc<RunnerState>,
}

/// Scalar field kinds supported for structure values (v1).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StructureScalarKind {
    Boolean,
    Int32,
    Int64,
    Double,
    String,
    /// 自定义枚举字段：内存与线上均为 4 字节 Int32，成员类型为枚举 UA_DataType。
    Enum,
}

impl StructureScalarKind {
    fn type_index(self) -> usize {
        match self {
            Self::Boolean => open62541_sys::UA_TYPES_BOOLEAN as usize,
            Self::Int32 => open62541_sys::UA_TYPES_INT32 as usize,
            Self::Int64 => open62541_sys::UA_TYPES_INT64 as usize,
            Self::Double => open62541_sys::UA_TYPES_DOUBLE as usize,
            Self::String => open62541_sys::UA_TYPES_STRING as usize,
            Self::Enum => open62541_sys::UA_TYPES_INT32 as usize,
        }
    }

    fn matches(self, value: &StructureScalar) -> bool {
        matches!(
            (self, value),
            (Self::Boolean, StructureScalar::Boolean(_))
                | (Self::Int32, StructureScalar::Int32(_))
                | (Self::Int64, StructureScalar::Int64(_))
                | (Self::Double, StructureScalar::Double(_))
                | (Self::String, StructureScalar::String(_))
                | (Self::Enum, StructureScalar::Int32(_))
        )
    }
}

/// Scalar field value of a structure (v1).
#[derive(Clone, Debug, PartialEq)]
pub enum StructureScalar {
    Boolean(bool),
    Int32(i32),
    Int64(i64),
    Double(f64),
    String(String),
}

/// Handle to a custom `UA_DataType` registered with a [`Server`].
///
/// The pointer stays valid for the lifetime of the server that registered it.
#[derive(Clone, Copy, Debug)]
pub struct CustomDataType(*const open62541_sys::UA_DataType);

impl CustomDataType {
    /// Verifies the registered structure layout matches the expected scalar kinds and returns
    /// the byte offsets of each field.
    fn structure_offsets(
        self,
        kinds: &[StructureScalarKind],
    ) -> Option<Vec<usize>> {
        // SAFETY: `self.0` points to a valid UA_DataType owned by the server.
        unsafe {
            let data_type = &*self.0;
            if data_type.typeKind()
                != open62541_sys::UA_DataTypeKind::UA_DATATYPEKIND_STRUCTURE.0
                || data_type.membersSize() as usize != kinds.len()
            {
                return None;
            }
            let mut offsets = Vec::with_capacity(kinds.len());
            let mut offset = 0usize;
            for (index, kind) in kinds.iter().enumerate() {
                let member = &*data_type.members.add(index);
                if member.isArray() != 0 || member.isOptional() != 0 {
                    return None;
                }
                if member.memberType.is_null() {
                    return None;
                }
                let member_type = &*member.memberType;
                if matches!(kind, StructureScalarKind::Enum) {
                    if member_type.typeKind()
                        != open62541_sys::UA_DataTypeKind::UA_DATATYPEKIND_ENUM.0
                        || member_type.memSize() != 4
                    {
                        return None;
                    }
                } else {
                    let expected: *const open62541_sys::UA_DataType =
                        &raw const open62541_sys::UA_TYPES[kind.type_index()];
                    if member.memberType != expected {
                        return None;
                    }
                }
                offset += member.padding() as usize;
                offsets.push(offset);
                offset += member_type.memSize() as usize;
            }
            (offset <= data_type.memSize() as usize).then_some(offsets)
        }
    }

    /// Builds a scalar variant carrying a structure value with the given scalar fields.
    ///
    /// # Errors
    ///
    /// Fails when the field kinds do not match the registered structure layout or a string field
    /// contains a NUL byte.
    pub fn structure_variant(
        self,
        kinds: &[StructureScalarKind],
        values: &[StructureScalar],
    ) -> crate::Result<ua::Variant> {
        if kinds.len() != values.len()
            || !kinds
                .iter()
                .zip(values)
                .all(|(kind, value)| kind.matches(value))
        {
            return Err(crate::Error::internal("structure field mismatch"));
        }
        let Some(offsets) = self.structure_offsets(kinds) else {
            return Err(crate::Error::internal("structure layout mismatch"));
        };
        // Pre-build all strings so no fallible step remains after allocation.
        let mut owned_strings: Vec<Option<ua::String>> = Vec::with_capacity(values.len());
        for value in values {
            match value {
                StructureScalar::String(text) => owned_strings.push(Some(ua::String::new(text)?)),
                _ => owned_strings.push(None),
            }
        }
        // SAFETY: `UA_new` allocates and initializes memory matching the registered type.
        let ptr = unsafe { open62541_sys::UA_new(self.0) };
        if ptr.is_null() {
            return Err(crate::Error::internal("structure allocation failed"));
        }
        // SAFETY: We verified the layout above and write initialized, owned values into each
        // member offset; `UA_Variant_setScalar` transfers ownership to the variant.
        unsafe {
            let base = ptr.cast::<u8>();
            for (index, (value, offset)) in values.iter().zip(offsets.iter()).enumerate() {
                let field = base.add(*offset);
                match value {
                    StructureScalar::Boolean(value) => std::ptr::write(
                        field.cast::<open62541_sys::UA_Boolean>(),
                        *value,
                    ),
                    StructureScalar::Int32(value) => {
                        std::ptr::write(field.cast::<open62541_sys::UA_Int32>(), *value)
                    }
                    StructureScalar::Int64(value) => {
                        std::ptr::write(field.cast::<open62541_sys::UA_Int64>(), *value)
                    }
                    StructureScalar::Double(value) => {
                        std::ptr::write(field.cast::<open62541_sys::UA_Double>(), *value)
                    }
                    StructureScalar::String(_) => {
                        let owned = owned_strings[index]
                            .take()
                            .expect("string value prebuilt above");
                        std::ptr::write(
                            field.cast::<open62541_sys::UA_String>(),
                            crate::DataType::into_raw(owned),
                        );
                    }
                }
            }
            let mut variant = ua::Variant::init();
            open62541_sys::UA_Variant_setScalar(variant.as_mut_ptr(), ptr, self.0);
            Ok(variant)
        }
    }

    /// Reads a scalar structure variant with the expected scalar field kinds.
    ///
    /// Returns `None` when the variant is not typed as this structure or the layout differs.
    #[must_use]
    pub fn read_structure(
        self,
        variant: &ua::Variant,
        kinds: &[StructureScalarKind],
    ) -> Option<Vec<StructureScalar>> {
        let offsets = self.structure_offsets(kinds)?;
        // SAFETY: Only reads the variant header and structure memory after checking its type
        // pointer and scalar layout.
        let raw = unsafe { &*variant.as_ptr() };
        if raw.type_ != self.0 || !variant.is_scalar() {
            return None;
        }
        let base = raw.data.cast::<u8>();
        let mut values = Vec::with_capacity(kinds.len());
        for (kind, offset) in kinds.iter().zip(offsets) {
            let field = unsafe { base.add(offset) };
            let value = match kind {
                StructureScalarKind::Boolean => StructureScalar::Boolean(unsafe {
                    std::ptr::read(field.cast::<open62541_sys::UA_Boolean>())
                }),
                StructureScalarKind::Int32 => StructureScalar::Int32(unsafe {
                    std::ptr::read(field.cast::<open62541_sys::UA_Int32>())
                }),
                StructureScalarKind::Int64 => StructureScalar::Int64(unsafe {
                    std::ptr::read(field.cast::<open62541_sys::UA_Int64>())
                }),
                StructureScalarKind::Double => StructureScalar::Double(unsafe {
                    std::ptr::read(field.cast::<open62541_sys::UA_Double>())
                }),
                StructureScalarKind::Enum => StructureScalar::Int32(unsafe {
                    std::ptr::read(field.cast::<open62541_sys::UA_Int32>())
                }),
                StructureScalarKind::String => {
                    // SAFETY: The layout check above guarantees a UA_String at this offset.
                    let string = unsafe {
                        ua::String::raw_ref(&*field.cast::<open62541_sys::UA_String>())
                    };
                    StructureScalar::String(string.as_str().unwrap_or_default().to_owned())
                }
            };
            values.push(value);
        }
        Some(values)
    }

    /// Creates an Int32 scalar variant typed as this custom DataType.
    ///
    /// Enumeration types are stored as 4-byte integers internally and encoded
    /// as Int32 on the wire.
    #[must_use]
    pub fn int32_variant(self, value: i32) -> ua::Variant {
        let mut variant = ua::Variant::init();
        let value = ua::Int32::new(value);
        let ptr = value.leak_into_raw();
        // SAFETY: `ptr` carries an owned Int32 value that the variant takes over;
        // `self.0` is a valid UA_DataType pointer for this custom enum type.
        unsafe {
            open62541_sys::UA_Variant_setScalar(
                variant.as_mut_ptr(),
                ptr.cast(),
                self.0,
            );
        }
        variant
    }
    /// Reads the raw `Int32` value of a scalar enum variant without requiring the caller to know
    /// which registered enum `UA_DataType` pointer produced the variant.
    #[must_use]
    pub fn enum_i32_scalar(variant: &ua::Variant) -> Option<i32> {
        // SAFETY: Only reads the variant header and the 4-byte scalar payload after validating
        // that the variant is a scalar variable carrying an enumeration data type.
        unsafe {
            let raw = &*variant.as_ptr();
            if raw.type_.is_null() || !variant.is_scalar() {
                return None;
            }
            let data_type = &*raw.type_;
            if data_type.typeKind()
                != open62541_sys::UA_DataTypeKind::UA_DATATYPEKIND_ENUM.0
                || data_type.memSize() != 4
            {
                return None;
            }
            Some(ptr::read(raw.data.cast::<open62541_sys::UA_Int32>()))
        }
    }
}

impl Server {
    /// Creates default server.
    ///
    /// If you need more control over the initialization, use [`ServerBuilder`] instead, and turn it
    /// into [`Server`](crate::Server) by calling [`build()`](ServerBuilder::build).
    ///
    /// # Errors
    ///
    /// See [`ServerBuilder::build()`].
    ///
    /// # Panics
    ///
    /// See [`ServerBuilder::build()`].
    #[must_use]
    pub fn new() -> (Self, ServerRunner) {
        ServerBuilder::default().build()
    }

    unsafe fn as_ptr(&self) -> *const UA_Server {
        unsafe { self.server.as_ptr() }
    }

    unsafe fn as_mut_ptr(&self) -> *mut UA_Server {
        unsafe { self.as_ptr().cast_mut() }
    }

    /// Returns the raw `UA_Server` pointer for diagnostics and low-level integrations.
    ///
    /// # Safety
    ///
    /// The pointer is valid only while the server is alive. The caller must not delete it.
    pub unsafe fn raw_ptr(&self) -> *mut UA_Server {
        unsafe { self.as_mut_ptr() }
    }

    /// Installs a raw history database into the server configuration.
    ///
    /// # Safety
    ///
    /// `database.context` and every callback must stay valid until the server is deleted.
    pub unsafe fn set_history_database(&self, database: open62541_sys::UA_HistoryDatabase) {
        let config = unsafe { UA_Server_getConfig(self.as_mut_ptr()) };
        // SAFETY: `config` belongs to `self` and remains valid while the server exists.
        unsafe {
            (*config).historyDatabase = database;
        }
    }

    /// Writes the `Historizing` attribute of a node.
    pub fn write_historizing(&self, node_id: &ua::NodeId, historizing: bool) -> Result<()> {
        let mut raw_node_id = node_id.clone().into_raw();
        let mut call_node_id = open62541_sys::UA_NodeId::default();
        // SAFETY: both node IDs are stack-owned; `UA_NodeId_copy` deep-copies the identifier.
        let copied = unsafe { UA_NodeId_copy(&raw_node_id, &mut call_node_id) };
        if copied != open62541_sys::UA_STATUSCODE_GOOD {
            unsafe {
                UA_NodeId_clear(&mut raw_node_id);
            }
            return Err(Error::internal("failed to copy node ID"));
        }

        // SAFETY: `call_node_id` is a deep copy; `UA_Server_writeHistorizing` only inspects it.
        let status_code = ua::StatusCode::new(unsafe {
            UA_Server_writeHistorizing(
                self.as_mut_ptr(),
                call_node_id,
                ua::Boolean::new(historizing).into_raw(),
            )
        });
        // SAFETY: `UA_Server_writeHistorizing` does not take ownership of the node ID.
        unsafe {
            UA_NodeId_clear(&mut raw_node_id);
        }

        Error::verify_good(&status_code)
    }

    /// Writes the `AccessLevel` attribute of a variable node.
    ///
    /// # Errors
    ///
    /// This fails when the node does not exist or its access level cannot be written.
    pub fn write_access_level(&self, node_id: &ua::NodeId, access: &ua::AccessLevelType) -> Result<()> {
        let mut raw_node_id = node_id.clone().into_raw();
        let mut call_node_id = open62541_sys::UA_NodeId::default();
        // SAFETY: both node IDs are stack-owned; `UA_NodeId_copy` deep-copies the identifier.
        let copied = unsafe { UA_NodeId_copy(&raw_node_id, &mut call_node_id) };
        if copied != open62541_sys::UA_STATUSCODE_GOOD {
            unsafe {
                UA_NodeId_clear(&mut raw_node_id);
            }
            return Err(Error::internal("failed to copy node ID"));
        }

        // SAFETY: `call_node_id` is a deep copy; `UA_Server_writeAccessLevel` only inspects it.
        let status_code = ua::StatusCode::new(unsafe {
            UA_Server_writeAccessLevel(
                self.as_mut_ptr(),
                call_node_id,
                access.as_u8(),
            )
        });
        // SAFETY: `UA_Server_writeAccessLevel` does not take ownership of the node ID.
        unsafe {
            UA_NodeId_clear(&mut raw_node_id);
        }

        Error::verify_good(&status_code)
    }

    /// Writes the `DataType` attribute of a variable node.
    ///
    /// open62541 validates the new `DataType` against the node's TypeDefinition and current value.
    ///
    /// # Errors
    ///
    /// This fails when the node does not exist or the current value is incompatible with the new
    /// data type.
    pub fn write_data_type(
        &self,
        node_id: &ua::NodeId,
        data_type: &ua::NodeId,
    ) -> Result<()> {
        let status_code = ua::StatusCode::new(unsafe {
            UA_Server_writeDataType(
                // SAFETY: Cast to `mut` pointer, function is marked `UA_THREADSAFE`.
                self.as_mut_ptr(),
                // SAFETY: The function expects copies but does not take ownership.
                DataType::to_raw_copy(node_id),
                DataType::to_raw_copy(data_type),
            )
        });
        Error::verify_good(&status_code)
    }

    /// 在线修改已存在变量节点的 `ValueRank` 与 `ArrayDimensions`。
    ///
    /// open62541 的 `writeValueRank` / `writeArrayDimensions` 都会读取当前值并校验旧属性，
    /// 无法完成标量 ↔ 一维数组的双向切换；这里在服务器锁内复制节点、同时替换两个形状属性并用
    /// nodestore 原位替换同一 NodeId 节点，保留数据源回调、节点上下文与订阅监控项。
    ///
    /// # Errors
    ///
    /// 节点不存在、不是变量节点或 nodestore 替换失败时返回对应状态码。
    pub fn replace_variable_value_rank(
        &self,
        node_id: &ua::NodeId,
        value_rank: i32,
        array_dimensions: &[u32],
    ) -> Result<()> {
        let mut out_node: *mut c_void = ptr::null_mut();
        // SAFETY: 持有服务器锁期间访问同一 server 的 nodestore；副本由 replaceNode 接管（失败时
        // replaceNode 也会释放副本）。旧 arrayDimensions 属于该副本，替换指针前先释放。
        unsafe {
            lockServer(self.as_mut_ptr());
            let _guard = RawServerLock(self.as_mut_ptr());
            let config = UA_Server_getConfig(self.as_mut_ptr());
            let nodestore = (*config).nodestore;
            let table = &*nodestore.cast::<RawNodestorePrefix>();

            let status = (table.get_node_copy)(nodestore, node_id.as_ptr(), &raw mut out_node);
            Error::verify_good(&ua::StatusCode::new(status))?;

            let node = &mut *out_node.cast::<RawVariableNodePrefix>();
            if node.head.node_class != UA_NodeClass::UA_NODECLASS_VARIABLE {
                (table.delete_node)(nodestore, out_node);
                return Err(Error::internal("node is not a variable"));
            }

            let old_dimensions = node.array_dimensions;
            let old_dimensions_size = node.array_dimensions_size;
            let mut new_dimensions: *mut u32 = ptr::null_mut();
            if !array_dimensions.is_empty() {
                let raw = UA_Array_new(
                    array_dimensions.len(),
                    &UA_TYPES[UA_TYPES_UINT32 as usize],
                );
                if raw.is_null() {
                    (table.delete_node)(nodestore, out_node);
                    return Err(Error::internal("failed to allocate array dimensions"));
                }
                let slice = std::slice::from_raw_parts_mut(raw.cast::<u32>(), array_dimensions.len());
                slice.copy_from_slice(array_dimensions);
                new_dimensions = raw.cast::<u32>();
            }
            node.value_rank = value_rank;
            node.array_dimensions = new_dimensions;
            node.array_dimensions_size = array_dimensions.len();
            if !old_dimensions.is_null() {
                UA_Array_delete(
                    old_dimensions.cast::<c_void>(),
                    old_dimensions_size,
                    &UA_TYPES[UA_TYPES_UINT32 as usize],
                );
            }

            let status = (table.replace_node)(nodestore, out_node);
            Error::verify_good(&ua::StatusCode::new(status))
        }
    }

    /// Replaces the value-source callbacks and node context of an existing variable node.
    ///
    /// Existing references and monitored items on the node are preserved; only the callbacks and
    /// context are swapped. The previous node context is released after the swap.
    ///
    /// # Errors
    ///
    /// This fails when the node does not exist, is not a variable with a callback data source, or
    /// has no node context.
    pub fn set_data_source(
        &self,
        node_id: &ua::NodeId,
        data_source: impl DataSource + 'static,
    ) -> Result<()> {
        let (raw_data_source, node_context) = unsafe { data_source::wrap_data_source(data_source) };

        let status_code = ua::StatusCode::new(unsafe {
            UA_Server_setVariableNode_callbackValueSource(
                // SAFETY: Cast to `mut` pointer, function is marked `UA_THREADSAFE`.
                self.as_mut_ptr(),
                // SAFETY: The function expects copies but does not take ownership.
                DataType::to_raw_copy(node_id),
                raw_data_source,
            )
        });
        Error::verify_good(&status_code)?;

        let mut old_context: *mut c_void = ptr::null_mut();
        let status_code = ua::StatusCode::new(unsafe {
            UA_Server_getNodeContext(
                // SAFETY: Cast to `mut` pointer, function is marked `UA_THREADSAFE`.
                self.as_mut_ptr(),
                // SAFETY: The function expects copies but does not take ownership.
                DataType::to_raw_copy(node_id),
                &mut old_context,
            )
        });
        Error::verify_good(&status_code)?;

        let new_context = node_context.leak();
        let status_code = ua::StatusCode::new(unsafe {
            UA_Server_setNodeContext(
                // SAFETY: Cast to `mut` pointer, function is marked `UA_THREADSAFE`.
                self.as_mut_ptr(),
                // SAFETY: The function expects copies but does not take ownership.
                DataType::to_raw_copy(node_id),
                new_context,
            )
        });
        if let Err(error) = Error::verify_good(&status_code) {
            // SAFETY: `new_context` came from `NodeContext::leak` and was not installed.
            drop(unsafe { NodeContext::consume(new_context) });
            return Err(error);
        }
        if !old_context.is_null() {
            // SAFETY: `old_context` belonged to this node and was replaced by `setNodeContext`.
            drop(unsafe { NodeContext::consume(old_context) });
        }
        Ok(())
    }

    /// Writes the `IsAbstract` attribute of an ObjectType or VariableType node.
    pub fn write_is_abstract(&self, node_id: &ua::NodeId, is_abstract: bool) -> Result<()> {
        let status_code = ua::StatusCode::new(unsafe {
            UA_Server_writeIsAbstract(
                // SAFETY: Cast to `mut` pointer, function is marked `UA_THREADSAFE`.
                self.as_mut_ptr(),
                // SAFETY: The function expects copies but does not take ownership.
                DataType::to_raw_copy(node_id),
                ua::Boolean::new(is_abstract).into_raw(),
            )
        });
        Error::verify_good(&status_code)
    }

    /// Writes node description.
    ///
    /// # Errors
    ///
    /// This fails when the node does not exist or its description cannot be written.
    pub fn write_description(
        &self,
        node_id: &ua::NodeId,
        description: &ua::LocalizedText,
    ) -> Result<()> {
        let status_code = ua::StatusCode::new(unsafe {
            UA_Server_writeDescription(
                // SAFETY: Cast to `mut` pointer, function is marked `UA_THREADSAFE`.
                self.as_mut_ptr(),
                // SAFETY: The function expects copies but does not take ownership.
                DataType::to_raw_copy(node_id),
                DataType::to_raw_copy(description),
            )
        });
        Error::verify_good(&status_code)
    }

    /// Writes the `EventNotifier` attribute of an object node (`SubscribeToEvents` or disabled).
    ///
    /// # Errors
    ///
    /// This fails when the node does not exist or its event notifier cannot be written.
    pub fn write_event_notifier(&self, node_id: &ua::NodeId, enabled: bool) -> Result<()> {
        let notifier = if enabled {
            open62541_sys::UA_EVENTNOTIFIERTYPE_SUBSCRIBETOEVENTS as u8
        } else {
            0
        };
        let status_code = ua::StatusCode::new(unsafe {
            UA_Server_writeEventNotifier(
                // SAFETY: Cast to `mut` pointer, function is marked `UA_THREADSAFE`.
                self.as_mut_ptr(),
                // SAFETY: The function expects copies but does not take ownership.
                DataType::to_raw_copy(node_id),
                notifier,
            )
        });
        Error::verify_good(&status_code)
    }

    /// 在线修改已存在节点的 BrowseName。
    ///
    /// open62541 的写属性接口不支持修改 BrowseName；这里在服务器锁内复制节点、更新
    /// `browseName` 并用 nodestore 原位替换同一 NodeId 节点。ziptree 会在替换提交点迁移节点上
    /// 的订阅监控项，节点上下文、数据源回调及其他属性保持不变。
    ///
    /// 调用方应先摘除该节点的引用，替换后再重新添加引用，使其他节点引用中缓存的目标
    /// BrowseName 哈希随新名称刷新。
    ///
    /// # Errors
    ///
    /// 节点不存在、复制节点或替换节点失败时返回对应状态码。
    pub fn replace_node_browse_name(
        &self,
        node_id: &ua::NodeId,
        browse_name: &ua::QualifiedName,
    ) -> Result<()> {
        let new_browse_name = browse_name.clone();
        let mut out_node: *mut c_void = ptr::null_mut();
        // SAFETY: 持有服务器锁期间访问同一 server 的 nodestore；`getNodeCopy` 返回的副本由
        // `replaceNode` 接管（失败时 replaceNode 也会释放副本）。
        unsafe {
            lockServer(self.as_mut_ptr());
            let _guard = RawServerLock(self.as_mut_ptr());
            let config = UA_Server_getConfig(self.as_mut_ptr());
            let nodestore = (*config).nodestore;
            let table = &*nodestore.cast::<RawNodestorePrefix>();

            let status = (table.get_node_copy)(nodestore, node_id.as_ptr(), &raw mut out_node);
            Error::verify_good(&ua::StatusCode::new(status))?;

            let raw_browse_name = new_browse_name.into_raw();
            let head = &mut *out_node.cast::<RawNodeHeadPrefix>();
            open62541_sys::UA_QualifiedName_clear(&raw mut head.browse_name);
            head.browse_name = raw_browse_name;

            let status = (table.replace_node)(nodestore, out_node);
            Error::verify_good(&ua::StatusCode::new(status))
        }
    }

    /// Moves a node to a new `NodeId` while preserving attributes, callbacks, node context and
    /// value storage.
    ///
    /// References must be detached and restored by the caller around this operation: open62541
    /// stores both sides of a reference explicitly. When `old_id` equals `new_id`, this updates the
    /// BrowseName namespace in place instead of moving the node. When `browse_ns_rewrite` matches
    /// the current BrowseName namespace, that namespace index is rewritten as part of the same
    /// nodestore copy.
    ///
    /// # Safety of runtime state
    ///
    /// Runtime associations such as monitored items are not migrated. Unlike
    /// [`Self::replace_node_browse_name`], moving changes the NodeId referenced by existing
    /// monitored items, so callers must treat subscriptions targeting the moved node as invalidated.
    ///
    /// # Errors
    ///
    /// This fails when the old node does not exist, the target NodeId already exists, or the
    /// nodestore rejects the copy/insert/remove operation.
    pub fn relocate_node(
        &self,
        old_id: &ua::NodeId,
        new_id: &ua::NodeId,
        browse_ns_rewrite: Option<(u16, u16)>,
    ) -> Result<()> {
        let moving = old_id != new_id;
        let mut out_node: *mut c_void = ptr::null_mut();
        // SAFETY: 持有服务器锁期间访问 nodestore。副本由 insert/replace/deleteNode 三者之一接管；
        // 迁移引用由调用方在本函数前后完成。
        unsafe {
            lockServer(self.as_mut_ptr());
            let _guard = RawServerLock(self.as_mut_ptr());
            let config = UA_Server_getConfig(self.as_mut_ptr());
            let nodestore = (*config).nodestore;
            let table = &*nodestore.cast::<RawNodestorePrefix>();

            let status = (table.get_node_copy)(nodestore, old_id.as_ptr(), &raw mut out_node);
            Error::verify_good(&ua::StatusCode::new(status))?;

            let head = &mut *out_node.cast::<RawNodeHeadPrefix>();
            let mut browse_changed = false;
            if let Some((from_ns, to_ns)) = browse_ns_rewrite
                && from_ns != to_ns
                && head.browse_name.namespaceIndex == from_ns
            {
                head.browse_name.namespaceIndex = to_ns;
                browse_changed = true;
            }

            if !moving {
                if browse_changed {
                    let status = (table.replace_node)(nodestore, out_node);
                    Error::verify_good(&ua::StatusCode::new(status))?;
                } else {
                    (table.delete_node)(nodestore, out_node);
                }
                return Ok(());
            }

            let raw_new_id = new_id.clone().into_raw();
            open62541_sys::UA_NodeId_clear(&raw mut head.node_id);
            head.node_id = raw_new_id;

            let status = (table.insert_node)(nodestore, out_node, ptr::null_mut());
            Error::verify_good(&ua::StatusCode::new(status))?;

            let status = (table.remove_node)(nodestore, old_id.as_ptr());
            if let Err(error) = Error::verify_good(&ua::StatusCode::new(status)) {
                let _ = (table.remove_node)(nodestore, new_id.as_ptr());
                return Err(error);
            }
            Ok(())
        }
    }

    /// Reads the `DataType` attribute of a variable node.
    ///
    /// # Errors
    ///
    /// This fails when the node does not exist or has no `DataType` attribute.
    pub fn read_data_type(&self, node_id: &ua::NodeId) -> Result<ua::NodeId> {
        let mut out = ua::NodeId::null();
        let status_code = ua::StatusCode::new(unsafe {
            UA_Server_readDataType(
                // SAFETY: Cast to `mut` pointer, function is marked `UA_THREADSAFE`.
                self.as_mut_ptr(),
                DataType::to_raw_copy(node_id),
                out.as_mut_ptr(),
            )
        });
        Error::verify_good(&status_code)?;
        Ok(out)
    }

    /// Writes node display name.
    ///
    /// # Errors
    ///
    /// This fails when the node does not exist or its display name cannot be written.
    pub fn write_display_name(
        &self,
        node_id: &ua::NodeId,
        display_name: &ua::LocalizedText,
    ) -> Result<()> {
        let status_code = ua::StatusCode::new(unsafe {
            UA_Server_writeDisplayName(
                // SAFETY: Cast to `mut` pointer, function is marked `UA_THREADSAFE`.
                self.as_mut_ptr(),
                // SAFETY: The function expects copies but does not take ownership.
                DataType::to_raw_copy(node_id),
                DataType::to_raw_copy(display_name),
            )
        });
        Error::verify_good(&status_code)
    }

    /// Gets discovery URLs.
    ///
    /// This is particularly useful when the server has been configured to listen on a random port.
    ///
    /// Note: This blocks until the server has been started. Make sure to start the server runner in
    /// a separate thread before (or soon after) calling the method to prevent deadlocks, e.g. using
    /// [`ServerRunner::run_until_interrupt()`] or [`ServerRunner::run_until_cancelled()`].
    ///
    /// If the server could not be started or no discovery URLs are available, this returns `None`.
    // Not part of public API until it works with `ServerRunner::run_until_interrupt()` too.
    #[doc(hidden)]
    #[must_use]
    pub fn discovery_urls(&self) -> Option<ua::Array<ua::String>> {
        // The discovery URLs are only populated by `open62541` _after_ `UA_Server_run_startup()` is
        // done with setting up the underlying network sockets.
        //
        // SAFETY: Methods on `Self` do not mutate the config attributes that we read below.
        let config_guard =
            unsafe { self.wait_for_config(|state| !matches!(state, RunnerStateInner::Idle)) };

        // If startup failed or server has already shut down again, refuse to read invalid URLs.
        let RunnerStateInner::Startup = config_guard.state() else {
            return None;
        };

        let config = config_guard.config();

        ua::Array::from_raw_parts(
            config.applicationDescription.discoveryUrlsSize,
            config.applicationDescription.discoveryUrls,
        )
    }

    /// Adds a new namespace to the server. Returns the index of the new namespace.
    ///
    /// If the namespace already exists, it is not re-created but its index is returned.
    ///
    /// # Panics
    ///
    /// The namespace URI must not contain any NUL bytes.
    ///
    /// # Examples
    ///
    /// ```
    /// # use open62541::ServerBuilder;
    /// #
    /// # #[tokio::main]
    /// # async fn main() -> anyhow::Result<()> {
    /// # let (server, _) = ServerBuilder::default().build();
    /// #
    /// let ns_index = server.add_namespace("http://hmi-project.com/UA/");
    ///
    /// // Application URI takes index 1, new namespaces start at index 2.
    /// assert!(ns_index >= 2);
    /// #
    /// # Ok(())
    /// # }
    /// ```
    #[must_use]
    pub fn add_namespace(&self, namespace_uri: &str) -> u16 {
        let name = CString::new(namespace_uri).expect("namespace URI does not contain NUL bytes");
        let result = unsafe {
            UA_Server_addNamespace(
                // SAFETY: Cast to `mut` pointer, function is marked `UA_THREADSAFE`.
                self.as_mut_ptr(),
                name.as_ptr(),
            )
        };
        // PANIC: The only possible errors here are out-of-memory.
        assert!(result != 0, "namespace should have been added");
        result
    }

    /// Looks up namespace by its URI.
    ///
    /// This returns the found namespace index.
    ///
    /// # Examples
    ///
    /// ```
    /// # use open62541::{ServerBuilder, ua};
    /// #
    /// # #[tokio::main]
    /// # async fn main() -> anyhow::Result<()> {
    /// # let (server, _) = ServerBuilder::default().build();
    /// #
    /// let ns_index = server.add_namespace("http://hmi-project.com/UA/");
    ///
    /// let ns_uri = ua::String::new("http://hmi-project.com/UA/").unwrap();
    /// assert_eq!(server.get_namespace_by_name(&ns_uri), Some(ns_index));
    /// #
    /// # Ok(())
    /// # }
    /// ```
    #[must_use]
    pub fn get_namespace_by_name(&self, namespace_uri: &ua::String) -> Option<u16> {
        let mut found_index = 0;
        let status_code = ua::StatusCode::new(unsafe {
            UA_Server_getNamespaceByName(
                // SAFETY: Cast to `mut` pointer, function is marked `UA_THREADSAFE`.
                self.as_mut_ptr(),
                // SAFETY: The `String` is used for comparison with internal strings only. It is not
                // changed and it is only used in the scope of the function. This means ownership is
                // preserved and passing by value is safe here.
                DataType::to_raw_copy(namespace_uri),
                &raw mut found_index,
            )
        });
        if !status_code.is_good() {
            debug_assert_eq!(status_code.code(), UA_STATUSCODE_BADNOTFOUND);
            return None;
        }
        // Namespace index is always expected to fit into `u16`.
        found_index.try_into().ok()
    }

    /// Looks up namespace by its index.
    ///
    /// This returns the found namespace URI.
    ///
    /// # Examples
    ///
    /// ```
    /// # use open62541::{ServerBuilder, ua};
    /// #
    /// # #[tokio::main]
    /// # async fn main() -> anyhow::Result<()> {
    /// # let (server, _) = ServerBuilder::default().build();
    /// #
    /// let ns_index = server.add_namespace("http://hmi-project.com/UA/");
    ///
    /// let ns_uri = ua::String::new("http://hmi-project.com/UA/").unwrap();
    /// assert_eq!(server.get_namespace_by_index(ns_index), Some(ns_uri));
    /// #
    /// # Ok(())
    /// # }
    /// ```
    ///
    /// Namespace index 0 is always the OPC UA namespace with a fixed URI:
    ///
    /// ```
    /// # use open62541::{ServerBuilder, ua};
    /// #
    /// # #[tokio::main]
    /// # async fn main() -> anyhow::Result<()> {
    /// # let (server, _) = ServerBuilder::default().build();
    /// #
    /// let ns_uri = ua::String::new("http://opcfoundation.org/UA/").unwrap();
    /// assert_eq!(server.get_namespace_by_index(0), Some(ns_uri));
    /// #
    /// # Ok(())
    /// # }
    /// ```
    #[must_use]
    pub fn get_namespace_by_index(&self, namespace_index: u16) -> Option<ua::String> {
        let mut found_uri = ua::String::init();
        let status_code = ua::StatusCode::new(unsafe {
            UA_Server_getNamespaceByIndex(
                // SAFETY: Cast to `mut` pointer, function is marked `UA_THREADSAFE`.
                self.as_mut_ptr(),
                namespace_index.into(),
                found_uri.as_mut_ptr(),
            )
        });
        if !status_code.is_good() {
            // PANIC: The only other possible errors here are out-of-memory.
            debug_assert_eq!(status_code.code(), UA_STATUSCODE_BADNOTFOUND);
            return None;
        }
        Some(found_uri)
    }

    /// Adds node to address space.
    ///
    /// This returns the node ID that was actually inserted (when no explicit requested new node ID
    /// was given in `node`).
    ///
    /// # Errors
    ///
    /// This fails when the node cannot be added.
    pub fn add_node<T: Attributes>(&self, node: Node<T>) -> Result<ua::NodeId> {
        let Node {
            requested_new_node_id,
            parent_node_id,
            reference_type_id,
            browse_name,
            type_definition,
            attributes,
            context,
        } = node;

        let requested_new_node_id = requested_new_node_id.unwrap_or(ua::NodeId::null());

        // This out variable must be initialized without memory allocation because the call below
        // overwrites it in place, without releasing any held data first.
        let mut out_new_node_id = ua::NodeId::null();

        let status_code = ua::StatusCode::new(unsafe {
            UA_Server_addNode_begin(
                // SAFETY: Cast to `mut` pointer, function is marked `UA_THREADSAFE`.
                self.as_mut_ptr(),
                // Passing ownership is trivial with primitive value (`u32`).
                attributes.node_class().clone().into_raw(),
                // TODO: Verify that `UA_Server_addNode_begin()` does not take ownership.
                DataType::to_raw_copy(&requested_new_node_id),
                DataType::to_raw_copy(&parent_node_id),
                DataType::to_raw_copy(&reference_type_id),
                // TODO: Verify that `UA_Server_addNode_begin()` takes ownership.
                browse_name.clone().into_raw(),
                // TODO: Verify that `UA_Server_addNode_begin()` does not take ownership.
                DataType::to_raw_copy(&type_definition),
                attributes.as_node_attributes().as_ptr().cast(),
                attributes.attribute_type(),
                context.map_or(ptr::null_mut(), NodeContext::leak),
                out_new_node_id.as_mut_ptr(),
            )
        });
        Error::verify_good(&status_code)?;

        let status_code = ua::StatusCode::new(unsafe {
            UA_Server_addNode_finish(
                // SAFETY: Cast to `mut` pointer, function is marked `UA_THREADSAFE`.
                self.server.as_ptr().cast_mut(),
                // TODO: Verify that `UA_Server_addNode_finish()` does not take ownership.
                DataType::to_raw_copy(&out_new_node_id),
            )
        });
        Error::verify_good(&status_code)?;

        Ok(out_new_node_id)
    }

    /// Adds object node to address space.
    ///
    /// This returns the node ID that was actually inserted (when no explicit requested new node ID
    /// was given in `node`).
    ///
    /// # Errors
    ///
    /// This fails when the node cannot be added.
    pub fn add_object_node(&self, object_node: ObjectNode) -> Result<ua::NodeId> {
        let ObjectNode {
            requested_new_node_id,
            parent_node_id,
            reference_type_id,
            browse_name,
            type_definition,
            attributes,
        } = object_node;

        let requested_new_node_id = requested_new_node_id.unwrap_or(ua::NodeId::null());

        // This out variable must be initialized without memory allocation because the call below
        // overwrites it in place, without releasing any held data first.
        let mut out_new_node_id = ua::NodeId::null();

        let status_code = ua::StatusCode::new(unsafe {
            UA_Server_addNode_begin(
                // SAFETY: Cast to `mut` pointer, function is marked `UA_THREADSAFE`.
                self.as_mut_ptr(),
                // Passing ownership is trivial with primitive value (`u32`).
                ua::NodeClass::OBJECT.into_raw(),
                // TODO: Verify that `UA_Server_addNode_begin()` does not take ownership.
                DataType::to_raw_copy(&requested_new_node_id),
                DataType::to_raw_copy(&parent_node_id),
                DataType::to_raw_copy(&reference_type_id),
                // TODO: Verify that `UA_Server_addNode_begin()` takes ownership.
                browse_name.into_raw(),
                // TODO: Verify that `UA_Server_addNode_begin()` does not take ownership.
                DataType::to_raw_copy(&type_definition),
                attributes.as_node_attributes().as_ptr().cast(),
                ua::ObjectAttributes::data_type(),
                ptr::null_mut(),
                out_new_node_id.as_mut_ptr(),
            )
        });
        Error::verify_good(&status_code)?;

        let status_code = ua::StatusCode::new(unsafe {
            UA_Server_addNode_finish(
                // SAFETY: Cast to `mut` pointer, function is marked `UA_THREADSAFE`.
                self.server.as_ptr().cast_mut(),
                // TODO: Verify that `UA_Server_addNode_finish()` does not take ownership.
                DataType::to_raw_copy(&out_new_node_id),
            )
        });
        Error::verify_good(&status_code)?;

        Ok(out_new_node_id)
    }

    /// Adds variable node to address space.
    ///
    /// This returns the node ID that was actually inserted (when no explicit requested new node ID
    /// was given in `node`).
    ///
    /// # Errors
    ///
    /// This fails when the node cannot be added.
    pub fn add_variable_node(&self, variable_node: VariableNode) -> Result<ua::NodeId> {
        let VariableNode {
            requested_new_node_id,
            parent_node_id,
            reference_type_id,
            browse_name,
            type_definition,
            attributes,
        } = variable_node;

        let requested_new_node_id = requested_new_node_id.unwrap_or(ua::NodeId::null());

        // This out variable must be initialized without memory allocation because the call below
        // overwrites it in place, without releasing any held data first.
        let mut out_new_node_id = ua::NodeId::null();

        let status_code = ua::StatusCode::new(unsafe {
            UA_Server_addNode_begin(
                // SAFETY: Cast to `mut` pointer, function is marked `UA_THREADSAFE`.
                self.as_mut_ptr(),
                // Passing ownership is trivial with primitive value (`u32`).
                ua::NodeClass::VARIABLE.into_raw(),
                // TODO: Verify that `UA_Server_addNode_begin()` does not take ownership.
                DataType::to_raw_copy(&requested_new_node_id),
                DataType::to_raw_copy(&parent_node_id),
                DataType::to_raw_copy(&reference_type_id),
                // TODO: Verify that `UA_Server_addNode_begin()` takes ownership.
                browse_name.into_raw(),
                // TODO: Verify that `UA_Server_addNode_begin()` does not take ownership.
                DataType::to_raw_copy(&type_definition),
                attributes.as_node_attributes().as_ptr().cast(),
                ua::VariableAttributes::data_type(),
                ptr::null_mut(),
                out_new_node_id.as_mut_ptr(),
            )
        });
        Error::verify_good(&status_code)?;

        let status_code = ua::StatusCode::new(unsafe {
            UA_Server_addNode_finish(
                // SAFETY: Cast to `mut` pointer, function is marked `UA_THREADSAFE`.
                self.server.as_ptr().cast_mut(),
                // TODO: Verify that `UA_Server_addNode_finish()` does not take ownership.
                DataType::to_raw_copy(&out_new_node_id),
            )
        });
        Error::verify_good(&status_code)?;

        Ok(out_new_node_id)
    }

    /// Adds variable node with data source to address space.
    ///
    /// This returns the node ID that was actually inserted (when no explicit requested new node ID
    /// was given in `node`).
    ///
    /// # Errors
    ///
    /// This fails when the node cannot be added.
    pub fn add_data_source_variable_node(
        &self,
        variable_node: VariableNode,
        data_source: impl DataSource + 'static,
    ) -> Result<ua::NodeId> {
        let VariableNode {
            requested_new_node_id,
            parent_node_id,
            reference_type_id,
            browse_name,
            type_definition,
            attributes,
        } = variable_node;

        let requested_new_node_id = requested_new_node_id.unwrap_or(ua::NodeId::null());

        // This out variable must be initialized without memory allocation because the call below
        // overwrites it in place, without releasing any held data first.
        let mut out_new_node_id = ua::NodeId::null();

        // SAFETY: We store `node_context` inside the node to keep `data_source` alive.
        let (data_source, node_context) = unsafe { data_source::wrap_data_source(data_source) };
        let status_code = ua::StatusCode::new(unsafe {
            UA_Server_addCallbackValueSourceVariableNode(
                // SAFETY: Cast to `mut` pointer, function is marked `UA_THREADSAFE`.
                self.as_mut_ptr(),
                // TODO: Verify that `UA_Server_addCallbackValueSourceVariableNode()` takes ownership.
                requested_new_node_id.into_raw(),
                // TODO: Verify that `UA_Server_addCallbackValueSourceVariableNode()` takes ownership.
                parent_node_id.into_raw(),
                // TODO: Verify that `UA_Server_addCallbackValueSourceVariableNode()` takes ownership.
                reference_type_id.into_raw(),
                // TODO: Verify that `UA_Server_addCallbackValueSourceVariableNode()` takes ownership.
                browse_name.into_raw(),
                // TODO: Verify that `UA_Server_addCallbackValueSourceVariableNode()` takes ownership.
                type_definition.into_raw(),
                // TODO: Verify that `UA_Server_addCallbackValueSourceVariableNode()` takes ownership.
                attributes.into_raw(),
                data_source,
                node_context.leak(),
                out_new_node_id.as_mut_ptr(),
            )
        });
        // In case of an error, the node context has already been freed by the destructor. We must
        // not consume it ourselves (to avoid double-freeing). In case of success, the node context
        // will be consumed when the node is eventually deleted (`UA_ServerConfig::nodeLifecycle`).
        Error::verify_good(&status_code)?;

        Ok(out_new_node_id)
    }

    /// Adds method node to address space.
    ///
    /// This returns the node ID that was actually inserted (when no explicit requested new node ID
    /// was given in `node`), along with the node IDs for the input and output argument nodes.
    ///
    /// # Errors
    ///
    /// This fails when the node cannot be added.
    pub fn add_method_node(
        &self,
        method_node: MethodNode,
        callback: impl MethodCallback + 'static,
    ) -> Result<(ua::NodeId, (ua::NodeId, ua::NodeId))> {
        let MethodNode {
            requested_new_node_id,
            parent_node_id,
            reference_type_id,
            browse_name,
            attributes,
            input_arguments,
            input_arguments_requested_new_node_id,
            output_arguments,
            output_arguments_requested_new_node_id,
        } = method_node;

        let requested_new_node_id = requested_new_node_id.unwrap_or(ua::NodeId::null());

        // SAFETY: We store `node_context` inside the node to keep `data_source` alive.
        let (method_callback, node_context) =
            unsafe { method_callback::wrap_method_callback(callback) };

        let (input_arguments_size, input_arguments) = unsafe { input_arguments.as_raw_parts() };
        let (output_arguments_size, output_arguments) = unsafe { output_arguments.as_raw_parts() };

        // These out variables must be initialized without memory allocation because the call below
        // overwrites them in place, without releasing any held data first.
        let mut input_arguments_out_new_node_id = ua::NodeId::null();
        let mut output_arguments_out_new_node_id = ua::NodeId::null();
        let mut out_new_node_id = ua::NodeId::null();

        let status_code = ua::StatusCode::new(unsafe {
            UA_Server_addMethodNodeEx(
                // SAFETY: Cast to `mut` pointer, function is marked `UA_THREADSAFE`.
                self.as_mut_ptr(),
                // TODO: Verify that `UA_Server_addMethodNodeEx()` takes ownership.
                requested_new_node_id.into_raw(),
                // TODO: Verify that `UA_Server_addMethodNodeEx()` takes ownership.
                parent_node_id.into_raw(),
                // TODO: Verify that `UA_Server_addMethodNodeEx()` takes ownership.
                reference_type_id.into_raw(),
                // TODO: Verify that `UA_Server_addMethodNodeEx()` takes ownership.
                browse_name.clone().into_raw(),
                // TODO: Verify that `UA_Server_addMethodNodeEx()` takes ownership.
                attributes.into_raw(),
                method_callback,
                input_arguments_size,
                input_arguments,
                input_arguments_requested_new_node_id
                    .unwrap_or_else(ua::NodeId::null)
                    // TODO: Verify that `UA_Server_addMethodNodeEx()` takes ownership.
                    .into_raw(),
                input_arguments_out_new_node_id.as_mut_ptr(),
                output_arguments_size,
                output_arguments,
                output_arguments_requested_new_node_id
                    .unwrap_or_else(ua::NodeId::null)
                    // TODO: Verify that `UA_Server_addMethodNodeEx()` takes ownership.
                    .into_raw(),
                output_arguments_out_new_node_id.as_mut_ptr(),
                node_context.leak(),
                out_new_node_id.as_mut_ptr(),
            )
        });
        Error::verify_good(&status_code)?;

        Ok((
            out_new_node_id,
            (
                input_arguments_out_new_node_id,
                output_arguments_out_new_node_id,
            ),
        ))
    }

    /// Registers a custom DataType description (enum / structure) with the server.
    ///
    /// Custom types are stored in our own `UA_DataTypeArray` chain prepended to
    /// `config.customDataTypes`, so their addresses stay stable for the server lifetime and
    /// updated versions can shadow older definitions without invalidating live pointers.
    ///
    /// # Errors
    ///
    /// This fails when the description is invalid or the type ID already exists.
    pub fn add_data_type_from_description(&self, description: &ua::ExtensionObject) -> Result<()> {
        let mut data_type = self.allocate_data_type_from_description(description)?;
        // SAFETY: 持锁期间查找重复类型；我们的自管理链表同样被 open62541 纳入查找范围。
        unsafe {
            lockServer(self.as_mut_ptr());
            let _guard = RawServerLock(self.as_mut_ptr());
            if !open62541_sys::UA_Server_findDataType(self.as_mut_ptr(), &data_type.typeId)
                .is_null()
            {
                open62541_sys::UA_DataType_clear(&mut data_type);
                return Err(Error::new(ua::StatusCode::new(
                    open62541_sys::UA_STATUSCODE_BADNODEIDEXISTS,
                )));
            }
            self.push_custom_data_type(data_type).map(|_| ())
        }
    }

    /// Registers a new version of an already registered custom DataType description ahead of
    /// older definitions with the same type ID.
    ///
    /// The previous `UA_DataType` remains allocated and unchanged so existing variants,
    /// monitored-item caches and `StructureSpec`s keep their old layout valid. New lookups
    /// return the new definition. Callers are responsible for migrating runtime values to
    /// the returned type handle when the binary layout changed.
    ///
    /// # Errors
    ///
    /// This fails when the description is invalid or its type ID is not yet registered.
    pub fn add_data_type_version(
        &self,
        description: &ua::ExtensionObject,
    ) -> Result<CustomDataType> {
        let mut data_type = self.allocate_data_type_from_description(description)?;
        // SAFETY: 持锁期间确认旧版本存在后把新版本前插到查找链头部。
        unsafe {
            lockServer(self.as_mut_ptr());
            let _guard = RawServerLock(self.as_mut_ptr());
            if open62541_sys::UA_Server_findDataType(self.as_mut_ptr(), &data_type.typeId)
                .is_null()
            {
                open62541_sys::UA_DataType_clear(&mut data_type);
                return Err(Error::internal(
                    "cannot version unregistered custom DataType",
                ));
            }
            self.push_custom_data_type(data_type)
        }
    }

    /// Registers a custom DataType description and returns its live handle.
    ///
    /// Uses [`Self::add_data_type_from_description`] for a new type ID and
    /// [`Self::add_data_type_version`] when a definition with the same type ID already exists
    /// (for example after a namespace moved back to a previously used namespace index).
    ///
    /// # Errors
    ///
    /// This fails when the description is invalid or the type cannot be registered.
    pub fn register_data_type_description(
        &self,
        type_id: &ua::NodeId,
        description: &ua::ExtensionObject,
    ) -> Result<CustomDataType> {
        if self.find_custom_data_type(type_id).is_some() {
            return self.add_data_type_version(description);
        }
        self.add_data_type_from_description(description)?;
        self.find_custom_data_type(type_id).ok_or_else(|| {
            Error::internal("custom DataType missing after registration")
        })
    }

    /// Calls `UA_DataType_fromDescription` against the current custom type chain.
    fn allocate_data_type_from_description(
        &self,
        description: &ua::ExtensionObject,
    ) -> Result<open62541_sys::UA_DataType> {
        let mut data_type = std::mem::MaybeUninit::<open62541_sys::UA_DataType>::uninit();
        // SAFETY: 生成的 UA_DataType 拥有独立堆分配；调用方随后接管所有权。
        unsafe {
            lockServer(self.as_mut_ptr());
            let _guard = RawServerLock(self.as_mut_ptr());
            let custom_types = open62541_sys::UA_Server_getDataTypes(self.as_mut_ptr());
            let status = open62541_sys::UA_DataType_fromDescription(
                data_type.as_mut_ptr(),
                description.as_ptr(),
                custom_types,
            );
            Error::verify_good(&ua::StatusCode::new(status))?;
            Ok(data_type.assume_init())
        }
    }

    /// Prepends a constructed `UA_DataType` to the live server configuration chain.
    ///
    /// # Safety
    ///
    /// Caller must hold the recursive server lock.
    unsafe fn push_custom_data_type(
        &self,
        data_type: open62541_sys::UA_DataType,
    ) -> Result<CustomDataType> {
        let mut data_type = Box::new(data_type);
        let data_type_ptr: *mut open62541_sys::UA_DataType = &raw mut *data_type;
        let config = unsafe { &mut *open62541_sys::UA_Server_getConfig(self.as_mut_ptr()) };
        let previous_head = config.customDataTypes;
        let mut array = Box::new(open62541_sys::UA_DataTypeArray {
            next: previous_head,
            typesSize: 1,
            types: data_type_ptr,
            cleanup: false,
        });
        let array_ptr: *mut open62541_sys::UA_DataTypeArray = &raw mut *array;
        config.customDataTypes = array_ptr;
        self.server
            .custom_data_types
            .lock()
            .push(CustomDataTypeAllocation { array, data_type });
        Ok(CustomDataType(data_type_ptr.cast_const()))
    }

    /// Replaces an already registered custom DataType in place with a new description.
    ///
    /// The `UA_DataType` allocation owned by the server stays at the same address so existing
    /// pointers (variant type references, structure members, `StructureSpec`) remain valid.
    /// Callers must ensure that existing runtime values use a binary layout compatible with the
    /// new definition (for example enumeration values are always encoded as `Int32`).
    ///
    /// # Errors
    ///
    /// This fails when the type is not registered as a server-owned custom DataType, or when the
    /// new description is invalid.
    pub fn replace_data_type_from_description(
        &self,
        type_id: &ua::NodeId,
        description: &ua::ExtensionObject,
    ) -> Result<()> {
        // SAFETY: 持有递归服务器锁期间查找并原地替换 server 内部 customTypes 列表中的类型；
        // `UA_DataType_fromDescription` 成功后新类型拥有独立分配，旧类型清理后由原位写入接管。
        unsafe {
            lockServer(self.as_mut_ptr());
            let _guard = RawServerLock(self.as_mut_ptr());
            let custom_types = open62541_sys::UA_Server_getDataTypes(self.as_mut_ptr());
            let target = open62541_sys::UA_Server_findDataType(self.as_mut_ptr(), type_id.as_ptr());
            if target.is_null() || custom_types.is_null() {
                return Err(Error::internal("custom DataType is not registered"));
            }

            let mut owned = false;
            let mut array = custom_types;
            let mut new_type = std::mem::MaybeUninit::<open62541_sys::UA_DataType>::uninit();
            while !array.is_null() {
                let current = &*array;
                for index in 0..current.typesSize {
                    let slot = current.types.add(index);
                    if slot.cast_const() == target {
                        let status = open62541_sys::UA_DataType_fromDescription(
                            new_type.as_mut_ptr(),
                            description.as_ptr(),
                            custom_types,
                        );
                        Error::verify_good(&ua::StatusCode::new(status))?;
                        owned = true;
                        break;
                    }
                }
                if owned {
                    break;
                }
                array = current.next.cast_const();
            }
            if !owned {
                return Err(Error::internal(
                    "custom DataType is not owned by the server",
                ));
            }

            let old = target.cast_mut();
            open62541_sys::UA_DataType_clear(old);
            ptr::write(old, new_type.assume_init());
            Ok(())
        }
    }

    /// Reads the Value attribute of a variable node as a cloned Variant.
    ///
    /// # Errors
    ///
    /// This fails when the node does not exist or the attribute cannot be read.
    pub fn read_value(&self, node_id: &ua::NodeId) -> Result<ua::Variant> {
        let mut value = ua::Variant::init();
        let status_code = ua::StatusCode::new(unsafe {
            UA_Server_readValue(
                self.as_mut_ptr(),
                ua::NodeId::to_raw_copy(node_id),
                value.as_mut_ptr(),
            )
        });
        Error::verify_good(&status_code)?;
        Ok(value)
    }

    /// Looks up a custom DataType registered with the server (for example an
    /// enumeration added via [`Self::add_data_type_from_description`]).
    #[must_use]
    pub fn find_custom_data_type(&self, type_id: &ua::NodeId) -> Option<CustomDataType> {
        // SAFETY: `Self` holds a valid server pointer; `UA_Server_findDataType`
        // returns either null or a pointer owned by the server.
        let data_type = unsafe {
            open62541_sys::UA_Server_findDataType(self.as_mut_ptr(), type_id.as_ptr())
        };
        (!data_type.is_null()).then_some(CustomDataType(data_type))
    }

    /// Adds data type node to address space.
    ///
    /// This returns the node ID that was actually inserted (when no explicit requested new node ID
    /// was given in `node`).
    ///
    /// # Errors
    ///
    /// This fails when the node cannot be added.
    pub fn add_data_type_node(&self, data_type_node: DataTypeNode) -> Result<ua::NodeId> {
        let DataTypeNode {
            requested_new_node_id,
            parent_node_id,
            reference_type_id,
            browse_name,
            attributes,
        } = data_type_node;

        let requested_new_node_id = requested_new_node_id.unwrap_or(ua::NodeId::null());

        // This out variable must be initialized without memory allocation because the call below
        // overwrites it in place, without releasing any held data first.
        let mut out_new_node_id = ua::NodeId::null();

        let status_code = ua::StatusCode::new(unsafe {
            UA_Server_addDataTypeNode(
                // SAFETY: Cast to `mut` pointer, function is marked `UA_THREADSAFE`.
                self.as_mut_ptr(),
                // TODO: Verify that `UA_Server_addDataTypeNode()` takes ownership.
                requested_new_node_id.into_raw(),
                // TODO: Verify that `UA_Server_addDataTypeNode()` takes ownership.
                parent_node_id.into_raw(),
                // TODO: Verify that `UA_Server_addDataTypeNode()` takes ownership.
                reference_type_id.into_raw(),
                // TODO: Verify that `UA_Server_addDataTypeNode()` takes ownership.
                browse_name.into_raw(),
                // TODO: Verify that `UA_Server_addDataTypeNode()` takes ownership.
                attributes.into_raw(),
                ptr::null_mut(),
                out_new_node_id.as_mut_ptr(),
            )
        });
        Error::verify_good(&status_code)?;

        Ok(out_new_node_id)
    }

    /// Deletes node from address space.
    ///
    /// This also deletes all references leading to the node.
    ///
    /// # Errors
    ///
    /// This fails when the node cannot be deleted.
    pub fn delete_node(&self, node_id: &ua::NodeId) -> Result<()> {
        let status_code = ua::StatusCode::new(unsafe {
            UA_Server_deleteNode(
                // SAFETY: Cast to `mut` pointer, function is marked `UA_THREADSAFE`.
                self.as_mut_ptr(),
                // SAFETY: `UA_Server_deleteNode()` expects the node ID passed by value but does not
                // take ownership.
                ua::NodeId::to_raw_copy(node_id),
                // Delete all references to this node.
                true,
            )
        });
        Error::verify_good(&status_code)
    }

    /// Deletes node from address space, treating an already absent node as success.
    ///
    /// Used by incremental hot reload paths where a node may never have been registered
    /// (for example a View or Method skipped because its target namespace was unexposed).
    pub fn delete_node_if_exists(&self, node_id: &ua::NodeId) -> Result<()> {
        match self.delete_node(node_id) {
            Ok(()) => Ok(()),
            Err(error) if error.status_code() == ua::StatusCode::BADNODEIDUNKNOWN => Ok(()),
            Err(error) => Err(error),
        }
    }

    /// Adds a reference from one node to another.
    ///
    /// # Errors
    ///
    /// This fails when adding the reference fails.
    ///
    /// # Examples
    ///
    /// ```
    /// # use open62541::{DataType as _, Node, ServerBuilder, ua};
    /// # use open62541_sys::{UA_NS0ID_HASCOMPONENT, UA_NS0ID_OBJECTSFOLDER};
    /// use open62541_sys::{UA_NS0ID_ORGANIZES};
    ///
    /// # #[tokio::main]
    /// # async fn main() -> anyhow::Result<()> {
    /// # let (server, _) = ServerBuilder::default().build();
    /// #
    /// // let parent_one_node_id = server.add_node(/* snip */)?;
    /// # let parent_one_node_id = server.add_node(Node::new(
    /// #     ua::NodeId::ns0(UA_NS0ID_OBJECTSFOLDER),
    /// #     ua::NodeId::ns0(UA_NS0ID_ORGANIZES),
    /// #     ua::QualifiedName::new(1, "ParentOne"),
    /// #     ua::ObjectAttributes::init(),
    /// # ))?;
    /// // let parent_two_node_id = server.add_node(/* snip */)?;
    /// # let parent_two_node_id = server.add_node(Node::new(
    /// #     ua::NodeId::ns0(UA_NS0ID_OBJECTSFOLDER),
    /// #     ua::NodeId::ns0(UA_NS0ID_ORGANIZES),
    /// #     ua::QualifiedName::new(1, "ParentTwo"),
    /// #     ua::ObjectAttributes::init(),
    /// # ))?;
    ///
    /// let variable_node_id = server.add_node(Node::new(
    ///     parent_one_node_id.clone(),
    ///     ua::NodeId::ns0(UA_NS0ID_ORGANIZES),
    ///     ua::QualifiedName::new(1, "Variable"),
    ///     ua::VariableAttributes::init(),
    /// ))?;
    ///
    /// // This makes the variable available in two parents.
    /// server.add_reference(
    ///     &parent_two_node_id,
    ///     &ua::NodeId::ns0(UA_NS0ID_ORGANIZES),
    ///     &variable_node_id.clone().into(),
    ///     true,
    /// )?;
    ///
    /// // Duplicating an existing reference is not allowed.
    /// let error = server.add_reference(
    ///     &parent_one_node_id,
    ///     &ua::NodeId::ns0(UA_NS0ID_ORGANIZES),
    ///     &variable_node_id.clone().into(),
    ///     true,
    /// ).unwrap_err();
    /// assert_eq!(error.status_code(), ua::StatusCode::BADDUPLICATEREFERENCENOTALLOWED);
    /// #
    /// # Ok(())
    /// # }
    /// ```
    pub fn add_reference(
        &self,
        source_id: &ua::NodeId,
        reference_type_id: &ua::NodeId,
        target_id: &ua::ExpandedNodeId,
        is_forward: bool,
    ) -> Result<()> {
        let status_code = ua::StatusCode::new(unsafe {
            UA_Server_addReference(
                // SAFETY: Cast to `mut` pointer, function is marked `UA_THREADSAFE`.
                self.as_mut_ptr(),
                // SAFETY: The `NodeId` values are used to find internal pointers, are not modified
                // and no references to these variables exist beyond this function call. Passing by
                // value is safe here.
                DataType::to_raw_copy(source_id),
                DataType::to_raw_copy(reference_type_id),
                DataType::to_raw_copy(target_id),
                is_forward,
            )
        });
        Error::verify_good(&status_code)
    }

    /// Deletes a reference between two nodes.
    ///
    /// # Errors
    ///
    /// This fails when deleting the reference fails.
    pub fn delete_reference(
        &self,
        source_node_id: &ua::NodeId,
        reference_type_id: &ua::NodeId,
        target_node_id: &ua::ExpandedNodeId,
        is_forward: bool,
        delete_bidirectional: bool,
    ) -> Result<()> {
        let status_code = ua::StatusCode::new(unsafe {
            UA_Server_deleteReference(
                // SAFETY: Cast to `mut` pointer, function is marked `UA_THREADSAFE`.
                self.as_mut_ptr(),
                // SAFETY: The `NodeId` values are used to find internal pointers, are not modified
                // and no references to these variables exist beyond this function call. Passing by
                // value is safe here.
                DataType::to_raw_copy(source_node_id),
                DataType::to_raw_copy(reference_type_id),
                is_forward,
                DataType::to_raw_copy(target_node_id),
                delete_bidirectional,
            )
        });
        Error::verify_good(&status_code)
    }

    /// 与 [`Self::delete_reference`] 相同，但引用已不存在时视为成功。
    ///
    /// 用于节点类别切换等场景：旧类型节点提前删除时已摘除关联引用，后续配置更新
    /// 不再需要因这条引用已不存在而失败。
    pub fn delete_reference_if_exists(
        &self,
        source_node_id: &ua::NodeId,
        reference_type_id: &ua::NodeId,
        target_node_id: &ua::ExpandedNodeId,
        is_forward: bool,
        delete_bidirectional: bool,
    ) -> Result<()> {
        let status_code = ua::StatusCode::new(unsafe {
            UA_Server_deleteReference(
                // SAFETY: Cast to `mut` pointer, function is marked `UA_THREADSAFE`.
                self.as_mut_ptr(),
                // SAFETY: The `NodeId` values are used to find internal pointers, are not modified
                // and no references to these variables exist beyond this function call. Passing by
                // value is safe here.
                DataType::to_raw_copy(source_node_id),
                DataType::to_raw_copy(reference_type_id),
                is_forward,
                DataType::to_raw_copy(target_node_id),
                delete_bidirectional,
            )
        });
        if matches!(
            status_code.code(),
            UA_STATUSCODE_BADNOTFOUND
                | UA_STATUSCODE_BADNODEIDUNKNOWN
                | UA_STATUSCODE_UNCERTAINREFERENCENOTDELETED
        ) {
            return Ok(());
        }
        Error::verify_good(&status_code)
    }

    /// Creates an event.
    ///
    /// The order of the arguments matches that of `UA_Server_createEvent()`.
    /// Additional event fields and event instance data are not set by this helper.
    ///
    /// This returns the [`ua::EventId`] of the new event.
    ///
    /// # Errors
    ///
    /// This fails when the event could not be created.
    pub fn create_event(
        &self,
        origin_id: &ua::NodeId,
        event_type: &ua::NodeId,
        event_severity: u16,
        event_message: &ua::LocalizedText,
    ) -> Result<ua::EventId> {
        // This out variable must be initialized without memory allocation because the call below
        // overwrites it in place, without releasing any held data first.
        let mut out_event_id = ua::ByteString::init();
        let status_code = ua::StatusCode::new(unsafe {
            UA_Server_createEvent(
                // SAFETY: Cast to `mut` pointer, function is marked `UA_THREADSAFE`.
                self.as_mut_ptr(),
                // SAFETY: Passing as value is okay here, as the variables are only used for the
                // scope of the function and do not get modified.
                DataType::to_raw_copy(origin_id),
                DataType::to_raw_copy(event_type),
                event_severity,
                DataType::to_raw_copy(event_message),
                ptr::null(),
                ptr::null(),
                out_event_id.as_mut_ptr(),
            )
        });
        Error::verify_good(&status_code)?;
        let Some(event_id) = ua::EventId::new(out_event_id) else {
            return Err(Error::internal(
                "UA_Server_createEvent should return event ID",
            ));
        };
        Ok(event_id)
    }

    /// 创建带自定义字段的事件：`event_fields` 的键为 `QualifiedName(0, "/<字段名>")` 的
    /// 标准事件字段写法，open62541 在创建时复制对应字段值到事件实例。
    pub fn create_event_with_fields(
        &self,
        origin_id: &ua::NodeId,
        event_type: &ua::NodeId,
        event_severity: u16,
        event_message: &ua::LocalizedText,
        event_fields: &ua::KeyValueMap,
    ) -> Result<ua::EventId> {
        let mut out_event_id = ua::ByteString::init();
        let status_code = ua::StatusCode::new(unsafe {
            UA_Server_createEvent(
                // SAFETY: Cast to `mut` pointer, function is marked `UA_THREADSAFE`.
                self.as_mut_ptr(),
                // SAFETY: Passing as value is okay here, as the variables are only used for the
                // scope of the function and do not get modified.
                DataType::to_raw_copy(origin_id),
                DataType::to_raw_copy(event_type),
                event_severity,
                DataType::to_raw_copy(event_message),
                event_fields.as_ptr(),
                ptr::null(),
                out_event_id.as_mut_ptr(),
            )
        });
        Error::verify_good(&status_code)?;
        let Some(event_id) = ua::EventId::new(out_event_id) else {
            return Err(Error::internal(
                "UA_Server_createEvent should return event ID",
            ));
        };
        Ok(event_id)
    }

    /// Browses specific node.
    ///
    /// Use [`ua::BrowseDescription::default()`](ua::BrowseDescription) to set sensible defaults to
    /// browse a specific node's children (forward references of the `HierarchicalReferences` type)
    /// like this:
    ///
    /// ```
    /// # use open62541::{Result, Server, ua};
    /// use open62541_sys::UA_NS0ID_SERVER_SERVERSTATUS;
    ///
    /// # async fn example(server: &Server) -> Result<()> {
    /// let node_id = ua::NodeId::ns0(UA_NS0ID_SERVER_SERVERSTATUS);
    /// let browse_description = ua::BrowseDescription::default().with_node_id(&node_id);
    /// let (references, continuation_point) = server.browse(1000, &browse_description)?;
    /// # Ok(())
    /// # }
    /// ```
    ///
    /// # Errors
    ///
    /// This fails when the node does not exist or it cannot be browsed.
    pub fn browse(
        &self,
        max_references: usize,
        browse_description: &ua::BrowseDescription,
    ) -> BrowseResult {
        let max_references = u32::try_from(max_references).map_err(|_| {
            Error::internal("maximum references to return should be in range of u32")
        })?;
        let result = unsafe {
            ua::BrowseResult::from_raw(UA_Server_browse(
                // SAFETY: Cast to `mut` pointer, function is marked `UA_THREADSAFE`.
                self.as_mut_ptr(),
                max_references,
                browse_description.as_ptr(),
            ))
        };
        Error::verify_good(&result.status_code())?;
        to_browse_result(&result)
    }

    /// Browses continuation point for more references.
    ///
    /// This uses a continuation point returned from [`browse()`] whenever not all references were
    /// returned (due to `max_references`).
    ///
    /// # Errors
    ///
    /// This fails when the browsing was not successful.
    ///
    /// [`browse()`]: Self::browse
    pub fn browse_next(&self, continuation_point: &ua::ContinuationPoint) -> BrowseResult {
        let result = unsafe {
            ua::BrowseResult::from_raw(UA_Server_browseNext(
                // SAFETY: Cast to `mut` pointer, function is marked `UA_THREADSAFE`.
                self.as_mut_ptr(),
                // We do not release the continuation point but browse it instead.
                false,
                continuation_point.as_byte_string().as_ptr(),
            ))
        };
        Error::verify_good(&result.status_code())?;
        to_browse_result(&result)
    }

    /// Browses nodes recursively.
    ///
    /// This is a non-standard version of the `Browse` service that recurses into child nodes. This
    /// handles possible loops (that can occur for non-hierarchical references) and adds every node
    /// at most once to the resulting list.
    ///
    /// Nodes are only added if they match the `NodeClassMask` in the `BrowseDescription`. However,
    /// child nodes are still recursed into if the `NodeClass` does not match. So it is possible,
    /// for example, to get all `VariableNode`s below a certain `ObjectNode`, with additional
    /// objects in the hierarchy below.
    ///
    /// # Errors
    ///
    /// This fails when the browsing was not successful.
    ///
    /// # Examples
    ///
    /// ```
    /// # use std::collections::HashSet;
    /// # use open62541::{DataType as _, ServerBuilder, ua};
    /// use open62541_sys::UA_NS0ID_SERVER_SERVERSTATUS;
    ///
    /// # #[tokio::main]
    /// # async fn main() -> anyhow::Result<()> {
    /// # let (server, _) = ServerBuilder::default().build();
    /// #
    /// let targets = server.browse_recursive(
    ///     &ua::BrowseDescription::default().with_node_id(
    ///         &ua::NodeId::ns0(UA_NS0ID_SERVER_SERVERSTATUS),
    ///     ),
    /// )?;
    ///
    /// // Browse above returns the expected number of well-known nodes.
    /// assert_eq!(targets.len(), 12);
    /// # assert_eq!(
    /// #     targets
    /// #         .as_slice()
    /// #         .iter()
    /// #         .map(|node| node.node_id().as_ns0().unwrap())
    /// #         .collect::<HashSet<_>>(),
    /// #     HashSet::from([
    /// #         open62541_sys::UA_NS0ID_SERVER_SERVERSTATUS_BUILDINFO,
    /// #         open62541_sys::UA_NS0ID_SERVER_SERVERSTATUS_BUILDINFO_BUILDDATE,
    /// #         open62541_sys::UA_NS0ID_SERVER_SERVERSTATUS_BUILDINFO_BUILDNUMBER,
    /// #         open62541_sys::UA_NS0ID_SERVER_SERVERSTATUS_BUILDINFO_MANUFACTURERNAME,
    /// #         open62541_sys::UA_NS0ID_SERVER_SERVERSTATUS_BUILDINFO_PRODUCTNAME,
    /// #         open62541_sys::UA_NS0ID_SERVER_SERVERSTATUS_BUILDINFO_PRODUCTURI,
    /// #         open62541_sys::UA_NS0ID_SERVER_SERVERSTATUS_BUILDINFO_SOFTWAREVERSION,
    /// #         open62541_sys::UA_NS0ID_SERVER_SERVERSTATUS_CURRENTTIME,
    /// #         open62541_sys::UA_NS0ID_SERVER_SERVERSTATUS_SECONDSTILLSHUTDOWN,
    /// #         open62541_sys::UA_NS0ID_SERVER_SERVERSTATUS_SHUTDOWNREASON,
    /// #         open62541_sys::UA_NS0ID_SERVER_SERVERSTATUS_STARTTIME,
    /// #         open62541_sys::UA_NS0ID_SERVER_SERVERSTATUS_STATE,
    /// #     ])
    /// # );
    /// #
    /// # Ok(())
    /// # }
    /// ```
    pub fn browse_recursive(
        &self,
        browse_description: &ua::BrowseDescription,
    ) -> Result<ua::Array<ua::ExpandedNodeId>> {
        let mut result_size = 0;
        let mut result_ptr = ptr::null_mut();
        let status_code = ua::StatusCode::new(unsafe {
            UA_Server_browseRecursive(
                // SAFETY: Cast to `mut` pointer, function is marked `UA_THREADSAFE`.
                self.as_mut_ptr(),
                browse_description.as_ptr(),
                &raw mut result_size,
                &raw mut result_ptr,
            )
        });
        Error::verify_good(&status_code)?;
        let Some(result) = ua::Array::from_raw_parts(result_size, result_ptr) else {
            return Err(Error::internal("recursive browse should return result"));
        };
        Ok(result)
    }

    /// Browses simplified browse path.
    ///
    /// This specifies a relative path using [`ua::QualifiedName`] instead of [`ua::RelativePath`],
    /// using forward references and subtypes of `HierarchicalReferences`, matching the defaults of
    /// [`ua::BrowseDescription`]. All nodes followed by `browse_path` shall be of the node classes
    /// `Object` or `Variable`.
    ///
    /// See [`translate_browse_path_to_node_ids()`](Self::translate_browse_path_to_node_ids) if you
    /// need more control over the references involved.
    ///
    /// # Errors
    ///
    /// This fails when the browsing was not successful.
    ///
    /// # Examples
    ///
    /// ```
    /// # use open62541::{DataType as _, ServerBuilder, ua};
    /// use open62541_sys::{
    ///     UA_NS0ID_SERVER_SERVERSTATUS, UA_NS0ID_SERVER_SERVERSTATUS_BUILDINFO_PRODUCTNAME,
    /// };
    ///
    /// # #[tokio::main]
    /// # async fn main() -> anyhow::Result<()> {
    /// # let (server, _) = ServerBuilder::default().build();
    /// #
    /// let target_name_1 = ua::QualifiedName::new(0, "BuildInfo");
    /// let target_name_2 = ua::QualifiedName::new(0, "ProductName");
    ///
    /// let targets = server.browse_simplified_browse_path(
    ///     &ua::NodeId::ns0(UA_NS0ID_SERVER_SERVERSTATUS),
    ///     &[target_name_1, target_name_2],
    /// )?;
    ///
    /// // Translation above returns a single target.
    /// assert_eq!(targets.len(), 1);
    /// let target = &targets[0];
    ///
    /// // The given path leads to the right node ID.
    /// assert_eq!(
    ///     target.target_id(),
    ///     &ua::NodeId::ns0(UA_NS0ID_SERVER_SERVERSTATUS_BUILDINFO_PRODUCTNAME)
    ///         .into()
    /// );
    ///
    /// // All relative path elements were processed.
    /// assert_eq!(target.remaining_path_index(), None);
    /// #
    /// # Ok(())
    /// # }
    /// ```
    pub fn browse_simplified_browse_path(
        &self,
        origin: &ua::NodeId,
        browse_path: &[ua::QualifiedName],
    ) -> Result<ua::Array<ua::BrowsePathTarget>> {
        // SAFETY: The raw pointer is only used in the call below and `browse_path` is still alive
        // until the end of this function.
        let (browse_path_size, browse_path_ptr) =
            unsafe { ua::Array::raw_parts_from_slice(browse_path) };
        let result = unsafe {
            ua::BrowsePathResult::from_raw(UA_Server_browseSimplifiedBrowsePath(
                // SAFETY: Cast to `mut` pointer, function is marked `UA_THREADSAFE`.
                self.as_mut_ptr(),
                // SAFETY: The function expects a copy but does not take ownership. In particular,
                // memory lives only on the stack and is not released when the function returns.
                DataType::to_raw_copy(origin),
                browse_path_size,
                browse_path_ptr,
            ))
        };
        Error::verify_good(&result.status_code())?;
        let targets = result
            .targets()
            .ok_or(Error::internal("browse should return targets"))?;
        Ok(targets)
    }

    /// Translates browse path to node IDs.
    ///
    /// # Errors
    ///
    /// An error will be returned if the translation was not successful.
    ///
    /// # Examples
    ///
    /// ```
    /// # use open62541::{DataType as _, ServerBuilder, ua};
    /// use open62541_sys::{
    ///     UA_NS0ID_SERVER_SERVERSTATUS, UA_NS0ID_SERVER_SERVERSTATUS_BUILDINFO_PRODUCTNAME,
    /// };
    ///
    /// # #[tokio::main]
    /// # async fn main() -> anyhow::Result<()> {
    /// # let (server, _) = ServerBuilder::default().build();
    /// #
    /// let target_name_1 = ua::QualifiedName::new(0, "BuildInfo");
    /// let target_name_2 = ua::QualifiedName::new(0, "ProductName");
    ///
    /// let targets = server.translate_browse_path_to_node_ids(&ua::BrowsePath::init()
    ///     .with_starting_node(&ua::NodeId::ns0(UA_NS0ID_SERVER_SERVERSTATUS))
    ///     .with_relative_path(&ua::RelativePath::init()
    ///         .with_elements(&[
    ///             ua::RelativePathElement::init().with_target_name(&target_name_1),
    ///             ua::RelativePathElement::init().with_target_name(&target_name_2),
    ///         ])
    ///     )
    /// )?;
    ///
    /// // Translation above returns a single target.
    /// assert_eq!(targets.len(), 1);
    /// let target = &targets[0];
    ///
    /// // The given path leads to the right node ID.
    /// assert_eq!(
    ///     target.target_id(),
    ///     &ua::NodeId::ns0(UA_NS0ID_SERVER_SERVERSTATUS_BUILDINFO_PRODUCTNAME)
    ///         .into()
    /// );
    ///
    /// // All relative path elements were processed.
    /// assert_eq!(target.remaining_path_index(), None);
    /// #
    /// # Ok(())
    /// # }
    /// ```
    pub fn translate_browse_path_to_node_ids(
        &self,
        browse_path: &ua::BrowsePath,
    ) -> Result<ua::Array<ua::BrowsePathTarget>> {
        let result = unsafe {
            ua::BrowsePathResult::from_raw(UA_Server_translateBrowsePathToNodeIds(
                // SAFETY: Cast to `mut` pointer, function is marked `UA_THREADSAFE`.
                self.as_mut_ptr(),
                browse_path.as_ptr(),
            ))
        };
        Error::verify_good(&result.status_code())?;
        let targets = result
            .targets()
            .ok_or(Error::internal("translation should return targets"))?;
        Ok(targets)
    }

    /// Reads node attribute.
    ///
    /// This method supports static dispatch to the correct value type at compile time and can be
    /// used in two ways:
    ///
    /// 1. Use statically known attribute type `_T` from [`ua::AttributeId`] to get correct value
    ///    type directly.
    /// 2. Use dynamic [`ua::AttributeId`] value and handle the resulting [`ua::Variant`].
    ///
    /// Use [`DataValue::status()`] to check validity of result.
    ///
    /// # Examples
    ///
    /// ```
    /// # use open62541::{DataType as _, DataValue, ServerBuilder, ua};
    /// # use open62541_sys::UA_NS0ID_SERVER_SERVERSTATUS;
    /// #
    /// # #[tokio::main]
    /// # async fn main() -> anyhow::Result<()> {
    /// # let (server, _) = ServerBuilder::default().build();
    /// #
    /// let node_id = ua::NodeId::ns0(UA_NS0ID_SERVER_SERVERSTATUS);
    ///
    /// // Use static dispatch to get expected value type directly:
    /// let browse_name: ua::QualifiedName = server
    ///     .read_attribute(&node_id, ua::AttributeId::BROWSENAME_T)
    ///     .into_scalar_value()
    ///     .unwrap();
    /// // The type of `browse_name` is `ua::QualifiedName` here.
    /// assert_eq!(browse_name, ua::QualifiedName::new(0, "ServerStatus"));
    ///
    /// // Use dynamic attribute and unwrap `ua::Variant` manually:
    /// let attribute_id = ua::AttributeId::BROWSENAME;
    /// let browse_name: ua::Variant = server
    ///     .read_attribute(&node_id, &attribute_id)
    ///     .into_scalar_value()
    ///     .unwrap();
    /// // The type of `browse_name` is `ua::Variant` here. Let's unwrap it.
    /// let browse_name = browse_name.to_scalar::<ua::QualifiedName>().unwrap();
    /// assert_eq!(browse_name, ua::QualifiedName::new(0, "ServerStatus"));
    ///
    /// // When reading succeeds, the value might still be missing:
    /// let unknown_node_id = ua::NodeId::ns0(123_456_789);
    /// let result: DataValue<ua::NodeId> = server
    ///     .read_attribute(&unknown_node_id, ua::AttributeId::NODEID_T);
    /// assert!(!result.status().unwrap_or(ua::StatusCode::GOOD).is_good());
    /// assert_eq!(result.status(), Some(ua::StatusCode::BADNODEIDUNKNOWN));
    /// assert_eq!(result.value(), None);
    /// # // The identity-function closure serves as type assertion here.
    /// # result.into_scalar_value().map(|value: ua::NodeId| value);
    /// #
    /// # Ok(())
    /// # }
    /// ```
    pub fn read_attribute<T: Attribute>(
        &self,
        node_id: &ua::NodeId,
        attribute: T,
    ) -> DataValue<T::Value> {
        let item = ua::ReadValueId::init()
            .with_node_id(node_id)
            .with_attribute_id(&attribute.id());

        let result = unsafe {
            ua::DataValue::from_raw(UA_Server_read(
                self.as_mut_ptr(),
                item.as_ptr(),
                // TODO: Add method argument for this? We return timestamps in `DataValue` and they
                // should not end up always being `None` by default.
                ua::TimestampsToReturn::BOTH.into_raw(),
            ))
        };

        result.cast()
    }

    /// Writes node value.
    ///
    /// # Errors
    ///
    /// This fails when the node does not exist or its value attribute cannot be written.
    /// 直接替换变量节点的内部值，跳过与当前 DataType 属性的一致性校验。
    ///
    /// 仅用于数据类型迁移：先写入新自定义类型的 Variant，再通过 `write_data_type` 更新
    /// DataType 属性；节点带回调数据源时不应调用此方法。
    pub fn set_internal_value_unchecked(
        &self,
        node_id: &ua::NodeId,
        value: &ua::Variant,
    ) -> Result<()> {
        let data_value = ua::DataValue::new(value.clone());
        // SAFETY: `UA_DataValue` 透明包装原始类型，引用在调用期间有效；函数内部复制值。
        let raw_value = unsafe { DataType::as_ref(&data_value) };
        let status_code = ua::StatusCode::new(unsafe {
            UA_Server_setVariableNode_internalValueSource(
                // SAFETY: 函数标记为 UA_THREADSAFE，内部加锁。
                self.as_mut_ptr(),
                DataType::to_raw_copy(node_id),
                raw_value,
                ptr::null(),
            )
        });
        Error::verify_good(&status_code)
    }

    pub fn write_value(&self, node_id: &ua::NodeId, value: &ua::Variant) -> Result<()> {
        let status_code = ua::StatusCode::new(unsafe {
            UA_Server_writeValue(
                // SAFETY: Cast to `mut` pointer, function is marked `UA_THREADSAFE`.
                self.as_mut_ptr(),
                // SAFETY: The function expects copies but does not take ownership. It is a wrapper
                // that internally delegates to `__UA_Server_write()` by pointer.
                DataType::to_raw_copy(node_id),
                DataType::to_raw_copy(value),
            )
        });
        Error::verify_good(&status_code)
    }

    /// Writes a `DataValue` to a node.
    ///
    /// # Errors
    ///
    /// This fails when the node does not exist or its value attribute cannot be written.
    pub fn write_data_value(&self, node_id: &ua::NodeId, value: &ua::DataValue) -> Result<()> {
        let status_code = ua::StatusCode::new(unsafe {
            UA_Server_writeDataValue(
                // SAFETY: Cast to `mut` pointer, function is marked `UA_THREADSAFE`.
                self.as_mut_ptr(),
                // SAFETY: The function expects copies but does not take ownership. It is a wrapper
                // that internally delegates to `__UA_Server_write()` by pointer.
                DataType::to_raw_copy(node_id),
                DataType::to_raw_copy(value),
            )
        });
        Error::verify_good(&status_code)
    }

    /// Reads object property.
    ///
    /// # Errors
    ///
    /// This fails when reading the object property was not successful.
    ///
    /// # Examples
    ///
    /// ```
    /// # use open62541::{DataType as _, Node, ServerBuilder, ua};
    /// # use open62541_sys::{
    /// #     UA_NS0ID_HASPROPERTY, UA_NS0ID_OBJECTSFOLDER, UA_NS0ID_ORGANIZES, UA_NS0ID_STRING,
    /// # };
    /// #
    /// # #[tokio::main]
    /// # async fn main() -> anyhow::Result<()> {
    /// # let (server, _) = ServerBuilder::default().build();
    /// #
    /// # let object_node_id = server.add_node(Node::new(
    /// #     ua::NodeId::ns0(UA_NS0ID_OBJECTSFOLDER),
    /// #     ua::NodeId::ns0(UA_NS0ID_ORGANIZES),
    /// #     ua::QualifiedName::new(1, "SomeObject"),
    /// #     ua::ObjectAttributes::init(),
    /// # ))?;
    /// # let variable_node_id = server.add_node(Node::new(
    /// #     object_node_id.clone(),
    /// #     ua::NodeId::ns0(UA_NS0ID_HASPROPERTY),
    /// #     ua::QualifiedName::new(1, "SomeVariable"),
    /// #     ua::VariableAttributes::init()
    /// #         .with_data_type(&ua::NodeId::ns0(UA_NS0ID_STRING))
    /// #         .with_value_rank(-1),
    /// # ))?;
    /// #
    /// # server.write_object_property(
    /// #     &object_node_id,
    /// #     &ua::QualifiedName::new(1, "SomeVariable"),
    /// #     &ua::Variant::scalar(ua::String::new("LoremIpsum")?),
    /// # )?;
    /// #
    /// let value = server.read_object_property(
    ///     &object_node_id,
    ///     &ua::QualifiedName::new(1, "SomeVariable"),
    /// )?;
    /// # assert_eq!(
    /// #     value.as_scalar::<ua::String>().and_then(ua::String::as_str),
    /// #     Some("LoremIpsum")
    /// # );
    /// #
    /// # Ok(())
    /// # }
    /// ```
    pub fn read_object_property(
        &self,
        object_id: &ua::NodeId,
        property_name: &ua::QualifiedName,
    ) -> Result<ua::Variant> {
        let mut value = ua::Variant::init();
        let status_code = ua::StatusCode::new(unsafe {
            UA_Server_readObjectProperty(
                // SAFETY: Cast to `mut` pointer, function is marked `UA_THREADSAFE`.
                self.as_mut_ptr(),
                // SAFETY: The function expects copies but does not take ownership. In particular,
                // memory lives only on the stack and is not released when the function returns.
                DataType::to_raw_copy(object_id),
                DataType::to_raw_copy(property_name),
                value.as_mut_ptr(),
            )
        });
        Error::verify_good(&status_code)?;
        Ok(value)
    }

    /// Writes object property.
    ///
    /// The property is represented as a `VariableNode` with a `HasProperty` reference from the
    /// `ObjectNode`. The `VariableNode` is identified by its `BrowseName`. Writing the property
    /// sets the value attribute of the `VariableNode`.
    ///
    /// # Errors
    ///
    /// This fails when writing the object property was not successful.
    ///
    /// # Examples
    ///
    /// ```
    /// # use open62541::{DataType as _, Node, ServerBuilder, ua};
    /// # use open62541_sys::{
    /// #     UA_NS0ID_HASPROPERTY, UA_NS0ID_OBJECTSFOLDER, UA_NS0ID_ORGANIZES, UA_NS0ID_STRING,
    /// # };
    /// #
    /// # #[tokio::main]
    /// # async fn main() -> anyhow::Result<()> {
    /// # let (server, _) = ServerBuilder::default().build();
    /// #
    /// # let object_node_id = server.add_node(Node::new(
    /// #     ua::NodeId::ns0(UA_NS0ID_OBJECTSFOLDER),
    /// #     ua::NodeId::ns0(UA_NS0ID_ORGANIZES),
    /// #     ua::QualifiedName::new(1, "SomeObject"),
    /// #     ua::ObjectAttributes::init(),
    /// # ))?;
    /// # let variable_node_id = server.add_node(Node::new(
    /// #     object_node_id.clone(),
    /// #     ua::NodeId::ns0(UA_NS0ID_HASPROPERTY),
    /// #     ua::QualifiedName::new(1, "SomeVariable"),
    /// #     ua::VariableAttributes::init()
    /// #         .with_data_type(&ua::NodeId::ns0(UA_NS0ID_STRING))
    /// #         .with_value_rank(-1),
    /// # ))?;
    /// #
    /// server.write_object_property(
    ///     &object_node_id,
    ///     &ua::QualifiedName::new(1, "SomeVariable"),
    ///     &ua::Variant::scalar(ua::String::new("LoremIpsum")?),
    /// )?;
    /// #
    /// # Ok(())
    /// # }
    /// ```
    pub fn write_object_property(
        &self,
        object_id: &ua::NodeId,
        property_name: &ua::QualifiedName,
        value: &ua::Variant,
    ) -> Result<()> {
        let status_code = ua::StatusCode::new(unsafe {
            UA_Server_writeObjectProperty(
                // SAFETY: Cast to `mut` pointer, function is marked `UA_THREADSAFE`.
                self.as_mut_ptr(),
                // SAFETY: The function expects copies but does not take ownership. In particular,
                // memory lives only on the stack and is not released when the function returns.
                DataType::to_raw_copy(object_id),
                DataType::to_raw_copy(property_name),
                DataType::to_raw_copy(value),
            )
        });
        Error::verify_good(&status_code)
    }

    /// Gets server statistics.
    #[must_use]
    pub fn statistics(&self) -> ua::ServerStatistics {
        unsafe {
            ua::ServerStatistics::from_raw(UA_Server_getStatistics(
                // SAFETY: Cast to `mut` pointer, function is marked `UA_THREADSAFE`.
                self.as_mut_ptr(),
            ))
        }
    }

    /// Access server configuration.
    ///
    /// This waits for [`ServerRunner`] to be idle, i.e. either before running startup or in-between
    /// calls to `UA_Server_run_iterate()` or after running shutdown. The runner continues only when
    /// the returned guard is dropped. Supply callback function to wait for a specific runner state.
    ///
    /// # Safety
    ///
    /// While the resulting guard is alive, no other server functions outside the runner must be run
    /// that mutate the config.
    unsafe fn wait_for_config(
        &self,
        mut f: impl FnMut(RunnerStateInner) -> bool,
    ) -> ServerConfigGuard<'_> {
        let mut state_guard = self.state.lock();

        state_guard.wait_while(|state| !f(state));

        // SAFETY: Cast to `mut` pointer. Function is not marked `UA_THREADSAFE`, but the pointer it
        // returns is not changed after the server has been created: `server->config`. Documentation
        // of `UA_Server_getConfig()` tells us that the config must not be adjusted while the server
        // is running, so we only return an immutable reference.
        //
        // In addition, by binding the lifetime of the resulting reference to the guard, we know for
        // sure that no runner function is being executed while this reference is alive.
        let config = unsafe { &*UA_Server_getConfig(self.as_mut_ptr()) };

        ServerConfigGuard {
            config,
            guard: state_guard,
        }
    }
}

#[derive(Debug)]
pub struct ServerRunner {
    // Shares ownership of the server (and the node lifecycle callbacks its configuration borrows)
    // with [`Server`].
    server: Arc<SharedServer>,

    /// [`AccessControl`] instances may hold additional data that must be kept alive while the server
    /// is running. The sentinel value cleans this up when it is dropped (i.e. when the runner is
    /// dropped, after the server has stopped). Never read directly.
    #[expect(dead_code, reason = "kept alive for the running server to borrow")]
    access_control_sentinel: Option<Box<dyn Any + Send>>,

    state: Arc<RunnerState>,
}

impl ServerRunner {
    #[must_use]
    fn new(
        server: Arc<SharedServer>,
        access_control_sentinel: Option<Box<dyn Any + Send>>,
        state: Arc<RunnerState>,
    ) -> Self {
        Self {
            server,
            access_control_sentinel,
            state,
        }
    }

    /// Runs the server.
    ///
    /// # Errors
    ///
    /// This fails when the server cannot be started.
    #[deprecated = "Use `Self::run_until_interrupt()` instead."]
    pub fn run(self) -> Result<()> {
        self.run_until_interrupt()
    }

    /// Runs the server until interrupted.
    ///
    /// The server is shut down cleanly upon receiving the `SIGINT` signal at which point the method
    /// returns.
    ///
    /// # Errors
    ///
    /// This fails when the server cannot be started.
    pub fn run_until_interrupt(self) -> Result<()> {
        let Self { server, state, .. } = &self;

        let mut state_guard = state.lock();

        // PANIC: We consume `self` and nobody else writes the server state.
        debug_assert!(matches!(state_guard.state(), RunnerStateInner::Idle));
        log::info!("Running server");

        // TODO: Refactor to use `UA_Server_run_startup()` and `UA_Server_run_shutdown()`. As it is,
        // we cannot know when the server startup was completed and thus cannot write correct state.
        let status_code = ua::StatusCode::new(unsafe {
            UA_Server_runUntilInterrupt(
                // SAFETY: Cast to `mut` pointer. Function is not marked `UA_THREADSAFE` but we make
                // sure that it can only be invoked a single time (ownership of `ServerRunner`). The
                // examples in `open62541` demonstrate that running the server in its own thread and
                // interacting with it as we do through `Server` is okay.
                server.as_ptr().cast_mut(),
            )
        });
        match Error::verify_good(&status_code) {
            Ok(()) => state_guard.set_state(RunnerStateInner::Shutdown),
            Err(err) => {
                state_guard.set_state(RunnerStateInner::Error);
                return Err(err);
            }
        }

        Ok(())
    }

    /// Runs the server until it is cancelled.
    ///
    /// The server is shut down cleanly when `is_cancelled` returns true at which point the method
    /// returns.
    ///
    /// # Errors
    ///
    /// This fails when the server cannot be started.
    pub fn run_until_cancelled(self, mut is_cancelled: impl FnMut() -> bool) -> Result<()> {
        let Self { server, state, .. } = &self;

        let mut state_guard = state.lock();

        // PANIC: We consume `self` and nobody else writes the server state.
        debug_assert!(matches!(state_guard.state(), RunnerStateInner::Idle));
        log::info!("Starting up server");

        let status_code = ua::StatusCode::new(unsafe {
            // The prologue part of `UA_Server_run()`.
            UA_Server_run_startup(
                // SAFETY: Cast to `mut` pointer. Function is not marked `UA_THREADSAFE` but we make
                // sure that it can only be invoked a single time (ownership of `ServerRunner`). The
                // examples in `open62541` demonstrate that running the server in its own thread and
                // interacting with it as we do through `Server` is okay.
                server.as_ptr().cast_mut(),
            )
        });
        match Error::verify_good(&status_code) {
            Ok(()) => state_guard.set_state(RunnerStateInner::Startup),
            Err(err) => {
                state_guard.set_state(RunnerStateInner::Error);
                return Err(err);
            }
        }

        // `UA_Server_run_iterate(waitInternal = true)` blocks until the next scheduled callback
        // (up to 10 s when idle). A short no-op repeated callback bounds that wait without polling
        // in a tight loop, so SIGTERM shutdown and config reload are observed promptly while
        // normal request throughput is unaffected.
        let mut heartbeat_id: u64 = 0;
        let heartbeat_status = unsafe {
            UA_Server_addRepeatedCallback(
                server.as_ptr().cast_mut(),
                Some(heartbeat_callback),
                ptr::null_mut(),
                20.0,
                &mut heartbeat_id,
            )
        };
        let heartbeat = ua::StatusCode::from_raw(heartbeat_status).is_good();
        if !heartbeat {
            log::warn!("Failed to add server heartbeat callback: {heartbeat_status}");
        }

        while !is_cancelled() {
            // Track time of iteration start to report iteration times below.
            let start_of_iteration = Instant::now();

            log::trace!("Running iterate");

            unsafe {
                // Execute a single iteration of the server's main loop. With the heartbeat
                // callback scheduled every 20 ms, this wait is bounded even when idle.
                let _ = UA_Server_run_iterate(
                    // SAFETY: Cast to `mut` pointer. This is safe despite missing `UA_THREADSAFE`.
                    server.as_ptr().cast_mut(),
                    heartbeat,
                );
            }

            // Allow accessing `Server::config()` between iterations if necessary.
            state_guard.yield_now();

            if !heartbeat {
                // Fallback when the heartbeat could not be installed: poll slowly instead of
                // blocking up to 10 s in `UA_Server_run_iterate`.
                std::thread::sleep(Duration::from_millis(1));
            }

            let time_taken = start_of_iteration.elapsed();
            log::trace!("Iterate run took {time_taken:?}");
        }

        log::info!("Shutting down cancelled server");

        if heartbeat_id != 0 {
            unsafe {
                UA_Server_removeCallback(server.as_ptr().cast_mut(), heartbeat_id);
            }
        }

        let status_code = ua::StatusCode::new(unsafe {
            // The epilogue part of `UA_Server_run()`.
            UA_Server_run_shutdown(
                // SAFETY: Cast to `mut` pointer. This is safe despite missing `UA_THREADSAFE`.
                server.as_ptr().cast_mut(),
            )
        });
        match Error::verify_good(&status_code) {
            Ok(()) => state_guard.set_state(RunnerStateInner::Shutdown),
            Err(err) => {
                state_guard.set_state(RunnerStateInner::Error);
                // Unexpected error.
                log::error!("Shutdown of cancelled server failed with {err}");
                // We do not forward this error to the caller: it happened during shutdown and there
                // is not much we can do now (errors during startup are handled and returned above).
                return Ok(());
            }
        }

        Ok(())
    }
}

unsafe extern "C" fn heartbeat_callback(_server: *mut UA_Server, _data: *mut c_void) {}

impl Drop for ServerRunner {
    fn drop(&mut self) {
        let mut state_guard = self.state.lock();

        // Prevent deadlock when dropped without run method executed.
        if matches!(state_guard.state(), RunnerStateInner::Idle) {
            state_guard.set_state(RunnerStateInner::Error);
        }
    }
}

/// Converts [`ua::BrowseResult`] to our public result type.
fn to_browse_result(result: &ua::BrowseResult) -> BrowseResult {
    // Make sure to verify the inner status code inside `BrowseResult`. The service request finishes
    // without error, even when browsing the node has failed.
    Error::verify_good(&result.status_code())?;

    let Some(references) = result.references() else {
        return Err(Error::internal("browse should return references"));
    };

    Ok((references.into_vec(), result.continuation_point()))
}

/// Sets `config.nodeLifecycle` to the given value.
///
/// # Safety
///
/// This must be called before the server accesses `config.nodeLifecycle`.
///
/// The boxed value `global_node_lifecycle` must be kept alive (and not moved out of its `Box`) until
/// the server has been deleted. Ownership is transferred to [`SharedServer`], which guarantees this.
unsafe fn set_global_node_lifecycle(
    config: &mut ua::ServerConfig,
    global_node_lifecycle: &mut Box<UA_GlobalNodeLifecycle>,
) {
    let config = unsafe { config.as_mut() };

    // PANIC: Nobody else has initialized the node lifecycle callbacks before.
    debug_assert!(config.nodeLifecycle.is_null());

    // Store a pointer to the `Box`-allocated `global_node_lifecycle` in the config. The `Box` is kept
    // alive by `SharedServer` for as long as the server exists; the heap address is stable across the
    // move of the `Box` into `SharedServer`.
    config.nodeLifecycle = &raw mut *global_node_lifecycle.as_mut();
}

#[cfg(test)]
mod tests {
    use crate::ua;

    use super::CustomDataType;

    #[test]
    fn enum_i32_scalar_rejects_empty_array_sentinel() {
        let empty = ua::Variant::array(ua::Array::<ua::Enumeration>::from_slice(&[]));
        assert_eq!(CustomDataType::enum_i32_scalar(&empty), None);
    }
}
