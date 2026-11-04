//! 基于角色的节点级读写授权。
//!
//! open62541 自带的访问控制插件只提供“登录后拥有全部权限”。这里在默认插件
//! 之上覆盖 `getUserAccessLevel` / `closeSession` 回调：
//! 登录时把用户角色写入会话上下文，读取点位权限时按角色裁剪读/写位。
//!
//! 限制：浏览仍对所有已登录用户开放，未登记角色规则的点位保持默认权限。

use std::{
    collections::{HashMap, HashSet},
    ffi::c_void,
    ptr,
    sync::{Arc, RwLock},
};

use anyhow::{Result, ensure};
use comm_config::{PointConfig, PointsConfig};
use open62541::{AccessControl, DataType as _, Error, ua};
use open62541_sys::{
    UA_AccessControl, UA_AccessControl_defaultWithLoginCallback, UA_Byte, UA_ByteString, UA_NodeId,
    UA_STATUSCODE_BADINTERNALERROR, UA_STATUSCODE_BADUSERACCESSDENIED, UA_STATUSCODE_GOOD,
    UA_Server, UA_ServerConfig, UA_String, UA_UsernamePasswordLogin,
};

use crate::security::{ADMIN_ROLE, SecuritySettings, UserAccount};

const READ_BIT: u8 = 0x01;
const WRITE_BIT: u8 = 0x02;
const FULL_ACCESS: u8 = 0xFF;

type Policies = Arc<RwLock<HashMap<ua::NodeId, NodePolicy>>>;

struct NodePolicy {
    /// `None` 表示所有已登录用户可读。
    read_roles: Option<HashSet<String>>,
    /// `None` 表示所有已登录用户可写。
    write_roles: Option<HashSet<String>>,
}

impl NodePolicy {
    fn read_allowed(&self, role: &str) -> bool {
        self.read_roles
            .as_ref()
            .is_none_or(|roles| roles.contains(role))
    }

    fn write_allowed(&self, role: &str) -> bool {
        self.write_roles
            .as_ref()
            .is_none_or(|roles| roles.contains(role))
    }
}

pub struct Authorization {
    users: Vec<UserAccount>,
    policies: Policies,
}

impl Authorization {
    /// 构建授权；未配置 `security.users` 时返回 `None`（不启用节点级授权）。
    pub fn from_config(security: &SecuritySettings, points: &PointsConfig) -> Result<Option<Self>> {
        if security.users.is_empty() {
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

        Ok(Some(Self {
            users: security.users.clone(),
            policies: Arc::new(RwLock::new(HashMap::new())),
        }))
    }

    /// 节点创建后登记点位角色规则；未配置角色的点位不登记，保持默认权限。
    pub fn register_point(&self, node_id: ua::NodeId, point: &PointConfig) {
        if point.read_roles.is_none() && point.write_roles.is_none() {
            return;
        }

        let policy = NodePolicy {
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

    pub fn access_control(&self) -> impl AccessControl {
        RoleBasedAccessControl {
            users: self.users.clone(),
            policies: Arc::clone(&self.policies),
        }
    }
}

/// 覆盖默认插件：登录回调记录角色，读取访问级别时按角色裁剪读写位。
struct RoleBasedAccessControl {
    users: Vec<UserAccount>,
    policies: Policies,
}

struct LoginState {
    users: Vec<UserAccount>,
    policies: Policies,
}

struct SessionIdentity {
    role: String,
    policies: Policies,
}

// SAFETY: `apply` 先调用默认插件替换旧配置，再覆盖两个回调；
// 登录状态由返回的 Sentinel 保活，直到 Server 销毁。
unsafe impl AccessControl for RoleBasedAccessControl {
    type Sentinel = Box<LoginState>;

    unsafe fn apply(self, config: &mut UA_ServerConfig) -> open62541::Result<Self::Sentinel> {
        let state = Box::new(LoginState {
            users: self.users,
            policies: self.policies,
        });
        let login_context = state.as_ref() as *const LoginState as *mut c_void;

        let username = ua::String::null();
        let password = ua::ByteString::null();
        let login = UA_UsernamePasswordLogin {
            username: unsafe { <ua::String as open62541::DataType>::to_raw_copy(&username) },
            password: unsafe { <ua::ByteString as open62541::DataType>::to_raw_copy(&password) },
        };

        let status = unsafe {
            UA_AccessControl_defaultWithLoginCallback(
                config,
                false,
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

        // 默认插件的读写权限全开放（0xFF），这里替换为按角色裁剪的实现。
        config.accessControl.getUserAccessLevel = Some(get_user_access_level);
        config.accessControl.closeSession = Some(close_session);

        Ok(state)
    }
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
        return UA_STATUSCODE_BADUSERACCESSDENIED;
    };
    let Some(password) = password.as_bytes() else {
        return UA_STATUSCODE_BADUSERACCESSDENIED;
    };

    let state = unsafe { &*(login_context.cast::<LoginState>()) };
    let Some(user) = state.users.iter().find(|user| user.username == user_name) else {
        return UA_STATUSCODE_BADUSERACCESSDENIED;
    };
    if !constant_time_eq(password, user.password.as_bytes()) {
        return UA_STATUSCODE_BADUSERACCESSDENIED;
    }

    let identity = Box::new(SessionIdentity {
        role: user.role.clone(),
        policies: Arc::clone(&state.policies),
    });
    unsafe {
        *session_context = Box::into_raw(identity).cast();
    }

    UA_STATUSCODE_GOOD
}

unsafe extern "C" fn close_session(
    _server: *mut UA_Server,
    _access_control: *mut UA_AccessControl,
    _session_id: *const UA_NodeId,
    session_context: *mut c_void,
) {
    if !session_context.is_null() {
        drop(unsafe { Box::from_raw(session_context.cast::<SessionIdentity>()) });
    }
}

unsafe extern "C" fn get_user_access_level(
    _server: *mut UA_Server,
    _access_control: *mut UA_AccessControl,
    _session_id: *const UA_NodeId,
    session_context: *mut c_void,
    node_id: *const UA_NodeId,
    _node_context: *mut c_void,
) -> UA_Byte {
    if session_context.is_null() || node_id.is_null() {
        return FULL_ACCESS;
    }

    let identity = unsafe { &*(session_context.cast::<SessionIdentity>()) };
    // admin 不受点位角色规则限制。
    if identity.role == ADMIN_ROLE {
        return FULL_ACCESS;
    }

    let node_id = unsafe { ua::NodeId::raw_ref(&*node_id) };
    let Ok(policies) = identity.policies.read() else {
        return 0;
    };
    let Some(policy) = policies.get(node_id) else {
        // 非点位节点（NamespaceArray、对象节点等）保持默认权限。
        return FULL_ACCESS;
    };

    let mut level = 0;
    if policy.read_allowed(&identity.role) {
        level |= READ_BIT;
    }
    if policy.write_allowed(&identity.role) {
        level |= WRITE_BIT;
    }
    level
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
    use comm_config::{ObjectConfig, PointAccess, PointConfig, PointDataType};

    fn point(id: &str, read_roles: Option<&[&str]>, write_roles: Option<&[&str]>) -> PointConfig {
        PointConfig {
            id: id.into(),
            parent: "Process".into(),
            browse_name: id.into(),
            display_name: id.into(),
            data_type: PointDataType::Double,
            initial_value: toml::Value::Float(0.0),
            access: PointAccess::ReadWrite,
            read_roles: read_roles.map(|roles| roles.iter().map(|role| role.to_string()).collect()),
            write_roles: write_roles
                .map(|roles| roles.iter().map(|role| role.to_string()).collect()),
            simulation: None,
        }
    }

    fn points(points: Vec<PointConfig>) -> PointsConfig {
        PointsConfig {
            objects: vec![ObjectConfig {
                id: "Process".into(),
                parent: None,
                browse_name: "Process".into(),
                display_name: "Process".into(),
            }],
            points,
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
    fn policy_allows_roles_and_admin() {
        let policy = NodePolicy {
            read_roles: Some(["operator".to_string()].into_iter().collect()),
            write_roles: Some(["writer".to_string()].into_iter().collect()),
        };

        assert!(policy.read_allowed("operator"));
        assert!(!policy.read_allowed("viewer"));
        assert!(policy.write_allowed("writer"));
        assert!(!policy.write_allowed("operator"));
    }

    #[test]
    fn password_comparison_is_exact() {
        assert!(constant_time_eq(b"secret", b"secret"));
        assert!(!constant_time_eq(b"secret", b"wrong"));
        assert!(!constant_time_eq(b"secret", b"secret-longer"));
    }
}
