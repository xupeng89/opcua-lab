//! 基于角色的节点级读写授权。
//!
//! open62541 自带的访问控制插件只提供“登录后拥有全部权限”。这里在默认插件
//! 之上覆盖 `getUserAccessLevel` / `closeSession` 回调：
//! 登录时把用户角色写入会话上下文，读取点位权限时按角色裁剪读/写位。
//!
//! 限制：浏览仍对所有已登录用户开放，未登记角色规则的点位保持默认权限。

use std::{
    cell::RefCell,
    collections::{HashMap, HashSet},
    ffi::c_void,
    ptr,
    sync::{Arc, RwLock},
    time::{SystemTime, UNIX_EPOCH},
};

use anyhow::{Result, ensure};
use comm_points::{AccessLevel, MethodConfig, PointConfig, PointsConfig, UserAccessLevel};
use open62541::{AccessControl, DataType as _, Error, ua};
use open62541_sys::{
    UA_AccessControl, UA_AccessControl_defaultWithLoginCallback, UA_Boolean, UA_Byte,
    UA_ByteString, UA_CertificateGroup_Memorystore,
    UA_NS0ID_SERVERCONFIGURATION_CERTIFICATEGROUPS_DEFAULTAPPLICATIONGROUP,
    UA_NS0ID_SERVERCONFIGURATION_CERTIFICATEGROUPS_DEFAULTUSERTOKENGROUP, UA_NodeId,
    UA_STATUSCODE_BADINTERNALERROR, UA_STATUSCODE_BADUSERACCESSDENIED, UA_STATUSCODE_GOOD,
    UA_Server, UA_ServerConfig, UA_String, UA_UsernamePasswordLogin,
};

use crate::rejected::{RejectedStore, wrap_certificate_group};
use crate::security::{ADMIN_ROLE, SecuritySettings, UserAccount};

const FULL_ACCESS: u8 = 0xFF;

type Policies = Arc<RwLock<HashMap<ua::NodeId, NodePolicy>>>;
type MethodPolicies = Arc<RwLock<HashMap<ua::NodeId, MethodPolicy>>>;

struct NodePolicy {
    /// 点位允许具备的访问能力（配置 `access`），是角色权限的上限。
    access: AccessLevel,
    /// `None` 表示所有已登录用户可读。
    read_roles: Option<HashSet<String>>,
    /// `None` 表示所有已登录用户可写。
    write_roles: Option<HashSet<String>>,
}

impl NodePolicy {
    /// 角色规则是否允许读（不含点位访问能力）。
    fn role_allows_read(&self, role: &str) -> bool {
        self.read_roles
            .as_ref()
            .is_none_or(|roles| roles.contains(role))
    }

    /// 角色规则是否允许写（不含点位访问能力）。
    fn role_allows_write(&self, role: &str) -> bool {
        self.write_roles
            .as_ref()
            .is_none_or(|roles| roles.contains(role))
    }

    /// 当前用户的实际读权限 = 点位访问能力 ∩ 角色规则。
    fn read_allowed(&self, role: &str) -> bool {
        self.user_access(role).can_read()
    }

    /// 当前用户的实际写权限 = 点位访问能力 ∩ 角色规则。
    fn write_allowed(&self, role: &str) -> bool {
        self.user_access(role).can_write()
    }

    /// 当前用户的有效访问能力（对应 OPC UA `UserAccessLevel`）。
    fn user_access(&self, role: &str) -> UserAccessLevel {
        UserAccessLevel::from_access_and_roles(
            self.access,
            self.role_allows_read(role),
            self.role_allows_write(role),
        )
    }
}

struct MethodPolicy {
    /// 配置里的方法 ID，审计行直接使用，避免输出 NodeId。
    id: String,
    roles: HashSet<String>,
}

pub struct Authorization {
    users: Vec<UserAccount>,
    policies: Policies,
    method_policies: MethodPolicies,
}

impl Authorization {
    /// 构建授权；未配置 `security.users` 时返回 `None`（不启用节点级授权）。
    pub fn from_config(security: &SecuritySettings, points: &PointsConfig) -> Result<Option<Self>> {
        if security.users.is_empty() {
            ensure!(
                points.methods.is_empty(),
                "配置了 methods 但未配置 security.users"
            );
            ensure!(
                points
                    .points
                    .iter()
                    .all(|point| point.read_roles.is_none() && point.write_roles.is_none()),
                "点位配置了 read_roles/write_roles，但未配置 security.users"
            );
            return Ok(None);
        }

        let configured_roles: HashSet<&str> = security
            .users
            .iter()
            .map(|user| user.role.as_str())
            .collect();
        for point in &points.points {
            for role in point
                .read_roles
                .iter()
                .flatten()
                .chain(point.write_roles.iter().flatten())
            {
                ensure!(
                    role == ADMIN_ROLE || configured_roles.contains(role.as_str()),
                    "点位 {} 引用了未配置的角色: {role}",
                    point.id
                );
            }
        }
        for method in &points.methods {
            ensure!(
                method.role == ADMIN_ROLE || configured_roles.contains(method.role.as_str()),
                "方法 {} 引用了未配置的角色: {}",
                method.id,
                method.role
            );
        }

        Ok(Some(Self {
            users: security.users.clone(),
            policies: Arc::new(RwLock::new(HashMap::new())),
            method_policies: Arc::new(RwLock::new(HashMap::new())),
        }))
    }

    /// 节点创建后登记点位访问能力与角色规则。
    ///
    /// 所有点位节点都登记：即使未配置角色规则，也要把点位自身的 `access`（只读/读写）
    /// 反映到 `UserAccessLevel`，避免“角色允许写但点位只读”时回调错误返回写位。
    pub fn register_point(&self, node_id: ua::NodeId, point: &PointConfig) {
        let policy = NodePolicy {
            access: point.access_level(),
            read_roles: point
                .read_roles
                .as_ref()
                .map(|roles| roles.iter().cloned().collect()),
            write_roles: point
                .write_roles
                .as_ref()
                .map(|roles| roles.iter().cloned().collect()),
        };

        if let Ok(mut policies) = self.policies.write() {
            policies.insert(node_id, policy);
        }
    }

    /// 运行时删除点位：注销该节点的访问能力与角色规则。
    pub fn unregister_point(&self, node_id: &ua::NodeId) {
        if let Ok(mut policies) = self.policies.write() {
            policies.remove(node_id);
        }
    }

    /// HistoryRead 的会话级读取校验：与普通 Read 使用同一份点位 read_roles。
    ///
    /// `session_context` 由 `login_callback` 写入，未登录/匿名会话为空指针。
    pub(crate) fn history_read_allowed(session_context: *mut c_void, node_id: &ua::NodeId) -> bool {
        if session_context.is_null() {
            return false;
        }

        // SAFETY: 上下文由 `login_callback` 创建，生命周期由 open62541 会话持有。
        let identity = unsafe { &*(session_context.cast::<SessionIdentity>()) };
        if identity.role == ADMIN_ROLE {
            return true;
        }

        let Ok(policies) = identity.policies.read() else {
            return false;
        };
        policies
            .get(node_id)
            .is_none_or(|policy| policy.read_allowed(&identity.role))
    }

    /// HistoryUpdate 的会话级校验：与普通 Write 使用同一份点位 write_roles。
    pub(crate) fn history_update_allowed(
        session_context: *mut c_void,
        node_id: &ua::NodeId,
    ) -> bool {
        if session_context.is_null() {
            return false;
        }

        // SAFETY: 上下文由 `login_callback` 创建，生命周期由 open62541 会话持有。
        let identity = unsafe { &*(session_context.cast::<SessionIdentity>()) };
        if identity.role == ADMIN_ROLE {
            return true;
        }

        let Ok(policies) = identity.policies.read() else {
            return false;
        };
        policies
            .get(node_id)
            .is_none_or(|policy| policy.write_allowed(&identity.role))
    }

    /// HistoryUpdate 修改信息的用户字段：返回会话用户名，匿名会话为空字符串。
    pub(crate) fn history_user_name(session_context: *mut c_void) -> String {
        if session_context.is_null() {
            return String::new();
        }
        // SAFETY: 上下文由 `login_callback` 创建，生命周期由 open62541 会话持有。
        let identity = unsafe { &*(session_context.cast::<SessionIdentity>()) };
        identity.username.clone()
    }

    /// 方法节点创建后登记可调用角色。
    pub fn register_method(&self, node_id: ua::NodeId, method: &MethodConfig) {
        let policy = MethodPolicy {
            id: method.id.clone(),
            roles: HashSet::from([method.role.clone()]),
        };

        if let Ok(mut policies) = self.method_policies.write() {
            policies.insert(node_id, policy);
        }
    }

    /// 方法节点删除或替换时移除可调用角色登记。
    pub fn unregister_method(&self, node_id: &ua::NodeId) {
        if let Ok(mut policies) = self.method_policies.write() {
            policies.remove(node_id);
        }
    }

    /// 运行中新增方法前校验其角色已配置（admin 始终允许）。
    pub(crate) fn method_role_allowed(&self, role: &str) -> bool {
        role == ADMIN_ROLE || self.users.iter().any(|user| user.role == role)
    }

    pub(crate) fn access_control(&self) -> RoleBasedAccessControl {
        RoleBasedAccessControl {
            users: self.users.clone(),
            policies: Arc::clone(&self.policies),
            method_policies: Arc::clone(&self.method_policies),
        }
    }
}

/// 覆盖默认插件：登录回调记录角色，读取访问级别时按角色裁剪读写位。
pub(crate) struct RoleBasedAccessControl {
    users: Vec<UserAccount>,
    policies: Policies,
    method_policies: MethodPolicies,
}

pub(crate) struct LoginState {
    users: Vec<UserAccount>,
    policies: Policies,
    method_policies: MethodPolicies,
}

struct SessionIdentity {
    username: String,
    role: String,
    policies: Policies,
    method_policies: MethodPolicies,
}

/// open62541 的写服务先同步调用 `getUserAccessLevel`，随后调用 `DataSource::write`，
/// 两次回调在同一线程。把会话信息放在线程局部变量里，供写入审计读取。
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct AccessContext {
    pub username: String,
    pub role: String,
    pub session_id: String,
    pub node_id: ua::NodeId,
}

thread_local! {
    static ACCESS_CONTEXT: RefCell<Option<AccessContext>> = const { RefCell::new(None) };
}

pub(crate) fn unix_millis() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_millis())
        .unwrap_or_default()
}

fn session_audit_line(
    event: &str,
    user: &str,
    role: &str,
    session: Option<&str>,
    reason: Option<&str>,
) -> String {
    let mut line = format!(
        "[SessionAudit] event={event} user={user} role={role} ts={}",
        unix_millis()
    );
    if let Some(session) = session {
        line.push_str(&format!(" session={session}"));
    }
    if let Some(reason) = reason {
        line.push_str(&format!(" reason={reason}"));
    }

    line
}

fn save_access_context(context: AccessContext) {
    ACCESS_CONTEXT.with(|cell| *cell.borrow_mut() = Some(context));
}

/// 取出与当前点位匹配的访问上下文；不匹配时保留，避免误消费其他节点的上下文。
pub(crate) fn take_access_context(node_id: &ua::NodeId) -> Option<AccessContext> {
    ACCESS_CONTEXT.with(|cell| {
        let mut context = cell.borrow_mut();

        if context
            .as_ref()
            .is_some_and(|context| context.node_id == *node_id)
        {
            context.take()
        } else {
            None
        }
    })
}

/// Method 执行审计所需的会话信息。
///
/// open62541-rs 的 `MethodCallbackContext` 不暴露 session/role，因此在
/// `getUserExecutableOnObject`（Call 前的同步权限检查）里暂存，方法回调紧接
/// 着在同一线程执行时取走。
#[derive(Clone, Debug)]
pub(crate) struct MethodAccessContext {
    pub username: String,
    pub role: String,
    pub session_id: String,
    pub method_node_id: ua::NodeId,
}

thread_local! {
    static METHOD_ACCESS_CONTEXT: RefCell<Option<MethodAccessContext>> = const { RefCell::new(None) };
}

fn save_method_access_context(context: MethodAccessContext) {
    METHOD_ACCESS_CONTEXT.with(|cell| *cell.borrow_mut() = Some(context));
}

/// 取出与当前方法匹配的会话上下文；不匹配时保留，避免串到别的方法。
pub(crate) fn take_method_access_context(
    method_node_id: &ua::NodeId,
) -> Option<MethodAccessContext> {
    METHOD_ACCESS_CONTEXT.with(|cell| {
        let mut context = cell.borrow_mut();

        if context
            .as_ref()
            .is_some_and(|context| context.method_node_id == *method_node_id)
        {
            context.take()
        } else {
            None
        }
    })
}

pub(crate) fn method_audit_line(
    user: &str,
    role: &str,
    session: &str,
    method: &str,
    args: &str,
    result: &str,
    error: &str,
) -> String {
    format!(
        "[MethodAudit] ts={} user={user} role={role} session={session} method={method} args={args} result={result} error={error}",
        unix_millis()
    )
}

// SAFETY: `apply` 先调用默认插件替换旧配置，再覆盖两个回调；
// 登录状态由返回的 Sentinel 保活，直到 Server 销毁。
unsafe impl AccessControl for RoleBasedAccessControl {
    type Sentinel = Box<LoginState>;

    unsafe fn apply(self, config: &mut UA_ServerConfig) -> open62541::Result<Self::Sentinel> {
        let state = Box::new(LoginState {
            users: self.users,
            policies: self.policies,
            method_policies: self.method_policies,
        });
        let login_context = state.as_ref() as *const LoginState as *mut c_void;

        let username = ua::String::null();
        let password = ua::ByteString::null();
        let login = UA_UsernamePasswordLogin {
            username: unsafe { <ua::String as open62541::DataType>::to_raw_copy(&username) },
            password: unsafe { <ua::ByteString as open62541::DataType>::to_raw_copy(&password) },
        };

        let status = unsafe {
            // 保留 Anonymous 用户令牌策略：标准客户端连接前会用匿名 Endpoint 匹配
            // 做 GetEndpoints 发现。匿名会话可以建立，但下面的节点回调一律拒绝，
            // 实际读写仍必须登录（P0-4 已把匿名访问级别压到 0）。
            UA_AccessControl_defaultWithLoginCallback(
                config,
                true,
                ptr::null(),
                1,
                &login,
                Some(login_callback),
                login_context,
            )
        };
        if status != UA_STATUSCODE_GOOD {
            return Err(Error::Internal("创建节点级访问控制失败"));
        }
        if !crate::server::browse_acl::ensure_browse_filter_patch() {
            return Err(Error::Internal("安装 Browse 引用过滤服务钩子失败"));
        }

        // 默认插件的读写权限全开放（0xFF），这里替换为按角色裁剪的实现。
        config.accessControl.getUserAccessLevel = Some(get_user_access_level);
        config.accessControl.closeSession = Some(close_session);
        // 无读权限的点位也不允许直接 Browse / 读取 BrowseName 等属性。
        config.accessControl.allowBrowseNode = Some(allow_browse_node);
        // Method 节点按 role 控制可执行性；服务端在 Call 前同步调用此回调。
        config.accessControl.getUserExecutableOnObject = Some(get_user_executable_on_object);
        // TransferSubscriptions：不装此回调时 open62541 一律回 BadUserAccessDenied。
        config.accessControl.allowTransferSubscription = Some(allow_transfer_subscription);

        Ok(state)
    }
}

/// 服务端构建前的组合配置：可选的角色授权 + 可选的客户端证书信任列表。
///
/// open62541-rs 的 `ServerBuilder` 没有暴露 PKI 设置入口，但公开的
/// `AccessControl::apply()` 能拿到 `&mut UA_ServerConfig`，因此在同一扩展点里完成
/// secureChannelPKI / sessionPKI 的信任列表安装。
pub(crate) struct ServerAccessControl {
    authorization: Option<RoleBasedAccessControl>,
    trust_list: Option<ua::TrustListDataType>,
    /// 校验失败时把对端证书写进 rejected 目录；未配置时保持原行为。
    rejected: Option<Arc<RejectedStore>>,
    /// 安全模式下限制 None 通道只能执行发现服务。
    none_discovery_only: bool,
}

impl ServerAccessControl {
    pub(crate) fn new(
        authorization: Option<RoleBasedAccessControl>,
        trust_list: Option<ua::TrustListDataType>,
        rejected: Option<Arc<RejectedStore>>,
        none_discovery_only: bool,
    ) -> Self {
        Self {
            authorization,
            trust_list,
            rejected,
            none_discovery_only,
        }
    }
}

// SAFETY: 有用户时由 RoleBasedAccessControl 完整替换访问控制并返回其 Sentinel；
// 无用户时沿用默认插件（此前没有 apply 过的 Sentinel 需要清理）。信任列表在 build 前安装。
unsafe impl AccessControl for ServerAccessControl {
    type Sentinel = Option<Box<LoginState>>;

    unsafe fn apply(self, config: &mut UA_ServerConfig) -> open62541::Result<Self::Sentinel> {
        if self.none_discovery_only {
            unsafe { restrict_none_channel_to_discovery(config) };
        }

        let sentinel = match self.authorization {
            Some(access_control) => Some(unsafe { access_control.apply(config)? }),
            None => None,
        };

        if let Some(trust_list) = &self.trust_list {
            unsafe { install_trust_list(config, trust_list)? };

            // 信任列表安装完再包一层校验：失败时把对端证书落到 rejected 目录。
            if let Some(rejected) = &self.rejected {
                unsafe {
                    wrap_certificate_group(
                        &raw mut config.secureChannelPKI,
                        Arc::clone(rejected),
                        "secure-channel",
                    );
                    wrap_certificate_group(
                        &raw mut config.sessionPKI,
                        Arc::clone(rejected),
                        "user-token",
                    );
                }
                comm_core::log_out!(
                    "[CertRejected] 已启用不受信证书落盘 dir={} max={}",
                    rejected.dir().display(),
                    rejected.max_files()
                );
            }
        }

        Ok(sentinel)
    }
}

/// 限制 None SecureChannel 只能执行发现服务（GetEndpoints / FindServers）。
///
/// 不能直接删除 None 端点：open62541 客户端在 GetEndpoints 前后都会按自身
/// 安全策略匹配端点，删掉 None 端点后匿名发现客户端会收到 BadIdentityTokenRejected；
/// UaExpert 等标准工具也依赖 None 端点做发现。这里保留端点，但除发现服务外的
/// 请求在服务层直接返回 BadSecurityPolicyRejected，会话无法建立。
unsafe fn restrict_none_channel_to_discovery(config: &mut UA_ServerConfig) {
    config.securityPolicyNoneDiscoveryOnly = true;
}

/// 用 mbedtls memory store 安装服务端信任列表（信任证书 + CRL）。
unsafe fn install_trust_list(
    config: &mut UA_ServerConfig,
    trust_list: &ua::TrustListDataType,
) -> open62541::Result<()> {
    let mut application_group = ua::NodeId::numeric(
        0,
        UA_NS0ID_SERVERCONFIGURATION_CERTIFICATEGROUPS_DEFAULTAPPLICATIONGROUP,
    );
    let mut user_token_group = ua::NodeId::numeric(
        0,
        UA_NS0ID_SERVERCONFIGURATION_CERTIFICATEGROUPS_DEFAULTUSERTOKENGROUP,
    );
    let trust_list = unsafe { trust_list.as_ptr() };
    let logging = config.logging.cast_const();

    let status = unsafe {
        UA_CertificateGroup_Memorystore(
            &raw mut config.secureChannelPKI,
            application_group.as_mut_ptr(),
            trust_list,
            logging,
            ptr::null(),
        )
    };
    if status != UA_STATUSCODE_GOOD {
        return Err(Error::Internal(
            "安装服务端信任列表失败（secureChannelPKI）",
        ));
    }

    let status = unsafe {
        UA_CertificateGroup_Memorystore(
            &raw mut config.sessionPKI,
            user_token_group.as_mut_ptr(),
            trust_list,
            logging,
            ptr::null(),
        )
    };
    if status != UA_STATUSCODE_GOOD {
        return Err(Error::Internal("安装服务端信任列表失败（sessionPKI）"));
    }

    Ok(())
}

unsafe extern "C" fn login_callback(
    user_name: *const UA_String,
    password: *const UA_ByteString,
    _username_password_login_size: usize,
    _username_password_login: *const UA_UsernamePasswordLogin,
    session_context: *mut *mut c_void,
    login_context: *mut c_void,
) -> u32 {
    if login_context.is_null() || session_context.is_null() {
        return UA_STATUSCODE_BADINTERNALERROR;
    }

    let (Some(user_name), Some(password)) =
        (unsafe { user_name.as_ref() }, unsafe { password.as_ref() })
    else {
        return UA_STATUSCODE_BADINTERNALERROR;
    };
    let user_name = ua::String::raw_ref(user_name);
    let password = ua::ByteString::raw_ref(password);

    let Some(user_name) = user_name.as_str() else {
        comm_core::log_out!(
            "{}",
            session_audit_line(
                "login-rejected",
                "<invalid>",
                "-",
                None,
                Some("invalid-token")
            )
        );
        return UA_STATUSCODE_BADUSERACCESSDENIED;
    };
    let Some(password) = password.as_bytes() else {
        comm_core::log_out!(
            "{}",
            session_audit_line(
                "login-rejected",
                user_name,
                "-",
                None,
                Some("invalid-token")
            )
        );
        return UA_STATUSCODE_BADUSERACCESSDENIED;
    };

    let state = unsafe { &*(login_context.cast::<LoginState>()) };
    let Some(user) = state.users.iter().find(|user| user.username == user_name) else {
        comm_core::log_out!(
            "{}",
            session_audit_line("login-rejected", user_name, "-", None, Some("unknown-user"))
        );
        return UA_STATUSCODE_BADUSERACCESSDENIED;
    };
    if !constant_time_eq(password, user.password.as_bytes()) {
        comm_core::log_out!(
            "{}",
            session_audit_line(
                "login-rejected",
                user_name,
                user.role.as_str(),
                None,
                Some("bad-password")
            )
        );
        return UA_STATUSCODE_BADUSERACCESSDENIED;
    }

    comm_core::log_out!(
        "{}",
        session_audit_line("login", user_name, user.role.as_str(), None, None)
    );
    let identity = Box::new(SessionIdentity {
        username: user.username.clone(),
        role: user.role.clone(),
        policies: Arc::clone(&state.policies),
        method_policies: Arc::clone(&state.method_policies),
    });
    unsafe {
        *session_context = Box::into_raw(identity).cast();
    }

    UA_STATUSCODE_GOOD
}

unsafe extern "C" fn close_session(
    _server: *mut UA_Server,
    _access_control: *mut UA_AccessControl,
    session_id: *const UA_NodeId,
    session_context: *mut c_void,
) {
    if !session_context.is_null() {
        let identity = unsafe { &*(session_context.cast::<SessionIdentity>()) };
        let session_id = if session_id.is_null() {
            None
        } else {
            Some(format!("{:?}", unsafe {
                ua::NodeId::raw_ref(&*session_id)
            }))
        };
        comm_core::log_out!(
            "{}",
            session_audit_line(
                "logout",
                &identity.username,
                &identity.role,
                session_id.as_deref(),
                None
            )
        );
        drop(unsafe { Box::from_raw(session_context.cast::<SessionIdentity>()) });
    }
}

unsafe extern "C" fn get_user_access_level(
    _server: *mut UA_Server,
    _access_control: *mut UA_AccessControl,
    session_id: *const UA_NodeId,
    session_context: *mut c_void,
    node_id: *const UA_NodeId,
    _node_context: *mut c_void,
) -> UA_Byte {
    if session_context.is_null() || node_id.is_null() {
        // 匿名会话（或非法调用）不授予任何点位权限。open62541 默认访问控制
        // 允许匿名，这里必须显式关死，避免配置遗漏时变成全权限。
        return 0;
    }

    let identity = unsafe { &*(session_context.cast::<SessionIdentity>()) };
    let node_id = unsafe { ua::NodeId::raw_ref(&*node_id) };
    let session_id = if session_id.is_null() {
        "-".into()
    } else {
        format!("{:?}", unsafe { ua::NodeId::raw_ref(&*session_id) })
    };
    save_access_context(AccessContext {
        username: identity.username.clone(),
        role: identity.role.clone(),
        session_id,
        node_id: node_id.clone(),
    });

    let Ok(policies) = identity.policies.read() else {
        return 0;
    };
    let Some(policy) = policies.get(node_id) else {
        // 非点位节点（NamespaceArray、对象节点等）保持默认权限。
        return FULL_ACCESS;
    };

    // admin 不受点位角色规则限制，但仍受点位访问能力约束（只读点位不可写）。
    let user_access = if identity.role == ADMIN_ROLE {
        UserAccessLevel::from_access_and_roles(policy.access, true, true)
    } else {
        policy.user_access(&identity.role)
    };
    user_access.bits()
}

/// 是否允许把订阅从旧会话转移到新会话（`TransferSubscriptions`）。
///
/// 规范要求新旧会话属于同一用户，否则一个用户能接管别人的订阅、读到无权限的数据。
/// 因此这里只比较登录用户名，admin 也不例外；任一侧是匿名会话即拒绝。
/// 旧会话已被清理时同样拒绝——此时订阅本身也已随会话删除，转移无从谈起。
unsafe extern "C" fn allow_transfer_subscription(
    _server: *mut UA_Server,
    _access_control: *mut UA_AccessControl,
    _old_session_id: *const UA_NodeId,
    old_session_context: *mut c_void,
    _new_session_id: *const UA_NodeId,
    new_session_context: *mut c_void,
) -> UA_Boolean {
    if old_session_context.is_null() || new_session_context.is_null() {
        return false;
    }
    let old_identity = unsafe { &*(old_session_context.cast::<SessionIdentity>()) };
    let new_identity = unsafe { &*(new_session_context.cast::<SessionIdentity>()) };
    old_identity.username == new_identity.username
}

/// 无读权限的点位不允许直接 Browse 或读取属性（Value 仍走 getUserAccessLevel）。
///
/// 父对象引用列表由服务层 Browse/BrowseNext 过滤钩子在响应返回前按本回调逐条裁剪，
/// 因此受限节点的 NodeId/BrowseName 不会随父对象枚举或续页泄露。
unsafe extern "C" fn allow_browse_node(
    _server: *mut UA_Server,
    _access_control: *mut UA_AccessControl,
    _session_id: *const UA_NodeId,
    session_context: *mut c_void,
    node_id: *const UA_NodeId,
    _node_context: *mut c_void,
) -> UA_Boolean {
    if session_context.is_null() || node_id.is_null() {
        // 匿名会话仅用于端点发现，不允许浏览地址空间。
        return false;
    }

    let identity = unsafe { &*(session_context.cast::<SessionIdentity>()) };
    if identity.role == ADMIN_ROLE {
        return true;
    }

    let node_id = unsafe { ua::NodeId::raw_ref(&*node_id) };
    let Ok(policies) = identity.policies.read() else {
        return false;
    };
    match policies.get(node_id) {
        Some(policy) => policy.read_allowed(&identity.role),
        // 非点位节点保持默认权限。
        None => true,
    }
}

/// 方法可执行性检查：按方法节点登记的角色放行，并暂存审计上下文。
///
/// 这是 OPC UA 规范里的 `UserExecutable` 检查，open62541 在真正进入
/// `MethodCallback` 前同步调用；拒绝时返回 `BadUserAccessDenied`。
unsafe extern "C" fn get_user_executable_on_object(
    _server: *mut UA_Server,
    _access_control: *mut UA_AccessControl,
    session_id: *const UA_NodeId,
    session_context: *mut c_void,
    method_id: *const UA_NodeId,
    _method_context: *mut c_void,
    _object_id: *const UA_NodeId,
    _object_context: *mut c_void,
) -> UA_Boolean {
    if method_id.is_null() {
        return false;
    }
    let method_node_id = unsafe { ua::NodeId::raw_ref(&*method_id) };

    if session_context.is_null() {
        comm_core::log_out!(
            "{}",
            method_audit_line(
                "<anonymous>",
                "-",
                "-",
                &format!("{method_node_id:?}"),
                "-",
                "rejected",
                "BadUserAccessDenied",
            )
        );
        return false;
    }

    let identity = unsafe { &*(session_context.cast::<SessionIdentity>()) };
    let session = if session_id.is_null() {
        "-".into()
    } else {
        format!("{:?}", unsafe { ua::NodeId::raw_ref(&*session_id) })
    };

    let Ok(policies) = identity.method_policies.read() else {
        return false;
    };
    let Some(policy) = policies.get(method_node_id) else {
        // 未登记的方法节点保持 open62541 默认：可执行。
        return true;
    };

    let allowed = identity.role == ADMIN_ROLE || policy.roles.contains(&identity.role);
    if !allowed {
        comm_core::log_out!(
            "{}",
            method_audit_line(
                &identity.username,
                &identity.role,
                &session,
                &policy.id,
                "-",
                "rejected",
                "BadUserAccessDenied",
            )
        );
        return false;
    }

    save_method_access_context(MethodAccessContext {
        username: identity.username.clone(),
        role: identity.role.clone(),
        session_id: session,
        method_node_id: method_node_id.clone(),
    });
    true
}

/// 长度相同前提下逐字节比较，避免提前返回泄露密码差异位置。
fn constant_time_eq(left: &[u8], right: &[u8]) -> bool {
    if left.len() != right.len() {
        return false;
    }

    let mut diff = 0u8;
    for (left, right) in left.iter().zip(right) {
        diff |= left ^ right;
    }
    diff == 0
}

#[cfg(test)]
mod tests {
    use super::*;
    use comm_points::{ObjectConfig, PointAccess, PointConfig, PointDataType};

    fn point(id: &str, read_roles: Option<&[&str]>, write_roles: Option<&[&str]>) -> PointConfig {
        PointConfig {
            id: id.into(),
            namespace: None,
            parent: "Process".into(),
            browse_name: id.into(),
            display_name: id.into(),
            description: None,
            point_kind: comm_points::PointKind::Telemetry,
            io_type: None,
            engineering_unit: None,
            engineering_unit_id: None,
            data_type: PointDataType::Double,
            enum_type: None,
            struct_type: None,
            type_definition: None,
            initial_value: Some(toml::Value::Float(0.0)),
            access: PointAccess::ReadWrite,
            read_roles: read_roles.map(|roles| roles.iter().map(|role| role.to_string()).collect()),
            write_roles: write_roles
                .map(|roles| roles.iter().map(|role| role.to_string()).collect()),
            history: true,
            sample_interval_ms: None,
            deadband: None,
            stale_after_ms: None,
            simulation: None,
            engineering_range: None,
            write_limits: None,
            limits: None,
            struct_fields: None,
            modbus: None,
            dtsp: None,
        }
    }

    fn points(points: Vec<PointConfig>) -> PointsConfig {
        PointsConfig {
            objects: vec![ObjectConfig {
                id: "Process".into(),
                namespace: None,
                description: None,
                parent: None,
                type_definition: None,
                browse_name: "Process".into(),
                display_name: "Process".into(),
            }],
            points,
            methods: Vec::new(),
            events: Vec::new(),
            event_types: Vec::new(),
            views: Vec::new(),
            enums: Vec::new(),
            object_types: Vec::new(),
            variable_types: Vec::new(),
            struct_types: Vec::new(),
            history: comm_points::HistoryConfig::default(),
        }
    }

    fn security_with_role(role: &str) -> SecuritySettings {
        SecuritySettings {
            policy: crate::security::SecurityPolicy::Basic256Sha256,
            mode: crate::security::SecurityMode::SignAndEncrypt,
            users: vec![UserAccount {
                username: "operator".into(),
                password: "secret".into(),
                role: role.into(),
            }],
            ..SecuritySettings::default()
        }
    }

    #[test]
    fn rejects_roles_without_users() {
        let config = points(vec![point("Temperature", Some(&["operator"]), None)]);
        let error = Authorization::from_config(&SecuritySettings::default(), &config)
            .err()
            .expect("未配置用户时应拒绝点位角色");
        assert!(error.to_string().contains("security.users"));
    }

    #[test]
    fn rejects_unknown_role() {
        let config = points(vec![point("Temperature", None, Some(&["viewer"]))]);
        let error = Authorization::from_config(&security_with_role("operator"), &config)
            .err()
            .expect("未配置的角色应报错");
        assert!(error.to_string().contains("viewer"));
    }

    #[test]
    fn history_read_uses_point_read_roles() {
        let config = points(vec![point("Temperature", Some(&["operator"]), None)]);
        let authorization = Authorization::from_config(&security_with_role("operator"), &config)
            .expect("构建授权")
            .expect("启用授权");
        let node = ua::NodeId::string(1, "Temperature");
        authorization.register_point(node.clone(), &config.points[0]);

        let identity = |role: &str| {
            Box::into_raw(Box::new(SessionIdentity {
                username: role.into(),
                role: role.into(),
                policies: Arc::clone(&authorization.policies),
                method_policies: Arc::clone(&authorization.method_policies),
            }))
            .cast::<c_void>()
        };

        let operator = identity("operator");
        let viewer = identity("viewer");
        let admin = identity(ADMIN_ROLE);
        assert!(Authorization::history_read_allowed(operator, &node));
        assert!(!Authorization::history_read_allowed(viewer, &node));
        assert!(Authorization::history_read_allowed(admin, &node));
        assert!(!Authorization::history_read_allowed(
            std::ptr::null_mut(),
            &node
        ));

        for context in [operator, viewer, admin] {
            drop(unsafe { Box::from_raw(context.cast::<SessionIdentity>()) });
        }
    }

    #[test]
    fn unregister_point_removes_runtime_acl() {
        let config = points(vec![point("Temperature", Some(&["operator"]), None)]);
        let authorization = Authorization::from_config(&security_with_role("operator"), &config)
            .expect("构建授权")
            .expect("启用授权");
        let node = ua::NodeId::string(1, "Temperature");
        authorization.register_point(node.clone(), &config.points[0]);
        let viewer_context = Box::into_raw(Box::new(SessionIdentity {
            username: "viewer".into(),
            role: "viewer".into(),
            policies: Arc::clone(&authorization.policies),
            method_policies: Arc::clone(&authorization.method_policies),
        }))
        .cast::<c_void>();
        assert!(!Authorization::history_read_allowed(viewer_context, &node));

        // 运行时删除点位：注销规则后该节点回到默认权限（无不限角色限制）。
        authorization.unregister_point(&node);
        assert!(Authorization::history_read_allowed(viewer_context, &node));
        drop(unsafe { Box::from_raw(viewer_context.cast::<SessionIdentity>()) });
    }

    #[test]
    fn policy_allows_roles_and_admin() {
        let policy = NodePolicy {
            access: AccessLevel::READ_WRITE,
            read_roles: Some(["operator".to_string()].into_iter().collect()),
            write_roles: Some(["writer".to_string()].into_iter().collect()),
        };

        assert!(policy.read_allowed("operator"));
        assert!(!policy.read_allowed("viewer"));
        assert!(policy.write_allowed("writer"));
        assert!(!policy.write_allowed("operator"));

        // 只读点位即使角色允许写也不具备写能力，UserAccessLevel 不含写位。
        let read_only = NodePolicy {
            access: AccessLevel::READ_ONLY,
            read_roles: None,
            write_roles: None,
        };
        assert!(read_only.read_allowed("operator"));
        assert!(!read_only.write_allowed("operator"));
        assert_eq!(read_only.user_access("operator").bits(), 1);
    }

    #[test]
    fn password_comparison_is_exact() {
        assert!(constant_time_eq(b"secret", b"secret"));
        assert!(!constant_time_eq(b"secret", b"wrong"));
        assert!(!constant_time_eq(b"secret", b"secret-longer"));
    }

    #[test]
    fn session_audit_line_includes_event_user_and_optional_fields() {
        let login = session_audit_line("login", "operator", "operator", None, None);
        assert!(login.starts_with("[SessionAudit] event=login "));
        assert!(login.contains("user=operator"));
        assert!(login.contains("role=operator"));
        assert!(login.contains("ts="));
        assert!(!login.contains("session="));

        let logout = session_audit_line("logout", "operator", "operator", Some("ns=1;i=42"), None);
        assert!(logout.contains("event=logout"));
        assert!(logout.contains("session=ns=1;i=42"));

        let rejected = session_audit_line(
            "login-rejected",
            "operator",
            "-",
            None,
            Some("bad-password"),
        );
        assert!(rejected.contains("event=login-rejected"));
        assert!(rejected.contains("reason=bad-password"));
    }

    #[test]
    fn access_context_only_matches_and_consumes_its_own_node() {
        let node = ua::NodeId::string(1, "Temperature");
        let other = ua::NodeId::string(1, "Pressure");
        save_access_context(AccessContext {
            username: "operator".into(),
            role: "operator".into(),
            session_id: "session-1".into(),
            node_id: node.clone(),
        });

        assert!(take_access_context(&other).is_none());
        assert_eq!(
            take_access_context(&node).map(|context| context.username),
            Some("operator".into())
        );
        assert!(take_access_context(&node).is_none());
    }

    #[test]
    fn anonymous_session_gets_no_access_level() {
        let node = ua::NodeId::string(1, "Temperature");
        // SAFETY: `as_ptr` 只借用 node，返回其内部 UA_NodeId 指针。
        let node_ptr = unsafe { ua::NodeId::as_ptr(&node) };

        // SAFETY: 只读传入 node 指针；session_context 为 null 时回调不解引用它。
        let level = unsafe {
            get_user_access_level(
                ptr::null_mut(),
                ptr::null_mut(),
                ptr::null(),
                ptr::null_mut(),
                node_ptr,
                ptr::null_mut(),
            )
        };

        assert_eq!(level, 0, "匿名会话不应获得任何点位权限");
    }
}
