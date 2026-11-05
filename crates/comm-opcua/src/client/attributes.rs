//! 节点属性读取：DataType / AccessLevel / UserAccessLevel / ValueRank。

use anyhow::{Context, Result};
use open62541::{AsyncClient, ua};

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
