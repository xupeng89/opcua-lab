use crate::state::Entry;
use comm_opcua::client_api::{BrowseNode, data_type_name};
pub fn flatten(nodes: &[BrowseNode], depth: usize, entries: &mut Vec<Entry>) {
    for node in nodes {
        let name = node
            .browse_name
            .split_once(':')
            .map(|(_, n)| n)
            .unwrap_or(&node.browse_name)
            .to_owned();
        let data_type = node
            .data_type
            .as_ref()
            .map(|v| data_type_name(v).to_owned())
            .unwrap_or_else(|| "Object".into());
        entries.push(Entry {
            name,
            depth,
            node_id: node.node_id.clone(),
            data_type,
            writable: node.user_access_level.unwrap_or(0) & 0x02 != 0,
        });
        flatten(&node.children, depth + 1, entries);
    }
}
