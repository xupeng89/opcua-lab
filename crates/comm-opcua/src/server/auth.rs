//! 基于角色的服务端认证与节点级权限（映射为 async-opcua `AuthManager`）。

use async_trait::async_trait;
use comm_points::{AccessLevel as PointAccess, PointConfig, UserAccessLevel};
use opcua::server::{
    ServerEndpoint,
    address_space::AccessLevel,
    authenticator::{
        AuthManager, Password, UserToken, user_pass_security_policy_id,
        user_pass_security_policy_uri,
    },
};
use opcua::types::{
    Error as UaError, NodeId, StatusCode, UAString, UserTokenPolicy, UserTokenType,
};
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, RwLock};

use crate::security::{ADMIN_ROLE, SecuritySettings, UserAccount};

const ANONYMOUS_TOKEN_ID: &str = "ANONYMOUS";

#[derive(Debug, Clone)]
struct NodePolicy {
    access: PointAccess,
    read_roles: Option<HashSet<String>>,
    write_roles: Option<HashSet<String>>,
    history: bool,
}

impl NodePolicy {
    fn allows_read(&self, role: &str) -> bool {
        role == ADMIN_ROLE
            || self
                .read_roles
                .as_ref()
                .is_none_or(|roles| roles.contains(role))
    }

    fn allows_write(&self, role: &str) -> bool {
        role == ADMIN_ROLE
            || self
                .write_roles
                .as_ref()
                .is_none_or(|roles| roles.contains(role))
    }

    fn user_access(&self, role: &str) -> AccessLevel {
        let read = self.allows_read(role);
        let base =
            UserAccessLevel::from_access_and_roles(self.access, read, self.allows_write(role));
        let mut bits = base.bits();
        // 历史读取跟随读权限：点位启用历史且角色允许读时保留 HISTORY_READ 位。
        if self.history && self.access.can_read() && read {
            bits |= crate::server::history::HISTORY_READ_BIT;
        }
        // 历史写入跟随写权限（与旧实现一致复用 write_roles）。
        if self.history && self.allows_write(role) {
            bits |= crate::server::history::HISTORY_WRITE_BIT;
        }
        AccessLevel::from_bits_truncate(bits)
    }
}

/// 服务端认证器：用户名/密码、角色与点位级读写权限。
pub struct LabAuthManager {
    users: HashMap<String, UserAccount>,
    /// 是否启用基于角色的节点级授权（配置了 security.users）。
    role_auth_enabled: bool,
    policies: Arc<RwLock<HashMap<NodeId, NodePolicy>>>,
    /// 方法节点要求调用的角色（admin 始终可执行）。
    method_roles: Arc<RwLock<HashMap<NodeId, String>>>,
}

impl LabAuthManager {
    pub fn from_security(security: &SecuritySettings) -> Self {
        let users = security
            .users
            .iter()
            .map(|user| (user.username.clone(), user.clone()))
            .collect::<HashMap<_, _>>();
        Self {
            role_auth_enabled: !users.is_empty(),
            users,
            policies: Arc::new(RwLock::new(HashMap::new())),
            method_roles: Arc::new(RwLock::new(HashMap::new())),
        }
    }

    pub fn register_method(&self, node_id: NodeId, role: &str) {
        if let Ok(mut roles) = self.method_roles.write() {
            roles.insert(node_id, role.to_owned());
        }
    }

    pub fn has_users(&self) -> bool {
        !self.users.is_empty()
    }

    pub fn register_point(&self, node_id: NodeId, point: &PointConfig, history: bool) {
        let policy = NodePolicy {
            access: point.access_level(),
            history,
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

    /// 历史配置热更新时更新已注册点位的 History 权限标志。
    pub fn set_point_history(&self, node_id: &NodeId, history: bool) {
        if let Ok(mut policies) = self.policies.write()
            && let Some(policy) = policies.get_mut(node_id)
        {
            policy.history = history;
        }
    }

    fn role_for(&self, token: &UserToken) -> Option<&str> {
        self.users.get(&token.0).map(|user| user.role.as_str())
    }
}

#[async_trait]
impl AuthManager for LabAuthManager {
    async fn authenticate_anonymous_token(&self, endpoint: &ServerEndpoint) -> Result<(), UaError> {
        if endpoint
            .user_token_ids
            .iter()
            .any(|id| id == ANONYMOUS_TOKEN_ID || id == "anonymous")
        {
            Ok(())
        } else {
            Err(UaError::new(
                StatusCode::BadIdentityTokenRejected,
                "Endpoint does not allow anonymous authentication",
            ))
        }
    }

    async fn authenticate_username_identity_token(
        &self,
        endpoint: &ServerEndpoint,
        username: &str,
        password: &Password,
    ) -> Result<UserToken, UaError> {
        if !endpoint.user_token_ids.contains(username) {
            return Err(UaError::new(
                StatusCode::BadIdentityTokenRejected,
                "User not enabled for endpoint",
            ));
        }
        let Some(account) = self.users.get(username) else {
            return Err(UaError::new(
                StatusCode::BadIdentityTokenRejected,
                "Authentication failed",
            ));
        };
        if password.get() != account.password {
            return Err(UaError::new(
                StatusCode::BadIdentityTokenRejected,
                "Authentication failed",
            ));
        }
        Ok(UserToken(username.to_owned()))
    }

    fn effective_user_access_level(
        &self,
        token: &UserToken,
        user_access_level: AccessLevel,
        node_id: &NodeId,
    ) -> AccessLevel {
        if !self.role_auth_enabled {
            return user_access_level;
        }
        if token.is_anonymous() {
            return AccessLevel::empty();
        }
        let Some(role) = self.role_for(token) else {
            return AccessLevel::empty();
        };
        if role == ADMIN_ROLE {
            return user_access_level;
        }
        let Ok(policies) = self.policies.read() else {
            return AccessLevel::empty();
        };
        match policies.get(node_id) {
            Some(policy) => policy.user_access(role),
            None => user_access_level,
        }
    }

    fn is_user_executable(&self, token: &UserToken, method_id: &NodeId) -> bool {
        if !self.role_auth_enabled {
            return true;
        }
        if token.is_anonymous() {
            return false;
        }
        let Some(role) = self.role_for(token) else {
            return false;
        };
        if role == ADMIN_ROLE {
            return true;
        }
        let Ok(roles) = self.method_roles.read() else {
            return false;
        };
        match roles.get(method_id) {
            Some(required) => required == role,
            None => true,
        }
    }

    fn user_token_policies(&self, endpoint: &ServerEndpoint) -> Vec<UserTokenPolicy> {
        let mut policies = Vec::new();
        if endpoint
            .user_token_ids
            .iter()
            .any(|id| id == ANONYMOUS_TOKEN_ID || id == "anonymous")
        {
            policies.push(UserTokenPolicy {
                policy_id: UAString::from("anonymous"),
                token_type: UserTokenType::Anonymous,
                issued_token_type: UAString::null(),
                issuer_endpoint_url: UAString::null(),
                security_policy_uri: UAString::null(),
            });
        }
        if endpoint
            .user_token_ids
            .iter()
            .any(|id| self.users.contains_key(id))
        {
            policies.push(UserTokenPolicy {
                policy_id: user_pass_security_policy_id(endpoint),
                token_type: UserTokenType::UserName,
                issued_token_type: UAString::null(),
                issuer_endpoint_url: UAString::null(),
                security_policy_uri: user_pass_security_policy_uri(endpoint),
            });
        }
        policies
    }
}

impl std::fmt::Debug for LabAuthManager {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LabAuthManager")
            .field("users", &self.users.len())
            .field("role_auth_enabled", &self.role_auth_enabled)
            .finish()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn manager_with_users() -> LabAuthManager {
        let user = |name: &str, role: &str| UserAccount {
            username: name.to_owned(),
            password: "secret".to_owned(),
            role: role.to_owned(),
        };
        LabAuthManager::from_security(&SecuritySettings {
            users: vec![
                user("operator", "operator"),
                user("viewer", "viewer"),
                user("root", ADMIN_ROLE),
            ],
            ..SecuritySettings::default()
        })
    }

    #[test]
    fn method_role_policy_without_role_auth_allows_anonymous() {
        let auth = LabAuthManager::from_security(&SecuritySettings::default());
        let method = NodeId::new(2, "SetValve");
        auth.register_method(method.clone(), "operator");
        assert!(auth.is_user_executable(&UserToken(ANONYMOUS_TOKEN_ID.into()), &method));
    }

    #[test]
    fn point_history_access_follows_read_permission() {
        let policy = NodePolicy {
            access: PointAccess::READ_ONLY,
            read_roles: Some(HashSet::from(["operator".to_owned()])),
            write_roles: None,
            history: true,
        };
        assert!(
            policy
                .user_access("operator")
                .contains(AccessLevel::HISTORY_READ)
        );
        assert!(
            policy
                .user_access("operator")
                .contains(AccessLevel::CURRENT_READ)
        );
        assert!(
            !policy
                .user_access("viewer")
                .contains(AccessLevel::HISTORY_READ)
        );

        let no_history = NodePolicy {
            history: false,
            ..policy
        };
        assert!(
            !no_history
                .user_access("operator")
                .contains(AccessLevel::HISTORY_READ)
        );
    }

    #[test]
    fn point_history_write_follows_write_permission() {
        let policy = NodePolicy {
            access: PointAccess::READ_WRITE,
            read_roles: Some(HashSet::from(["operator".to_owned()])),
            write_roles: Some(HashSet::from(["operator".to_owned()])),
            history: true,
        };
        assert!(
            policy
                .user_access("operator")
                .contains(AccessLevel::HISTORY_WRITE)
        );
        assert!(
            !policy
                .user_access("viewer")
                .contains(AccessLevel::HISTORY_WRITE)
        );
        let no_history = NodePolicy {
            history: false,
            ..policy
        };
        assert!(
            !no_history
                .user_access("operator")
                .contains(AccessLevel::HISTORY_WRITE)
        );
    }

    #[test]
    fn method_role_policy_enforces_configured_role_and_admin_override() {
        let auth = manager_with_users();
        let method = NodeId::new(2, "SetValve");
        let unregistered = NodeId::new(2, "Unregistered");
        auth.register_method(method.clone(), "operator");

        assert!(!auth.is_user_executable(&UserToken(ANONYMOUS_TOKEN_ID.into()), &method));
        assert!(!auth.is_user_executable(&UserToken("stranger".into()), &method));
        assert!(auth.is_user_executable(&UserToken("operator".into()), &method));
        assert!(!auth.is_user_executable(&UserToken("viewer".into()), &method));
        assert!(auth.is_user_executable(&UserToken("root".into()), &method));
        // 未登记角色约束的方法对已认证角色保持默认可执行。
        assert!(auth.is_user_executable(&UserToken("viewer".into()), &unregistered));
        assert!(!auth.is_user_executable(&UserToken(ANONYMOUS_TOKEN_ID.into()), &unregistered));
    }
}
