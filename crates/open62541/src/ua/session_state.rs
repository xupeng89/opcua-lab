use open62541_sys::UA_SessionState;

/// Wrapper for [`UA_SessionState`] from [`open62541_sys`].
#[derive(Debug)]
pub struct SessionState(UA_SessionState);

impl SessionState {
    /// 会话是否已在服务端激活（`ACTIVATED`）。
    ///
    /// 通道断开时 open62541 会把状态退回 `CREATED`，重连后自动重激活；
    /// 调用方据此判断「会话是否还活着」，而不是只看 TCP 是否连上。
    #[must_use]
    pub fn is_activated(&self) -> bool {
        self.0 == open62541_sys::UA_SessionState::UA_SESSIONSTATE_ACTIVATED
    }

    /// Creates wrapper initialized with defaults.
    #[must_use]
    pub(crate) const fn init() -> Self {
        // Use default variant that corresponds to numeric value `0` to match other `init()` calls.
        Self(UA_SessionState::UA_SESSIONSTATE_CLOSED)
    }

    /// Returns mutable pointer to value.
    #[must_use]
    #[expect(clippy::allow_attributes, reason = "non-static condition")]
    #[allow(clippy::missing_const_for_fn, reason = "unsupported before Rust 1.87")]
    pub(crate) fn as_mut_ptr(&mut self) -> *mut UA_SessionState {
        &raw mut self.0
    }
}
