//! 服务端内部诊断节点：创建只读变量节点并写入指标值。
//!
//! 这些节点使用固定 NodeId，由诊断客户端直接读取，不进入业务点位发现。

use anyhow::Result;
use open62541::{Attributes, Server, VariableNode, ua};
use open62541_sys::{UA_NS0ID_BASEDATAVARIABLETYPE, UA_NS0ID_HASCOMPONENT};

/// 服务端内部诊断变量；固定 NodeId 读取，不参与业务点位发现。
#[derive(Clone)]
pub(crate) struct DiagnosticsNodes {
    pub(crate) session_count: ua::NodeId,
    /// 业务点位数；增量热更新增删点位时会同步刷新。
    pub(crate) point_count: ua::NodeId,
    pub(crate) uptime: ua::NodeId,
    pub(crate) simulation_updates: ua::NodeId,
    pub(crate) external_writes: ua::NodeId,
    pub(crate) write_rejects: ua::NodeId,
    pub(crate) method_calls: ua::NodeId,
    pub(crate) method_rejects: ua::NodeId,
    pub(crate) event_triggers: ua::NodeId,
}
pub(crate) fn write_u64(server: &Server, node: &ua::NodeId, value: u64) {
    if let Err(err) = server.write_value(node, &ua::Variant::scalar(ua::UInt64::new(value))) {
        comm_core::log_err!("[Diagnostics] 写入 {node:?} 失败: {err:#}");
    }
}

/// 在诊断对象下创建只读变量节点。
pub(crate) fn add_diagnostic_node(
    server: &Server,
    ns: u16,
    parent: &ua::NodeId,
    node_id: &str,
    browse_name: &str,
    data_type: u32,
) -> Result<ua::NodeId> {
    let display_name = ua::LocalizedText::new("zh-CN", browse_name)?;

    Ok(server.add_variable_node(VariableNode {
        requested_new_node_id: Some(ua::NodeId::string(ns, node_id)),
        parent_node_id: parent.clone(),
        reference_type_id: ua::NodeId::ns0(UA_NS0ID_HASCOMPONENT),
        browse_name: ua::QualifiedName::new(ns, browse_name),
        type_definition: ua::NodeId::ns0(UA_NS0ID_BASEDATAVARIABLETYPE),
        attributes: ua::VariableAttributes::default()
            .with_data_type(&ua::NodeId::ns0(data_type))
            .with_access_level(&ua::AccessLevelType::NONE.with_current_read(true))
            .with_display_name(&display_name)
            .with_value_rank(-1),
    })?)
}
