pub mod authorization;
pub mod client;
pub mod client_api;
pub mod data_source;
pub mod managed;
pub mod server;
pub use client::run_client;
pub use server::run_server;
pub mod reliability;
pub mod security;

/// 服务端维护的「当前会话数」变量节点（命名空间内的字符串 NodeId）。
/// Server 每秒更新一次，TUI/诊断客户端可读取；数值包含监控客户端自身的会话。
pub const SESSION_COUNT_NODE_ID: &str = "server_session_count";
