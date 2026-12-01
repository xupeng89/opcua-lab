use crate::state::Entry;
use comm_opcua::client_api::{BrowseNode, data_type_name};
use open62541::ua;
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
        // Method 没有 DataType，必须按 NodeClass 单独标记，否则会被当成对象。
        let data_type = if node.node_class == ua::NodeClass::METHOD {
            "Method".into()
        } else {
            node.data_type
                .as_ref()
                .map(|v| {
                    let name = data_type_name(v);
                    // ValueRank = 1 的变量 DataType 仍是 Double/Int32，用后缀区分数组。
                    if node.value_rank == Some(1) {
                        format!("{name}[]")
                    } else {
                        name.to_owned()
                    }
                })
                .unwrap_or_else(|| "Object".into())
        };
        entries.push(Entry {
            name: path.clone(),
            depth,
            node_id: node.node_id.clone(),
            data_type,
            writable: node.user_access_level.unwrap_or(0) & 0x02 != 0,
            metadata: node.metadata.clone().unwrap_or_default(),
        });
        flatten(&node.children, depth + 1, ns, &path, entries);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use open62541::ua;

    fn node(name: &str, data_type: Option<u32>, value_rank: Option<i32>) -> BrowseNode {
        BrowseNode {
            node_id: ua::NodeId::string(2, name),
            browse_name: format!("2:{name}"),
            node_class: ua::NodeClass::VARIABLE,
            data_type: data_type.map(ua::NodeId::ns0),
            children: Vec::new(),
            access_level: Some(0x03),
            user_access_level: Some(0x03),
            value_rank,
            metadata: None,
        }
    }

    /// Method 没有 DataType，展示层必须按 NodeClass 标记，不能当对象。
    #[test]
    fn method_entries_are_labelled_as_method() {
        let mut entries = Vec::new();
        flatten(
            &[BrowseNode {
                node_id: ua::NodeId::string(2, "ResetCounter"),
                browse_name: "2:ResetCounter".into(),
                node_class: ua::NodeClass::METHOD,
                data_type: None,
                children: Vec::new(),
                access_level: None,
                user_access_level: None,
                value_rank: None,
                metadata: None,
            }],
            0,
            2,
            "",
            &mut entries,
        );

        assert_eq!(entries[0].data_type, "Method");
    }

    /// 数组变量的 DataType 节点与标量相同，靠 ValueRank 区分，展示层需要显式标注。
    #[test]
    fn array_entries_are_labelled_with_brackets() {
        let mut entries = Vec::new();
        flatten(
            &[
                node("Scalar", Some(11), Some(-1)),
                node("Array", Some(11), Some(1)),
                node("Object", None, None),
            ],
            0,
            2,
            "",
            &mut entries,
        );

        assert_eq!(entries[0].data_type, "Double");
        assert_eq!(entries[1].data_type, "Double[]");
        assert_eq!(entries[2].data_type, "Object");
    }
}
