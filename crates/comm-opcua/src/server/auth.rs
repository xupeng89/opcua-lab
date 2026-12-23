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

    fn user_access(&self, role: &str) -> UserAccessLevel {
        UserAccessLevel::from_access_and_roles(
            self.access,
            self.allows_read(role),
            self.allows_write(role),
        )
    }
}

/// 服务端认证器：用户名/密码、角色与点位级读写权限。
pub struct LabAuthManager {
    users: HashMap<String, UserAccount>,
    /// 是否启用基于角色的节点级授权（配置了 security.users）。
    role_auth_enabled: bool,
    policies: Arc<RwLock<HashMap<NodeId, NodePolicy>>>,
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
        }
    }

    pub fn has_users(&self) -> bool {
        !self.users.is_empty()
    }

    pub fn register_point(&self, node_id: NodeId, point: &PointConfig) {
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
            Some(policy) => {
                let bits = policy.user_access(role).bits();
                AccessLevel::from_bits_truncate(bits)
            }
            None => user_access_level,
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
