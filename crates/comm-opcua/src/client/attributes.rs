//! 节点属性读取：DataType / AccessLevel / UserAccessLevel / ValueRank，以及点位元数据。

use anyhow::{Context, Result};
use comm_points::EngineeringRange;
use opcua::types::{
    AttributeId, BrowseDescription, BrowseDirection, DataTypeId, DataValue, EUInformation,
    EnumValueType, NodeClass as UaNodeClass, NodeId, Range, ReadValueId, ReferenceTypeId,
    StructureDefinition, TimestampsToReturn, Variant, VariantScalarTypeId,
};

use crate::client::handle::ClientHandle;
use crate::client::node_ref::NodeRef;
use crate::mapping::variant_to_string;

/// 结构部字段类型（与服务器支持范围一致；枚举字段按 Int32 存储）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StructFieldKind {
    Boolean,
    Int32,
    Int64,
    Double,
    String,
    DoubleArray,
    Int32Array,
    Enum,
    Structure,
    /// 嵌套结构一维数组字段（ValueRank = 1）。
    StructureArray,
}

/// 结构字段元数据（名字 + 字段类型；枚举带取值与标签，嵌套结构带子 schema）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StructFieldMeta {
    pub name: String,
    pub kind: StructFieldKind,
    pub enum_values: Vec<EnumValue>,
    /// 字段 DataType 的 NodeId（枚举字段指向自定义枚举类型节点，结构字段指向子结构类型节点）。
    pub type_id: Option<NodeRef>,
    /// `kind = Structure` 时的嵌套结构 schema。
    pub structure: Option<Box<StructSchema>>,
    /// 是否为可选字段（OPC UA `StructureWithOptionalFields`）。
    pub optional: bool,
}

impl StructFieldMeta {
    #[must_use]
    pub fn enum_label(&self, value: i32) -> Option<&str> {
        self.enum_values
            .iter()
            .find(|entry| entry.value == value)
            .map(|entry| entry.label.as_str())
    }
}

/// 自定义 Structure DataType 的字段结构。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StructSchema {
    pub fields: Vec<StructFieldMeta>,
    /// 结构 DataType 节点本身。
    pub type_id: Option<NodeRef>,
    pub encoding_id: Option<NodeRef>,
}

/// 一个枚举取值（数值 + 展示标签）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EnumValue {
    pub value: i32,
    pub label: String,
}

/// 点位元数据：描述、工程单位、工程量程、用途分类，以及运行期解析出的命名空间索引。
#[derive(Debug, Clone, Default, PartialEq)]
pub struct PointMetadata {
    pub description: Option<String>,
    pub engineering_unit: Option<String>,
    pub engineering_unit_id: Option<i32>,
    /// 标准 `EURange` 属性解析出的工程量程。
    pub engineering_range: Option<EngineeringRange>,
    pub point_kind: Option<String>,
    pub io_type: Option<String>,
    /// 服务端暴露的逐点有效陈旧阈值（毫秒）；未暴露时为 None，由客户端回退本地全局策略。
    pub stale_after_ms: Option<u64>,
    pub enum_values: Option<Vec<EnumValue>>,
    pub struct_schema: Option<StructSchema>,
    pub namespace_index: u16,
}

impl PointMetadata {
    #[must_use]
    pub fn enum_label(&self, value: i32) -> Option<&str> {
        self.enum_values
            .as_ref()?
            .iter()
            .find(|entry| entry.value == value)
            .map(|entry| entry.label.as_str())
    }

    #[must_use]
    pub fn format_value(&self, value: &str) -> String {
        let Some(entries) = &self.enum_values else {
            return value.to_owned();
        };
        let Ok(number) = value.trim().parse::<i32>() else {
            return value.to_owned();
        };
        match entries.iter().find(|entry| entry.value == number) {
            Some(entry) if !entry.label.is_empty() => format!("{} ({value})", entry.label),
            _ => value.to_owned(),
        }
    }
}

/// 读取单个属性；节点级 Bad 状态返回 `Err`。
pub(crate) async fn read_attribute(
    client: &ClientHandle,
    node_id: &NodeId,
    attribute: AttributeId,
) -> Result<DataValue> {
    let results = client
        .session()
        .read(
            &[ReadValueId {
                node_id: node_id.clone(),
                attribute_id: attribute as u32,
                ..Default::default()
            }],
            TimestampsToReturn::Both,
            0.0,
        )
        .await
        .with_context(|| format!("读取节点 {node_id} 属性 {attribute:?} 失败"))?;
    let value = results.into_iter().next().context("Read 未返回结果")?;
    if let Some(status) = value.status
        && status.is_bad()
    {
        anyhow::bail!("读取节点 {node_id} 属性 {attribute:?} 返回 {status}");
    }
    Ok(value)
}

async fn read_scalar_variant(
    client: &ClientHandle,
    node_id: &NodeId,
    attribute: AttributeId,
) -> Result<Variant> {
    read_attribute(client, node_id, attribute)
        .await?
        .value
        .with_context(|| format!("节点 {node_id} 属性 {attribute:?} 为空"))
}

/// 读取 DataType 属性（NodeId）。
pub async fn read_data_type(client: &ClientHandle, node_id: impl Into<NodeRef>) -> Result<NodeRef> {
    let node_id = node_id.into();
    let variant =
        read_scalar_variant(client, node_id.as_ua_node_id(), AttributeId::DataType).await?;
    match variant {
        Variant::NodeId(node) => Ok(NodeRef::from(*node)),
        other => anyhow::bail!("DataType 属性不是 NodeId: {}", variant_to_string(&other)),
    }
}

/// 读取 AccessLevel 位。
pub async fn read_access_level(client: &ClientHandle, node_id: impl Into<NodeRef>) -> Result<u8> {
    let node_id = node_id.into();
    let variant =
        read_scalar_variant(client, node_id.as_ua_node_id(), AttributeId::AccessLevel).await?;
    match variant {
        Variant::Byte(value) => Ok(value),
        other => anyhow::bail!("AccessLevel 属性不是 Byte: {}", variant_to_string(&other)),
    }
}

/// 读取 Historizing 属性（是否记录历史）。
pub async fn read_historizing(client: &ClientHandle, node_id: impl Into<NodeRef>) -> Result<bool> {
    let node_id = node_id.into();
    let variant =
        read_scalar_variant(client, node_id.as_ua_node_id(), AttributeId::Historizing).await?;
    match variant {
        Variant::Boolean(value) => Ok(value),
        other => anyhow::bail!(
            "Historizing 属性不是 Boolean: {}",
            variant_to_string(&other)
        ),
    }
}

/// 读取 UserAccessLevel 位。
pub async fn read_user_access_level(
    client: &ClientHandle,
    node_id: impl Into<NodeRef>,
) -> Result<u8> {
    let node_id = node_id.into();
    let variant = read_scalar_variant(
        client,
        node_id.as_ua_node_id(),
        AttributeId::UserAccessLevel,
    )
    .await?;
    match variant {
        Variant::Byte(value) => Ok(value),
        other => anyhow::bail!(
            "UserAccessLevel 属性不是 Byte: {}",
            variant_to_string(&other)
        ),
    }
}

/// 读取 ValueRank（-1 标量，1 一维数组）。
pub async fn read_value_rank(client: &ClientHandle, node_id: impl Into<NodeRef>) -> Result<i32> {
    let node_id = node_id.into();
    let variant =
        read_scalar_variant(client, node_id.as_ua_node_id(), AttributeId::ValueRank).await?;
    match variant {
        Variant::Int32(value) => Ok(value),
        other => anyhow::bail!("ValueRank 属性不是 Int32: {}", variant_to_string(&other)),
    }
}

/// 读取节点 DisplayName / BrowseName 文本。
pub async fn read_node_name(client: &ClientHandle, node_id: &NodeId) -> Option<String> {
    let value = read_attribute(client, node_id, AttributeId::DisplayName)
        .await
        .ok()?;
    let text = variant_to_string(value.value.as_ref()?);
    (!text.is_empty()).then_some(text)
}

/// 读取标准 HasProperty 子节点并解析点位元数据。
pub async fn read_point_metadata(
    client: &ClientHandle,
    node_id: impl Into<NodeRef>,
) -> Result<PointMetadata> {
    let node_id = node_id.into();
    let data_type = read_data_type(client, &node_id).await.ok();
    read_point_metadata_with_data_type(client, &node_id, data_type.as_ref()).await
}

pub async fn read_point_metadata_with_data_type(
    client: &ClientHandle,
    node_id: impl Into<NodeRef>,
    data_type: Option<&NodeRef>,
) -> Result<PointMetadata> {
    let node_id = node_id.into();
    let mut metadata = PointMetadata {
        namespace_index: node_id.namespace_index(),
        ..Default::default()
    };
    if let Some(data_type) = data_type {
        metadata.enum_values = read_enum_values(client, data_type).await.ok().flatten();
        metadata.struct_schema = read_struct_schema(client, data_type).await.ok().flatten();
        if let Some(schema) = metadata.struct_schema.as_ref()
            && let Err(error) = crate::structure::install_schema_loader(client, schema)
        {
            tracing::warn!(%error, "安装结构类型动态加载器失败");
        }
    }
    let description = BrowseDescription {
        node_id: node_id.to_ua_node_id(),
        browse_direction: BrowseDirection::Forward,
        reference_type_id: ReferenceTypeId::HasProperty.into(),
        include_subtypes: true,
        node_class_mask: 0,
        result_mask: 0x3f,
    };
    let Ok(results) = client.session().browse(&[description], 0, None).await else {
        return Ok(metadata);
    };
    let references = results
        .first()
        .and_then(|result| result.references.as_ref())
        .cloned()
        .unwrap_or_default();
    // 元数据属性节点一次性批量 Read，避免逐属性串行 RTT（万级点位浏览时尤其明显）。
    let matched: Vec<(String, NodeId)> = references
        .into_iter()
        .filter_map(|reference| {
            let property_name = reference.browse_name.name.to_string();
            let known = matches!(
                property_name.as_str(),
                "Description" | "EngineeringUnits" | "EURange" | "PointKind" | "IoType"
            ) || property_name == crate::PROPERTY_STALE_AFTER_MS;
            known.then_some((property_name, reference.node_id.node_id))
        })
        .collect();
    if matched.is_empty() {
        return Ok(metadata);
    }
    let read_ids: Vec<ReadValueId> = matched
        .iter()
        .map(|(_, property_node_id)| ReadValueId {
            node_id: property_node_id.clone(),
            attribute_id: AttributeId::Value as u32,
            ..Default::default()
        })
        .collect();
    let Ok(values) = client
        .session()
        .read(&read_ids, TimestampsToReturn::Both, 0.0)
        .await
    else {
        return Ok(metadata);
    };
    for ((property_name, _), value) in matched.into_iter().zip(values) {
        if value.status.is_some_and(|status| status.is_bad()) {
            continue;
        }
        let Some(variant) = value.value else { continue };
        match property_name.as_str() {
            "Description" => metadata.description = Some(variant_to_string(&variant)),
            "EngineeringUnits" => {
                if let Variant::ExtensionObject(object) = &variant
                    && let Some(info) = object.inner_as::<EUInformation>()
                {
                    metadata.engineering_unit = Some(info.display_name.text.to_string());
                    metadata.engineering_unit_id = Some(info.unit_id);
                } else {
                    metadata.engineering_unit = Some(variant_to_string(&variant));
                }
            }
            "EURange" => {
                if let Variant::ExtensionObject(object) = &variant
                    && let Some(range) = object.inner_as::<Range>()
                {
                    let value = EngineeringRange::new(range.low, range.high);
                    if value.is_valid() {
                        metadata.engineering_range = Some(value);
                    }
                }
            }
            "PointKind" => metadata.point_kind = Some(variant_to_string(&variant)),
            "IoType" => metadata.io_type = Some(variant_to_string(&variant)),
            name if name == crate::PROPERTY_STALE_AFTER_MS => {
                metadata.stale_after_ms = stale_after_ms_from_variant(&variant);
            }
            _ => {}
        }
    }
    Ok(metadata)
}

/// 解析服务端 `StaleAfterMs` 属性（标准输出为 `UInt64`，兼容常见整数变体）。
fn stale_after_ms_from_variant(variant: &Variant) -> Option<u64> {
    match variant {
        Variant::UInt64(value) => Some(*value),
        Variant::UInt32(value) => Some(u64::from(*value)),
        Variant::Int64(value) => u64::try_from(*value).ok(),
        Variant::Int32(value) => u64::try_from(*value).ok(),
        _ => None,
    }
}

/// 读取自定义枚举 DataType 的取值与标签。
///
/// 优先 `EnumValues`（支持任意 Int32 取值）；仅提供 `EnumStrings` 的服务端按
/// 下标映射为枚举值。ns0 内置类型直接跳过。
pub async fn read_enum_values(
    client: &ClientHandle,
    data_type: &NodeRef,
) -> Result<Option<Vec<EnumValue>>> {
    if data_type.namespace_index() == 0 {
        return Ok(None);
    }
    let description = BrowseDescription {
        node_id: data_type.to_ua_node_id(),
        browse_direction: BrowseDirection::Forward,
        reference_type_id: ReferenceTypeId::HasProperty.into(),
        include_subtypes: true,
        node_class_mask: 0,
        result_mask: 0x3f,
    };
    let results = client
        .session()
        .browse(&[description], 0, None)
        .await
        .context("Browse 枚举 DataType 子属性失败")?;
    let references = results
        .first()
        .and_then(|result| result.references.as_ref())
        .cloned()
        .unwrap_or_default();
    let child_id = |name: &str| {
        references
            .iter()
            .find(|reference| reference.browse_name.name.as_ref() == name)
            .map(|reference| reference.node_id.node_id.clone())
    };

    if let Some(property_id) = child_id("EnumValues") {
        let value = read_attribute(client, &property_id, AttributeId::Value).await?;
        if let Some(entries) = value.value.as_ref().and_then(enum_values_from_variant)
            && !entries.is_empty()
        {
            return Ok(Some(entries));
        }
    }
    if let Some(property_id) = child_id("EnumStrings") {
        let value = read_attribute(client, &property_id, AttributeId::Value).await?;
        if let Some(entries) = value.value.as_ref().and_then(enum_strings_from_variant) {
            return Ok(Some(entries));
        }
    }
    Ok(None)
}

fn enum_values_from_variant(variant: &Variant) -> Option<Vec<EnumValue>> {
    let Variant::Array(array) = variant else {
        return None;
    };
    if array.value_type != VariantScalarTypeId::ExtensionObject {
        return None;
    }
    let mut values = Vec::with_capacity(array.values.len());
    for item in &array.values {
        let Variant::ExtensionObject(object) = item else {
            return None;
        };
        let entry = object.inner_as::<EnumValueType>()?;
        let value = i32::try_from(entry.value).ok()?;
        values.push(EnumValue {
            value,
            label: entry.display_name.text.to_string(),
        });
    }
    Some(values)
}

fn enum_strings_from_variant(variant: &Variant) -> Option<Vec<EnumValue>> {
    let Variant::Array(array) = variant else {
        return None;
    };
    if array.value_type != VariantScalarTypeId::LocalizedText {
        return None;
    }
    let mut values = Vec::with_capacity(array.values.len());
    for (index, item) in array.values.iter().enumerate() {
        let Variant::LocalizedText(text) = item else {
            return None;
        };
        let value = i32::try_from(index).ok()?;
        values.push(EnumValue {
            value,
            label: text.text.to_string(),
        });
    }
    Some(values)
}

/// 读取自定义 Structure DataType 的字段定义与默认二进制编码节点。
///
/// 支持 Double/Int32 一维数组字段与嵌套自定义结构字段；非结构类型
/// （`DataTypeDefinition` 不是 `StructureDefinition`，或含未知字段类型、非一维数组、
/// 循环引用）返回 `Ok(None)`；ns0 内置类型直接跳过。
pub async fn read_struct_schema(
    client: &ClientHandle,
    data_type: &NodeRef,
) -> Result<Option<StructSchema>> {
    if data_type.namespace_index() == 0 {
        return Ok(None);
    }
    let visiting = std::collections::HashSet::new();
    read_struct_schema_inner(client, data_type, &visiting, 0).await
}

async fn read_struct_schema_inner(
    client: &ClientHandle,
    data_type: &NodeRef,
    visiting: &std::collections::HashSet<NodeId>,
    depth: usize,
) -> Result<Option<StructSchema>> {
    if data_type.namespace_index() == 0 || depth > 16 {
        return Ok(None);
    }
    let node_id = data_type.as_ua_node_id().clone();
    if visiting.contains(&node_id) {
        return Ok(None);
    }
    let mut next_visiting = visiting.clone();
    next_visiting.insert(node_id);

    let value = read_attribute(
        client,
        data_type.as_ua_node_id(),
        AttributeId::DataTypeDefinition,
    )
    .await?;
    let Some(Variant::ExtensionObject(object)) = value.value.as_ref() else {
        return Ok(None);
    };
    let Some(definition) = object.inner_as::<StructureDefinition>() else {
        return Ok(None);
    };
    let Some(definition_fields) = definition.fields.as_ref() else {
        return Ok(None);
    };
    let mut fields = Vec::with_capacity(definition_fields.len());
    for field in definition_fields {
        if !matches!(field.value_rank, -1 | 1) {
            return Ok(None);
        }
        let (kind, enum_values, structure) = if field.value_rank == 1 {
            if field.data_type == DataTypeId::Double {
                (StructFieldKind::DoubleArray, Vec::new(), None)
            } else if field.data_type == DataTypeId::Int32 {
                (StructFieldKind::Int32Array, Vec::new(), None)
            } else if field.data_type.namespace != 0 {
                let field_type = NodeRef::from(field.data_type.clone());
                if read_enum_values(client, &field_type).await?.is_some() {
                    return Ok(None);
                }
                match Box::pin(read_struct_schema_inner(
                    client,
                    &field_type,
                    &next_visiting,
                    depth + 1,
                ))
                .await?
                {
                    Some(nested) => (
                        StructFieldKind::StructureArray,
                        Vec::new(),
                        Some(Box::new(nested)),
                    ),
                    None => return Ok(None),
                }
            } else {
                return Ok(None);
            }
        } else if field.data_type == DataTypeId::Boolean {
            (StructFieldKind::Boolean, Vec::new(), None)
        } else if field.data_type == DataTypeId::Int32 {
            (StructFieldKind::Int32, Vec::new(), None)
        } else if field.data_type == DataTypeId::Int64 {
            (StructFieldKind::Int64, Vec::new(), None)
        } else if field.data_type == DataTypeId::Double {
            (StructFieldKind::Double, Vec::new(), None)
        } else if field.data_type == DataTypeId::String {
            (StructFieldKind::String, Vec::new(), None)
        } else if field.data_type.namespace != 0 {
            let field_type = NodeRef::from(field.data_type.clone());
            match read_enum_values(client, &field_type).await? {
                Some(values) => (StructFieldKind::Enum, values, None),
                None => {
                    match Box::pin(read_struct_schema_inner(
                        client,
                        &field_type,
                        &next_visiting,
                        depth + 1,
                    ))
                    .await?
                    {
                        Some(nested) => (
                            StructFieldKind::Structure,
                            Vec::new(),
                            Some(Box::new(nested)),
                        ),
                        None => return Ok(None),
                    }
                }
            }
        } else {
            return Ok(None);
        };
        let name = field.name.as_ref();
        if name.is_empty() {
            return Ok(None);
        }
        fields.push(StructFieldMeta {
            name: name.to_owned(),
            kind,
            enum_values,
            type_id: Some(NodeRef::from(field.data_type.clone())),
            structure,
            optional: field.is_optional,
        });
    }
    if fields.is_empty() {
        return Ok(None);
    }

    // 默认二进制编码节点：DataType --HasEncoding--> Encoding。
    let description = BrowseDescription {
        node_id: data_type.to_ua_node_id(),
        browse_direction: BrowseDirection::Forward,
        reference_type_id: ReferenceTypeId::HasEncoding.into(),
        include_subtypes: true,
        node_class_mask: 0,
        result_mask: 0x3f,
    };
    let results = client
        .session()
        .browse(&[description], 0, None)
        .await
        .context("Browse 结构 DataType 编码节点失败")?;
    let encoding_id = results
        .first()
        .and_then(|result| result.references.as_ref())
        .and_then(|references| references.first())
        .map(|reference| NodeRef::from(reference.node_id.node_id.clone()));
    Ok(Some(StructSchema {
        fields,
        type_id: Some(data_type.clone()),
        encoding_id,
    }))
}

/// 供 UI 展示的节点类别映射辅助。
#[must_use]
pub fn node_class_is_variable(class: UaNodeClass) -> bool {
    matches!(class, UaNodeClass::Variable)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_stale_after_ms_integer_variants() {
        assert_eq!(
            stale_after_ms_from_variant(&Variant::UInt64(1_500)),
            Some(1_500)
        );
        assert_eq!(
            stale_after_ms_from_variant(&Variant::UInt32(250)),
            Some(250)
        );
        assert_eq!(
            stale_after_ms_from_variant(&Variant::Int64(60_000)),
            Some(60_000)
        );
        assert_eq!(stale_after_ms_from_variant(&Variant::Int64(-1)), None);
        assert_eq!(
            stale_after_ms_from_variant(&Variant::String("invalid".into())),
            None
        );
    }

    #[test]
    fn decodes_enum_values_and_enum_strings_arrays() {
        let entries = vec![
            EnumValueType {
                value: 0,
                display_name: opcua::types::LocalizedText::new("zh-CN", "Idle"),
                description: opcua::types::LocalizedText::new("zh-CN", "Idle"),
            },
            EnumValueType {
                value: 10,
                display_name: opcua::types::LocalizedText::new("zh-CN", "运行"),
                description: opcua::types::LocalizedText::new("zh-CN", "运行"),
            },
        ];
        let variant = Variant::from(entries);
        assert_eq!(
            enum_values_from_variant(&variant),
            Some(vec![
                EnumValue {
                    value: 0,
                    label: "Idle".to_owned()
                },
                EnumValue {
                    value: 10,
                    label: "运行".to_owned()
                }
            ])
        );
        let strings = vec![
            opcua::types::LocalizedText::new("zh-CN", "关闭"),
            opcua::types::LocalizedText::new("zh-CN", "开启"),
        ];
        let variant = Variant::from(strings);
        assert_eq!(
            enum_strings_from_variant(&variant),
            Some(vec![
                EnumValue {
                    value: 0,
                    label: "关闭".to_owned()
                },
                EnumValue {
                    value: 1,
                    label: "开启".to_owned()
                }
            ])
        );
    }
}
