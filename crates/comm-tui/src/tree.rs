use crate::state::Entry;
use comm_opcua::client_api::{BrowseNode, data_type_name};
/// 扁平化节点树；`name` 使用层级路径，与订阅发现标签保持一致。
pub fn flatten(
    nodes: &[BrowseNode],
    depth: usize,
    ns: u16,
    prefix: &str,
    entries: &mut Vec<Entry>,
) {
    let namespace_prefix = format!("{ns}:");

    for node in nodes {
        let name = node
            .browse_name
            .strip_prefix(&namespace_prefix)
            .unwrap_or(&node.browse_name);
        let path = if prefix.is_empty() {
            name.to_owned()
        } else {
            format!("{prefix}.{name}")
        };
        let data_type = node
            .data_type
            .as_ref()
            .map(|v| data_type_name(v).to_owned())
            .unwrap_or_else(|| "Object".into());
        entries.push(Entry {
            name: path.clone(),
            depth,
            node_id: node.node_id.clone(),
            data_type,
            writable: node.user_access_level.unwrap_or(0) & 0x02 != 0,
        });
        flatten(&node.children, depth + 1, ns, &path, entries);
    }
}
