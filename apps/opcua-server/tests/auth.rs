//! ACL 安全行为测试矩阵：区分“节点不可读”与“节点身份不可见”。
//!
//! 原始 OPC UA 服务调用直接经过 open62541 Client，用于验证服务端真实返回的
//! StatusCode 与引用内容；TUI 节点树部分只验证界面数据路径的实际表现，不作为
//! 服务端安全结论。

mod common;

use anyhow::{Context, Result, ensure};
use comm_opcua::client::{
    ClientHandle, MAX_BROWSE_DEPTH, NamespaceScope, browse_tree_scoped, resolve_namespaces,
};
use common::{
    NOTIFICATION_TIMEOUT, disconnect, free_port, prepare_secure_config, spawn_server,
    wait_connectable_with,
};
use open62541::{
    AsyncMonitoredItem, DataType as _, MonitoredItemCreateRequestBuilder, SubscriptionBuilder, ua,
};
use std::time::Duration;
use tokio::time::timeout;

const NAMESPACE_URI: &str = "urn:dtsp:opcua:lab";
const OBJECTS_FOLDER: u32 = 85;
const VIEWER_SHOULD_NOT_READ: &str = "Pressure";

/// 父对象 Process 下包含公开点位 Temperature 与仅 operator 可读的受限点位 Pressure。
const ACL_POINTS: &str = r#"[[objects]]
id = "Process"
browse_name = "Process"
display_name = "ACL Process"

[[points]]
id = "Temperature"
parent = "Process"
browse_name = "Temperature"
display_name = "Temperature"
data_type = "double"
initial_value = 25.0
access = "read_write"
read_roles = ["operator", "viewer"]
write_roles = ["operator"]

[[points]]
id = "Pressure"
parent = "Process"
browse_name = "Pressure"
display_name = "Pressure"
data_type = "double"
initial_value = 1.2
access = "read_write"
read_roles = ["operator"]
"#;

fn browse_description(node_id: &ua::NodeId) -> ua::BrowseDescription {
    ua::BrowseDescription::default().with_node_id(node_id)
}

async fn namespace_scope(client: &ClientHandle) -> Result<NamespaceScope> {
    let uris = vec![NAMESPACE_URI.to_owned()];
    let indices = resolve_namespaces(client, &uris).await?;
    NamespaceScope::new(&uris, &indices, &Default::default())
}

async fn read_attribute_matrix(
    client: &ClientHandle,
    node_id: &ua::NodeId,
) -> Result<Vec<(&'static str, String, bool)>> {
    let attributes = [
        (ua::AttributeId::BROWSENAME, "BrowseName"),
        (ua::AttributeId::DISPLAYNAME, "DisplayName"),
        (ua::AttributeId::DATATYPE, "DataType"),
        (ua::AttributeId::VALUERANK, "ValueRank"),
        (ua::AttributeId::USERACCESSLEVEL, "UserAccessLevel"),
        (ua::AttributeId::VALUE, "Value"),
    ];
    let ids = attributes
        .iter()
        .map(|(id, _)| id.clone())
        .collect::<Vec<_>>();
    let values = client.read_attributes(node_id, &ids).await?;
    Ok(attributes
        .into_iter()
        .zip(values)
        .map(|((_, name), value)| {
            let status = value
                .status()
                .map_or_else(|| "Good".to_owned(), |status| status.name().to_owned());
            (name, status, value.value().is_some())
        })
        .collect())
}

fn path_result_summary(result: &ua::BrowsePathResult) -> (String, Vec<String>) {
    let status = result.status_code().name().to_owned();
    let targets = result
        .targets()
        .map(|targets| {
            targets
                .iter()
                .map(|target| target.target_id().node_id().to_string())
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    (status, targets)
}

async fn subscribe_initial_value(client: &ClientHandle, node_id: &ua::NodeId) -> Result<f64> {
    let (_, subscription) = SubscriptionBuilder::default()
        .requested_publishing_interval(Some(Duration::from_millis(100)))
        .create(client)
        .await?;
    let request = MonitoredItemCreateRequestBuilder::new([node_id.clone()]);
    let mut results = AsyncMonitoredItem::create(&subscription, request).await?;
    let first = results.pop().context("创建监控项没有返回结果")??;
    let (_, mut item) = first;
    let change = timeout(NOTIFICATION_TIMEOUT, item.next())
        .await
        .context("等待订阅初始值超时")?
        .context("监控项通道已关闭")?;
    let variant = change.value().context("订阅初始值缺少 Variant")?;
    Ok(variant
        .to_scalar::<ua::Double>()
        .context("订阅初始值不是 Double")?
        .value())
}

async fn subscribe_probe(
    client: &ClientHandle,
    node_id: &ua::NodeId,
) -> Result<(Option<ua::StatusCode>, Option<f64>)> {
    let (_, subscription) = SubscriptionBuilder::default()
        .requested_publishing_interval(Some(Duration::from_millis(100)))
        .create(client)
        .await?;
    let request = MonitoredItemCreateRequestBuilder::new([node_id.clone()]);
    let mut results = AsyncMonitoredItem::create(&subscription, request).await?;
    let first = results.pop().context("创建监控项没有返回结果")?;
    match first {
        Err(error) => Ok((Some(error.status_code()), None)),
        Ok((_, mut item)) => {
            let change = timeout(NOTIFICATION_TIMEOUT, item.next())
                .await
                .context("等待受限监控项通知超时")?
                .context("受限监控项通道已关闭")?;
            let status = change.status();
            let value = change
                .value()
                .and_then(|variant| variant.to_scalar::<ua::Double>().map(|value| value.value()));
            Ok((status, value))
        }
    }
}

fn reference_lines(references: &[ua::ReferenceDescription]) -> Vec<String> {
    references
        .iter()
        .map(|reference| {
            format!(
                "browse_name={} node_id={} class={:?}",
                reference.browse_name(),
                reference.node_id().node_id(),
                reference.node_class()
            )
        })
        .collect()
}

fn references_contain(
    references: &[ua::ReferenceDescription],
    node_id: &ua::NodeId,
    browse_name: &str,
) -> bool {
    references.iter().any(|reference| {
        reference.node_id().node_id() == node_id
            && reference.browse_name().name().to_string() == browse_name
    })
}

/// 使用指定页大小显式走 Browse + BrowseNext，返回合并引用、总页数与续点页数。
async fn browse_all_pages(
    client: &ClientHandle,
    node_id: &ua::NodeId,
    max_references_per_node: u32,
) -> Result<(Vec<ua::ReferenceDescription>, usize, usize)> {
    let (mut all, mut continuation) = {
        let request = ua::BrowseRequest::init()
            .with_requested_max_references_per_node(max_references_per_node)
            .with_nodes_to_browse(&[browse_description(node_id)]);
        let response = client.service_request(request).await?;
        let results = response.results().context("BrowseResponse 缺少 results")?;
        let first = results.iter().next().context("BrowseResponse 结果为空")?;
        ensure!(
            first.status_code().is_good(),
            "Browse 状态非 Good: {}",
            first.status_code().name()
        );
        let references = first
            .references()
            .map(|references| references.into_vec())
            .unwrap_or_default();
        (references, first.continuation_point())
    };
    let mut pages = 1;
    let mut continuation_pages = 0;
    while let Some(point) = continuation {
        ensure!(pages < 16, "BrowseNext 分页次数异常");
        let mut next_pages = client.browse_next(&[point]).await?;
        let (references, next_point) = next_pages
            .pop()
            .context("BrowseNext 结果数量不足")?
            .context("BrowseNext 页状态非 Good")?;
        all.extend(references);
        continuation = next_point;
        pages += 1;
        continuation_pages += 1;
    }
    Ok((all, pages, continuation_pages))
}

#[tokio::test]
async fn acl_service_matrix_denies_access_and_hides_restricted_identity() -> Result<()> {
    let port = free_port()?;
    let endpoint = format!("opc.tcp://127.0.0.1:{port}");
    let (config, settings) = prepare_secure_config(
        port,
        &[
            ("operator", "secret", "operator"),
            ("viewer", "viewer", "viewer"),
        ],
        ACL_POINTS,
    )?;
    let operator = &settings[0];
    let viewer = &settings[1];

    let mut server = spawn_server(config.dir())?;
    let operator_client = wait_connectable_with(&endpoint, operator).await?;
    let viewer_client = wait_connectable_with(&endpoint, viewer).await?;

    let ns = namespace_scope(&operator_client).await?.primary_index();
    let process = ua::NodeId::string(ns, "Process");
    let temperature = ua::NodeId::string(ns, "Temperature");
    let pressure = ua::NodeId::string(ns, "Pressure");

    // 1. Browse 父对象：分别记录 operator / viewer 的引用内容。
    let (operator_raw_refs, operator_cp) = operator_client
        .browse(&browse_description(&process))
        .await?;
    let (viewer_raw_refs, viewer_cp) = viewer_client.browse(&browse_description(&process)).await?;
    assert!(
        operator_cp.is_none() && viewer_cp.is_none(),
        "当前两个子节点应一次返回"
    );
    println!(
        "[Browse parent][operator] {:?}",
        reference_lines(&operator_raw_refs)
    );
    println!(
        "[Browse parent][viewer] {:?}",
        reference_lines(&viewer_raw_refs)
    );
    assert!(references_contain(
        &operator_raw_refs,
        &temperature,
        "Temperature"
    ));
    assert!(references_contain(
        &operator_raw_refs,
        &pressure,
        "Pressure"
    ));
    assert!(references_contain(
        &viewer_raw_refs,
        &temperature,
        "Temperature"
    ));
    // 服务端按会话裁剪引用：viewer 枚举父对象时既不能读到 Pressure，也不得看到
    // 其 NodeId/BrowseName；operator 仍能看到完整子节点列表。
    assert!(
        !references_contain(&viewer_raw_refs, &pressure, VIEWER_SHOULD_NOT_READ),
        "viewer 的父对象 Browse 不得暴露受限 Pressure: {:?}",
        reference_lines(&viewer_raw_refs)
    );
    println!(
        "[Browse parent][viewer sees restricted identity] {}",
        references_contain(&viewer_raw_refs, &pressure, VIEWER_SHOULD_NOT_READ)
    );

    // 1b. 以每页 1 条引用强制分页，确保 BrowseNext 续页同样不泄露受限节点。
    let (operator_paged_refs, operator_pages, operator_continuation_pages) =
        browse_all_pages(&operator_client, &process, 1).await?;
    println!(
        "[Browse paginated][operator] pages={operator_pages} continuation_pages={operator_continuation_pages} refs={:?}",
        reference_lines(&operator_paged_refs)
    );
    assert!(
        operator_continuation_pages >= 1,
        "operator 以页大小 1 浏览父对象应触发 BrowseNext"
    );
    assert!(references_contain(
        &operator_paged_refs,
        &temperature,
        "Temperature"
    ));
    assert!(references_contain(
        &operator_paged_refs,
        &pressure,
        "Pressure"
    ));

    let (viewer_paged_refs, viewer_pages, viewer_continuation_pages) =
        browse_all_pages(&viewer_client, &process, 1).await?;
    println!(
        "[Browse paginated][viewer] pages={viewer_pages} continuation_pages={viewer_continuation_pages} refs={:?}",
        reference_lines(&viewer_paged_refs)
    );
    assert!(
        viewer_continuation_pages >= 1,
        "viewer 的 BrowseNext 续页路径必须被覆盖"
    );
    assert!(references_contain(
        &viewer_paged_refs,
        &temperature,
        "Temperature"
    ));
    assert!(
        !references_contain(&viewer_paged_refs, &pressure, VIEWER_SHOULD_NOT_READ),
        "viewer 的 BrowseNext 续页不得暴露受限 Pressure: {:?}",
        reference_lines(&viewer_paged_refs)
    );

    // 2. 直接 Browse 受限节点。
    let operator_direct = operator_client
        .browse(&browse_description(&pressure))
        .await
        .context("operator 应能直接 Browse 受限点位")?;
    println!(
        "[Browse Pressure][operator] refs={:?}",
        reference_lines(&operator_direct.0)
    );
    match viewer_client.browse(&browse_description(&pressure)).await {
        Ok((refs, _)) => panic!(
            "viewer 直接 Browse Pressure 应被拒，实际返回引用: {:?}",
            reference_lines(&refs)
        ),
        Err(error) => {
            println!(
                "[Browse Pressure][viewer] status={}",
                error.status_code().name()
            );
            assert_eq!(error.status_code(), ua::StatusCode::BADUSERACCESSDENIED);
        }
    }

    // 3. Read 受限节点的属性与值。
    let operator_attrs = read_attribute_matrix(&operator_client, &pressure).await?;
    let viewer_attrs = read_attribute_matrix(&viewer_client, &pressure).await?;
    println!("[Read Pressure attributes][operator] {operator_attrs:#?}");
    println!("[Read Pressure attributes][viewer] {viewer_attrs:#?}");
    assert!(
        operator_attrs
            .iter()
            .all(|(_, status, has_value)| status == "Good" && *has_value),
        "operator 应能读取全部属性和值: {operator_attrs:?}"
    );
    for (name, status, has_value) in &viewer_attrs {
        println!("[Read Pressure][viewer] attr={name} status={status} has_value={has_value}");
        assert_eq!(status, "BadUserAccessDenied", "viewer 读取 {name} 应被拒");
        assert!(!has_value, "viewer 读取 {name} 不应返回值");
    }

    // 4. TranslateBrowsePaths 查询公开与受限点位。
    let element = |name: &str| {
        ua::RelativePathElement::init()
            .with_reference_type_id(&ua::NodeId::ns0(33))
            .with_include_subtypes(true)
            .with_is_inverse(false)
            .with_target_name(&ua::QualifiedName::new(ns, name))
    };
    let path_for = |name: &str| {
        ua::BrowsePath::init()
            .with_starting_node(&ua::NodeId::numeric(0, OBJECTS_FOLDER))
            .with_relative_path(
                &ua::RelativePath::init().with_elements(&[element("Process"), element(name)]),
            )
    };
    let operator_paths = operator_client
        .translate_browse_paths_to_node_ids(&[path_for("Temperature"), path_for("Pressure")])
        .await?;
    let viewer_paths = viewer_client
        .translate_browse_paths_to_node_ids(&[path_for("Temperature"), path_for("Pressure")])
        .await?;
    let operator_summary = operator_paths
        .iter()
        .map(path_result_summary)
        .collect::<Vec<_>>();
    let viewer_summary = viewer_paths
        .iter()
        .map(path_result_summary)
        .collect::<Vec<_>>();
    println!("[TranslateBrowsePaths][operator] {operator_summary:#?}");
    println!("[TranslateBrowsePaths][viewer] {viewer_summary:#?}");
    assert_eq!(operator_summary[0].0, "Good", "operator 应解析公开点位");
    assert_eq!(operator_summary[0].1, vec![temperature.to_string()]);
    assert_eq!(operator_summary[1].0, "Good", "operator 应解析受限点位");
    assert_eq!(operator_summary[1].1, vec![pressure.to_string()]);
    assert_eq!(viewer_summary[0].0, "Good", "viewer 应解析公开点位");
    assert_eq!(viewer_summary[0].1, vec![temperature.to_string()]);
    assert_eq!(
        viewer_summary[1].0, "BadNoMatch",
        "viewer 查询受限路径应返回 BadNoMatch 且不泄露目标"
    );
    assert!(
        viewer_summary[1].1.is_empty(),
        "viewer 的受限路径结果不得包含目标 NodeId"
    );

    // 5. 订阅受限节点；viewer 订阅公开点位应收到初始值。
    let operator_initial = subscribe_initial_value(&operator_client, &pressure).await?;
    println!("[Subscribe Pressure][operator] initial={operator_initial}");
    assert_eq!(operator_initial, 1.2);
    let viewer_temperature_initial = subscribe_initial_value(&viewer_client, &temperature).await?;
    println!("[Subscribe Temperature][viewer] initial={viewer_temperature_initial}");
    assert_eq!(viewer_temperature_initial, 25.0);
    // CreateMonitoredItems 本身未拒绝受限节点，但首个数据通知为
    // BadUserAccessDenied 且不带 Value；不泄露点位数值。
    let (viewer_status, viewer_value) = subscribe_probe(&viewer_client, &pressure).await?;
    println!(
        "[Subscribe Pressure][viewer] status={:?} value={viewer_value:?}",
        viewer_status.as_ref().map(ua::StatusCode::name)
    );
    assert_eq!(
        viewer_status,
        Some(ua::StatusCode::BADUSERACCESSDENIED),
        "viewer 订阅受限节点的通知状态应为 BadUserAccessDenied"
    );
    assert_eq!(viewer_value, None, "viewer 订阅受限节点不应收到值");

    disconnect(viewer_client).await;
    disconnect(operator_client).await;
    let _ = server.kill();
    let _ = server.wait();
    Ok(())
}

#[tokio::test]
async fn tui_tree_browse_hides_restricted_child() -> Result<()> {
    let port = free_port()?;
    let endpoint = format!("opc.tcp://127.0.0.1:{port}");
    let (config, settings) = prepare_secure_config(
        port,
        &[
            ("operator", "secret", "operator"),
            ("viewer", "viewer", "viewer"),
        ],
        ACL_POINTS,
    )?;
    let operator = &settings[0];
    let viewer = &settings[1];

    let mut server = spawn_server(config.dir())?;
    let operator_client = wait_connectable_with(&endpoint, operator).await?;
    let viewer_client = wait_connectable_with(&endpoint, viewer).await?;
    let operator_scope = namespace_scope(&operator_client).await?;
    let viewer_scope = namespace_scope(&viewer_client).await?;

    let operator_tree = browse_tree_scoped(
        &operator_client,
        ua::NodeId::numeric(0, OBJECTS_FOLDER),
        &operator_scope,
        MAX_BROWSE_DEPTH,
    )
    .await?;
    let mut operator_entries = Vec::new();
    comm_tui::tree::flatten(
        &operator_tree,
        0,
        operator_scope.primary_index(),
        "",
        &mut operator_entries,
    );
    let operator_names = operator_entries
        .iter()
        .map(|entry| entry.name.clone())
        .collect::<Vec<_>>();
    println!("[TUI tree][operator] entries={operator_names:#?}");
    assert!(
        operator_names
            .iter()
            .any(|name| name.ends_with("Process.Temperature"))
    );
    assert!(
        operator_names
            .iter()
            .any(|name| name.ends_with("Process.Pressure"))
    );

    let viewer_tree = browse_tree_scoped(
        &viewer_client,
        ua::NodeId::numeric(0, OBJECTS_FOLDER),
        &viewer_scope,
        MAX_BROWSE_DEPTH,
    )
    .await
    .context("viewer 整树浏览应在服务端裁剪受限节点后成功")?;
    let mut viewer_entries = Vec::new();
    comm_tui::tree::flatten(
        &viewer_tree,
        0,
        viewer_scope.primary_index(),
        "",
        &mut viewer_entries,
    );
    let viewer_names = viewer_entries
        .into_iter()
        .map(|entry| entry.name)
        .collect::<Vec<_>>();
    println!("[TUI tree][viewer] entries={viewer_names:#?}");
    assert!(
        viewer_names
            .iter()
            .any(|name| name.ends_with("Process.Temperature")),
        "viewer 树应包含公开点位 Temperature: {viewer_names:?}"
    );
    assert!(
        !viewer_names
            .iter()
            .any(|name| name.ends_with("Process.Pressure")),
        "viewer 树不得出现受限点位 Pressure: {viewer_names:?}"
    );

    disconnect(viewer_client).await;
    disconnect(operator_client).await;
    let _ = server.kill();
    let _ = server.wait();
    Ok(())
}

/// 权限领域模型集成验证：AccessLevel（点位能力）∩ 角色规则 → UserAccessLevel，
/// 并覆盖只读点位拒绝写入、授权用户写入、未授权用户拒绝、写入限制与角色无关等场景。
const DOMAIN_ACL_POINTS: &str = r#"[[objects]]
id = "Process"
browse_name = "Process"
display_name = "Domain Process"

[[points]]
id = "Temperature"
parent = "Process"
browse_name = "Temperature"
display_name = "Temperature"
data_type = "double"
initial_value = 25.0
access = "read_write"
read_roles = ["operator", "viewer"]
write_roles = ["operator"]

[points.engineering_range]
low = 0.0
high = 200.0

[points.write_limits]
min = 0.0
max = 150.0

[[points]]
id = "Locked"
parent = "Process"
browse_name = "Locked"
display_name = "Locked"
data_type = "double"
initial_value = 10.0
access = "read_only"
read_roles = ["operator", "viewer"]
write_roles = ["operator"]
"#;

async fn read_access_level(
    client: &ClientHandle,
    node_id: &ua::NodeId,
    attribute: &ua::AttributeId,
) -> Result<Option<u8>> {
    let value = client.read_attribute(node_id, attribute).await?;
    Ok(value
        .value()
        .and_then(|variant| variant.to_scalar::<ua::Byte>())
        .map(|byte| byte.value()))
}

async fn read_double_value(client: &ClientHandle, node_id: &ua::NodeId) -> Result<Option<f64>> {
    let value = client.read_value(node_id).await?;
    Ok(value
        .value()
        .and_then(|variant| variant.to_scalar::<ua::Double>())
        .map(|value| value.value()))
}

#[tokio::test]
async fn point_access_level_and_user_access_level_enforced_across_roles() -> Result<()> {
    let port = free_port()?;
    let endpoint = format!("opc.tcp://127.0.0.1:{port}");
    let (config, settings) = prepare_secure_config(
        port,
        &[
            ("operator", "secret", "operator"),
            ("viewer", "viewer", "viewer"),
        ],
        DOMAIN_ACL_POINTS,
    )?;
    let operator = &settings[0];
    let viewer = &settings[1];

    let mut server = spawn_server(config.dir())?;
    let operator_client = wait_connectable_with(&endpoint, operator).await?;
    let viewer_client = wait_connectable_with(&endpoint, viewer).await?;

    let ns = namespace_scope(&operator_client).await?.primary_index();
    let process = ua::NodeId::string(ns, "Process");
    let temperature = ua::NodeId::string(ns, "Temperature");
    let locked = ua::NodeId::string(ns, "Locked");
    let _ = process;

    // 点位能力（AccessLevel）只由配置 access 决定。
    assert_eq!(
        read_access_level(
            &operator_client,
            &temperature,
            &ua::AttributeId::ACCESSLEVEL
        )
        .await?,
        Some(3),
        "Temperature（read_write）的 AccessLevel 应为读+写"
    );
    assert_eq!(
        read_access_level(&operator_client, &locked, &ua::AttributeId::ACCESSLEVEL).await?,
        Some(1),
        "Locked（read_only）的 AccessLevel 应只有读位"
    );

    // 当前用户有效能力（UserAccessLevel）= 点位能力 ∩ 角色规则。
    assert_eq!(
        read_access_level(
            &operator_client,
            &temperature,
            &ua::AttributeId::USERACCESSLEVEL
        )
        .await?,
        Some(3),
        "operator 对 Temperature 应具备读+写"
    );
    assert_eq!(
        read_access_level(
            &viewer_client,
            &temperature,
            &ua::AttributeId::USERACCESSLEVEL
        )
        .await?,
        Some(1),
        "viewer 对 Temperature 只有读权限，UserAccessLevel 不得含写位"
    );
    assert_eq!(
        read_access_level(&operator_client, &locked, &ua::AttributeId::USERACCESSLEVEL).await?,
        Some(1),
        "只读点位即使 write_roles 允许 operator 写，UserAccessLevel 也不含写位"
    );
    assert_eq!(
        read_access_level(&viewer_client, &locked, &ua::AttributeId::USERACCESSLEVEL).await?,
        Some(1),
        "viewer 对只读点位具备读权限"
    );

    // 授权用户写入：包括写入限制边界值。
    comm_opcua::client::write_typed_value(&operator_client, &temperature, "100.0").await?;
    comm_opcua::client::write_typed_value(&operator_client, &temperature, "150.0").await?;
    assert_eq!(
        read_double_value(&operator_client, &temperature).await?,
        Some(150.0)
    );

    // 写入限制越界：operator 虽有写角色，仍被 PointStore 拒绝。
    assert!(
        comm_opcua::client::write_typed_value(&operator_client, &temperature, "150.1")
            .await
            .is_err(),
        "超过 write_limits 的写入应被拒绝"
    );
    assert_eq!(
        read_double_value(&operator_client, &temperature).await?,
        Some(150.0),
        "越界写入不得改变点位值"
    );

    // 未授权用户（viewer 无 write_roles）写入被拒。
    assert!(
        comm_opcua::client::write_typed_value(&viewer_client, &temperature, "10.0")
            .await
            .is_err(),
        "viewer 无 write_roles，不应允许写入"
    );
    assert_eq!(
        read_double_value(&operator_client, &temperature).await?,
        Some(150.0),
        "未授权写入不得改变点位值"
    );

    // 只读点位：即使 write_roles 包含 operator 也不能写入。
    let locked_error =
        comm_opcua::client::write_typed_value(&operator_client, &locked, "5.0").await;
    assert!(locked_error.is_err(), "只读点位必须禁止写入");
    assert_eq!(
        read_double_value(&operator_client, &locked).await?,
        Some(10.0),
        "只读点位写入失败后值保持不变"
    );
    assert!(
        comm_opcua::client::write_typed_value(&viewer_client, &locked, "5.0")
            .await
            .is_err(),
        "只读点位对未授权用户同样禁止写入"
    );

    // AccessLevel 属性不被权限回调绕过：只读点位读到的 AccessLevel 恒为 1。
    assert_eq!(
        read_access_level(&viewer_client, &locked, &ua::AttributeId::ACCESSLEVEL).await?,
        Some(1),
        "UserAccessLevel 不得突破点位 AccessLevel 上限"
    );

    disconnect(viewer_client).await;
    disconnect(operator_client).await;
    let _ = server.kill();
    let _ = server.wait();
    Ok(())
}
