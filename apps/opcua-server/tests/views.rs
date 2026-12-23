//! 自定义 View 的服务端端到端测试：配置的 View 出现在标准 Views 文件夹下，
//! 且只暴露配置引用的点位，不改变点位原有层级。

mod common;

use anyhow::{Context, Result};
use comm_opcua::client::{MAX_BROWSE_DEPTH, browse_tree, resolve_namespace};
use common::{TestServer, free_port, wait_connectable};
use open62541::ua;

const NAMESPACE_URI: &str = "urn:dtsp:opcua:lab";
const VIEW_POINTS: &str = r#"[[objects]]
id = "Process"
browse_name = "Process"
display_name = "View Process"

[[points]]
id = "Temperature"
parent = "Process"
browse_name = "Temperature"
display_name = "Temperature"
data_type = "double"
initial_value = 25.0
access = "read_write"

[[points]]
id = "Pressure"
parent = "Process"
browse_name = "Pressure"
display_name = "Pressure"
data_type = "double"
initial_value = 1.2
access = "read_only"

[[points]]
id = "Hidden"
parent = "Process"
browse_name = "Hidden"
display_name = "Hidden"
data_type = "double"
initial_value = 9.0
access = "read_only"

[[views]]
id = "DataAccess"
browse_name = "DataAccess"
display_name = "Data Access"
description = "压力与温度"
nodes = ["Temperature", "Pressure"]
"#;

#[tokio::test]
async fn custom_view_is_browsable_from_views_folder() -> Result<()> {
    let port = free_port()?;
    let (endpoint, _server) = TestServer::start(port, VIEW_POINTS)?;
    let client = wait_connectable(&endpoint).await?;
    let ns = resolve_namespace(&client, NAMESPACE_URI).await?;

    let views = browse_tree(&client, ua::NodeId::ns0(87), ns, MAX_BROWSE_DEPTH).await?;
    let view = views
        .iter()
        .find(|node| node.browse_name.ends_with("DataAccess"))
        .context("标准 Views 文件夹下没有 DataAccess View")?;

    assert_eq!(view.node_class, comm_opcua::client::NodeClass::View);
    let mut names: Vec<_> = view
        .children
        .iter()
        .map(|child| {
            child
                .browse_name
                .rsplit_once(':')
                .map(|(_, name)| name)
                .unwrap_or(&child.browse_name)
        })
        .collect();
    names.sort_unstable();
    assert_eq!(names, ["Pressure", "Temperature"]);

    // View 只是额外引用，原 Objects 层级仍完整。
    let objects = browse_tree(&client, ua::NodeId::ns0(85), ns, MAX_BROWSE_DEPTH).await?;
    let process = objects
        .iter()
        .find(|node| node.browse_name.ends_with("Process"))
        .context("Objects 下没有 Process")?;
    assert_eq!(process.children.len(), 3);

    Ok(())
}
