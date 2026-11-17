//! 节点属性读取：DataType / AccessLevel / UserAccessLevel / ValueRank，以及点位元数据。

use anyhow::{Context, Result};
use open62541::{AsyncClient, ua};
use open62541_sys::UA_NS0ID_HASPROPERTY;

use crate::common::conversion::variant_to_string;

/// 点位元数据：描述、工程单位、用途分类，以及运行期解析出的命名空间索引。
///
/// `namespace_index` 永远从服务端 `NamespaceArray`（按 URI）解析得到，配置里不存。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PointMetadata {
    pub description: Option<String>,
    pub engineering_unit: Option<String>,
    pub point_kind: Option<String>,
    pub namespace_index: u16,
}

/// 读节点的元数据属性（标准 `HasProperty` 子节点）。
///
/// 属性缺失不算错误（其他厂商 Server 可能没有），统一降级为 `None`。
pub async fn read_point_metadata(
    client: &AsyncClient,
    node_id: &ua::NodeId,
) -> Result<PointMetadata> {
    let mut metadata = PointMetadata {
        namespace_index: node_id.namespace_index(),
        ..PointMetadata::default()
    };

    let browse = ua::BrowseDescription::default()
        .with_node_id(node_id)
        .with_reference_type_id(&ua::NodeId::ns0(UA_NS0ID_HASPROPERTY))
        .with_include_subtypes(true);

    let (references, _) = client.browse(&browse).await?;

    for reference in references {
        // 直接取 QualifiedName 的 name，避免从 "ns:name" 文本里反解析。
        let bare_name = reference.browse_name().name().to_string();
        let child_id = reference.node_id().node_id().clone();
        let value = match client.read_value(&child_id).await {
            Ok(value) => value,
            // 属性读失败只影响该字段，中断整棵树没有意义。
            Err(_) => continue,
        };
        let Some(variant) = value.value() else {
            continue;
        };
        let text = variant_to_string(variant);

        match bare_name.as_str() {
            crate::PROPERTY_DESCRIPTION => metadata.description = Some(text),
            crate::PROPERTY_ENGINEERING_UNITS => metadata.engineering_unit = Some(text),
            crate::PROPERTY_POINT_KIND => metadata.point_kind = Some(text),
            _ => {}
        }
    }

    Ok(metadata)
}

pub async fn read_data_type(client: &AsyncClient, node_id: &ua::NodeId) -> Result<ua::NodeId> {
    let result = client
        .read_attribute(node_id, ua::AttributeId::DATATYPE_T)
        .await?;

    let variant = result.value().context("DataType 属性没有返回值")?;

    let data_type = variant
        .to_scalar::<ua::NodeId>()
        .context("DataType 属性不是 NodeId 类型")?;

    Ok(data_type.clone())
}

pub async fn read_access_level(client: &AsyncClient, node_id: &ua::NodeId) -> Result<u8> {
    let result = client
        .read_attribute(node_id, ua::AttributeId::ACCESSLEVEL_T)
        .await?;

    let variant = result.value().context("AccessLevel 属性没有返回值")?;

    let access_level = variant
        .to_scalar::<ua::Byte>()
        .context("AccessLevel 属性类型错误")?;

    Ok(access_level.value())
}

pub async fn read_user_access_level(client: &AsyncClient, node_id: &ua::NodeId) -> Result<u8> {
    let result = client
        .read_attribute(node_id, ua::AttributeId::USERACCESSLEVEL_T)
        .await?;

    let variant = result.value().context("UserAccessLevel 属性没有返回值")?;

    let level = variant
        .to_scalar::<ua::Byte>()
        .context("UserAccessLevel 类型错误")?;

    Ok(level.value())
}

pub async fn read_value_rank(client: &AsyncClient, node_id: &ua::NodeId) -> Result<i32> {
    let result = client
        .read_attribute(node_id, ua::AttributeId::VALUERANK_T)
        .await?;

    let variant = result.value().context("ValueRank 属性没有返回值")?;

    let rank = variant
        .to_scalar::<ua::Int32>()
        .context("ValueRank 类型错误")?;

    Ok(rank.value())
}
