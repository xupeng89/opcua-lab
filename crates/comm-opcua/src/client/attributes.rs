//! 节点属性读取：DataType / AccessLevel / UserAccessLevel / ValueRank，以及点位元数据。

use anyhow::{Context, Result};
use open62541::ua;
use open62541_sys::UA_NS0ID_HASPROPERTY;

use crate::client::handle::ClientHandle;
use crate::client::node_ref::NodeRef;
use crate::common::conversion::variant_to_string;

/// 结构部字段的标量类型（与服务器支持范围一致；枚举字段按 Int32 存储，写入接受变体标签或整数）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StructFieldKind {
    Boolean,
    Int32,
    Int64,
    Double,
    String,
    Enum,
}

/// 结构字段元数据（名字 + 标量类型；枚举字段附带取值与标签）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StructFieldMeta {
    pub name: String,
    pub kind: StructFieldKind,
    /// 枚举字段的取值与标签；非枚举字段为空。
    pub enum_values: Vec<EnumValue>,
}

impl StructFieldMeta {
    /// 枚举标签查询：按枚举数值找标签。
    #[must_use]
    pub fn enum_label(&self, value: i32) -> Option<&str> {
        self.enum_values
            .iter()
            .find(|entry| entry.value == value)
            .map(|entry| entry.label.as_str())
    }
}

/// 自定义 Structure DataType 的字段结构（来自服务器 `DataTypeDefinition` 属性）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StructSchema {
    pub fields: Vec<StructFieldMeta>,
    /// 默认二进制编码节点（`HasEncoding`）；写入时作为 ExtensionObject 的 typeId。
    pub encoding_id: Option<NodeRef>,
}

/// 一个枚举取值（数值 + 展示标签），来自自定义枚举 DataType 的 `EnumValues`/`EnumStrings`。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EnumValue {
    pub value: i32,
    pub label: String,
}

/// 点位元数据：描述、工程单位、用途分类，以及运行期解析出的命名空间索引。
///
/// `namespace_index` 永远从服务端 `NamespaceArray`（按 URI）解析得到，配置里不存。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PointMetadata {
    pub description: Option<String>,
    /// 工程单位显示名（EUInformation 的 DisplayName，或旧式字符串属性的值）。
    pub engineering_unit: Option<String>,
    /// EUInformation 的 UNECE 单位码；未指定（0）或旧式字符串属性时为 `None`。
    pub engineering_unit_id: Option<i32>,
    pub point_kind: Option<String>,
    /// 工业信号类型（`AI` / `AO` / `DI` / `DO`）；未配置该属性的点位与对象为 `None`。
    pub io_type: Option<String>,
    /// 枚举取值与标签（自定义枚举 DataType 的 `EnumValues` / `EnumStrings`）；非枚举点位为 `None`。
    pub enum_values: Option<Vec<EnumValue>>,
    /// 结构字段定义（自定义 Structure DataType）；非结构点位为 `None`。
    pub struct_schema: Option<StructSchema>,
    pub namespace_index: u16,
}

impl PointMetadata {
    /// 枚举标签查询：按枚举数值找标签。
    #[must_use]
    pub fn enum_label(&self, value: i32) -> Option<&str> {
        self.enum_values
            .as_ref()?
            .iter()
            .find(|entry| entry.value == value)
            .map(|entry| entry.label.as_str())
    }

    /// 格式化一个读到的 Variant：结构点解码为 JSON，其余走通用文本格式。
    #[cfg(test)]
    #[must_use]
    pub(crate) fn format_variant(&self, variant: &ua::Variant) -> String {
        if let Some(schema) = &self.struct_schema
            && let Some(json) = super::structure::decode_structure_variant(variant, schema)
        {
            return json;
        }
        variant_to_string(variant)
    }

    /// 把点位数值文本按枚举标签格式化，例如 `10` → `警告 (10)`；非枚举点位原样返回。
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

/// 读节点的元数据属性（标准 `HasProperty` 子节点）。
///
/// 属性缺失不算错误（其他厂商 Server 可能没有），统一降级为 `None`。
pub async fn read_point_metadata(
    client: &ClientHandle,
    node_id: impl Into<NodeRef>,
) -> Result<PointMetadata> {
    let node_id = node_id.into();
    // 对象节点没有 DataType 属性：读取失败按“非变量”处理，不影响对象元数据。
    let data_type = read_data_type(client, &node_id).await.ok();
    read_point_metadata_with_data_type(client, &node_id, data_type.as_ref()).await
}

/// 同 [`read_point_metadata`]，但复用调用方已经读到的 DataType，避免重复读取。
pub async fn read_point_metadata_with_data_type(
    client: &ClientHandle,
    node_id: impl Into<NodeRef>,
    data_type: Option<&NodeRef>,
) -> Result<PointMetadata> {
    let node_id = node_id.into();
    let mut metadata = PointMetadata {
        namespace_index: node_id.namespace_index(),
        ..PointMetadata::default()
    };

    let browse = ua::BrowseDescription::default()
        .with_node_id(node_id.as_ua_node_id())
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

        match bare_name.as_str() {
            crate::PROPERTY_DESCRIPTION => metadata.description = Some(variant_to_string(variant)),
            crate::PROPERTY_ENGINEERING_UNITS => {
                let (name, unit_id) = parse_engineering_units(variant);
                metadata.engineering_unit = name;
                metadata.engineering_unit_id = unit_id;
            }
            crate::PROPERTY_POINT_KIND => metadata.point_kind = Some(variant_to_string(variant)),
            crate::PROPERTY_IO_TYPE => metadata.io_type = Some(variant_to_string(variant)),
            _ => {}
        }
    }

    // 自定义枚举 DataType：读 EnumValues / EnumStrings 属性，供展示与写入解析使用。
    // 自定义 Structure DataType：读 DataTypeDefinition 属性与二进制编码节点。
    if let Some(data_type) = data_type
        && data_type.namespace_index() != 0
    {
        metadata.enum_values = read_enum_values(client, data_type).await.ok().flatten();
        metadata.struct_schema = read_struct_schema(client, data_type).await.ok().flatten();
    }

    Ok(metadata)
}

/// 读取自定义 Structure DataType 的字段定义与默认二进制编码节点。
///
/// 非结构类型（DataTypeDefinition 不是 StructureDefinition，或字段不在支持的标量范围）
/// 返回 `Ok(None)`；ns0 内置类型直接跳过。
pub async fn read_struct_schema(
    client: &ClientHandle,
    type_node_id: impl Into<NodeRef>,
) -> Result<Option<StructSchema>> {
    let type_node_id = type_node_id.into();
    if type_node_id.namespace_index() == 0 {
        return Ok(None);
    }
    let definition = client
        .raw()
        .read_attribute(
            type_node_id.as_ua_node_id(),
            &ua::AttributeId::DATATYPEDEFINITION,
        )
        .await?;
    let Some(variant) = definition.value() else {
        return Ok(None);
    };
    let Some(definition) = variant.to_scalar::<ua::StructureDefinition>() else {
        return Ok(None);
    };
    let mut fields = Vec::new();
    for field in definition.cloned_fields() {
        if field.value_rank() != -1 {
            return Ok(None);
        }
        let data_type = field.data_type();
        let (kind, enum_values) = match data_type.as_ns0() {
            Some(open62541_sys::UA_NS0ID_BOOLEAN) => (StructFieldKind::Boolean, Vec::new()),
            Some(open62541_sys::UA_NS0ID_INT32) => (StructFieldKind::Int32, Vec::new()),
            Some(open62541_sys::UA_NS0ID_INT64) => (StructFieldKind::Int64, Vec::new()),
            Some(open62541_sys::UA_NS0ID_DOUBLE) => (StructFieldKind::Double, Vec::new()),
            Some(open62541_sys::UA_NS0ID_STRING) => (StructFieldKind::String, Vec::new()),
            _ if data_type.namespace_index() != 0 => {
                match read_enum_values(client, data_type).await? {
                    Some(values) => (StructFieldKind::Enum, values),
                    None => return Ok(None),
                }
            }
            _ => return Ok(None),
        };
        let Some(name) = field.name().as_str() else {
            return Ok(None);
        };
        fields.push(StructFieldMeta {
            name: name.to_owned(),
            kind,
            enum_values,
        });
    }
    if fields.is_empty() {
        return Ok(None);
    }

    // 默认二进制编码节点：DataType --HasEncoding--> Encoding。
    let browse = ua::BrowseDescription::default()
        .with_node_id(type_node_id.as_ua_node_id())
        .with_reference_type_id(&ua::NodeId::ns0(open62541_sys::UA_NS0ID_HASENCODING));
    let (references, _) = client.browse(&browse).await?;
    let encoding_id = references
        .first()
        .map(|reference| NodeRef::from(reference.node_id().node_id().clone()));

    Ok(Some(StructSchema {
        fields,
        encoding_id,
    }))
}

/// 读取自定义枚举 DataType 的取值与标签。
///
/// 优先 `EnumValues`（支持任意 int32 取值）；老服务端只有 `EnumStrings` 时按
/// 下标映射为枚举值。非枚举类型返回 `Ok(None)`；ns0 内置类型直接跳过。
pub async fn read_enum_values(
    client: &ClientHandle,
    type_node_id: impl Into<NodeRef>,
) -> Result<Option<Vec<EnumValue>>> {
    let type_node_id = type_node_id.into();
    if type_node_id.namespace_index() == 0 {
        return Ok(None);
    }

    let browse = ua::BrowseDescription::default()
        .with_node_id(type_node_id.as_ua_node_id())
        .with_reference_type_id(&ua::NodeId::ns0(UA_NS0ID_HASPROPERTY))
        .with_include_subtypes(true);

    let (references, _) = client.browse(&browse).await?;
    let child_id = |name: &str| {
        references
            .iter()
            .find(|reference| reference.browse_name().name().to_string() == name)
            .map(|reference| reference.node_id().node_id().clone())
    };

    if let Some(node_id) = child_id("EnumValues") {
        let value = client.read_value(&node_id).await?;
        if let Some(entries) = value
            .value()
            .and_then(|variant| variant.to_array::<ua::EnumValueType>())
        {
            let values = entries
                .iter()
                .filter_map(|entry| {
                    let value = i32::try_from(entry.value()).ok()?;
                    let label = entry
                        .display_name()
                        .text()
                        .as_str()
                        .unwrap_or_default()
                        .to_owned();
                    Some(EnumValue { value, label })
                })
                .collect::<Vec<_>>();
            if !values.is_empty() {
                return Ok(Some(values));
            }
        }
    }

    if let Some(node_id) = child_id("EnumStrings") {
        let value = client.read_value(&node_id).await?;
        if let Some(labels) = value
            .value()
            .and_then(|variant| variant.to_array::<ua::LocalizedText>())
        {
            return Ok(Some(
                labels
                    .iter()
                    .enumerate()
                    .filter_map(|(index, text)| {
                        let value = i32::try_from(index).ok()?;
                        let label = text.text().as_str().unwrap_or_default().to_owned();
                        Some(EnumValue { value, label })
                    })
                    .collect(),
            ));
        }
    }

    Ok(None)
}

/// 解析 `EngineeringUnits` 属性值：新服务端为 EUInformation，旧服务端/其他厂商可能是字符串。
///
/// 返回 `(显示名, UNECE 单位码)`；`unitId = 0` 视为未指定，不向上暴露。
fn parse_engineering_units(variant: &ua::Variant) -> (Option<String>, Option<i32>) {
    if let Some(info) = variant.to_scalar::<ua::EUInformation>() {
        let display = info
            .display_name()
            .text()
            .as_str()
            .unwrap_or_default()
            .trim()
            .to_owned();
        let name = (!display.is_empty()).then_some(display);
        let unit_id = info.unit_id().value();
        return (name, (unit_id > 0).then_some(unit_id));
    }
    (Some(variant_to_string(variant)), None)
}

pub async fn read_data_type(client: &ClientHandle, node_id: impl Into<NodeRef>) -> Result<NodeRef> {
    let node_id = node_id.into();
    let result = client
        .raw()
        .read_attribute(node_id.as_ua_node_id(), ua::AttributeId::DATATYPE_T)
        .await?;

    let variant = result.value().context("DataType 属性没有返回值")?;

    let data_type = variant
        .to_scalar::<ua::NodeId>()
        .context("DataType 属性不是 NodeId 类型")?;

    Ok(NodeRef::from(data_type.clone()))
}

pub async fn read_access_level(client: &ClientHandle, node_id: impl Into<NodeRef>) -> Result<u8> {
    let node_id = node_id.into();
    let result = client
        .raw()
        .read_attribute(node_id.as_ua_node_id(), ua::AttributeId::ACCESSLEVEL_T)
        .await?;

    let variant = result.value().context("AccessLevel 属性没有返回值")?;

    let access_level = variant
        .to_scalar::<ua::Byte>()
        .context("AccessLevel 属性类型错误")?;

    Ok(access_level.value())
}

pub async fn read_user_access_level(
    client: &ClientHandle,
    node_id: impl Into<NodeRef>,
) -> Result<u8> {
    let node_id = node_id.into();
    let result = client
        .raw()
        .read_attribute(node_id.as_ua_node_id(), ua::AttributeId::USERACCESSLEVEL_T)
        .await?;

    let variant = result.value().context("UserAccessLevel 属性没有返回值")?;

    let level = variant
        .to_scalar::<ua::Byte>()
        .context("UserAccessLevel 类型错误")?;

    Ok(level.value())
}

pub async fn read_value_rank(client: &ClientHandle, node_id: impl Into<NodeRef>) -> Result<i32> {
    let node_id = node_id.into();
    let result = client
        .raw()
        .read_attribute(node_id.as_ua_node_id(), ua::AttributeId::VALUERANK_T)
        .await?;

    let variant = result.value().context("ValueRank 属性没有返回值")?;

    let rank = variant
        .to_scalar::<ua::Int32>()
        .context("ValueRank 类型错误")?;

    Ok(rank.value())
}

#[cfg(test)]
mod tests {
    use super::parse_engineering_units;
    use open62541::ua;

    #[test]
    fn engineering_units_parses_eu_information() {
        let info = ua::EUInformation::new(
            crate::ENGINEERING_UNIT_NAMESPACE_URI,
            4408652,
            "°C",
            "degree Celsius",
        )
        .unwrap();
        let (name, unit_id) = parse_engineering_units(&ua::Variant::scalar(info));
        assert_eq!(name.as_deref(), Some("°C"));
        assert_eq!(unit_id, Some(4408652));
    }

    #[test]
    fn engineering_units_ignores_zero_unit_id() {
        let info = ua::EUInformation::new("", 0, "自定义单位", "自定义单位").unwrap();
        let (name, unit_id) = parse_engineering_units(&ua::Variant::scalar(info));
        assert_eq!(name.as_deref(), Some("自定义单位"));
        assert_eq!(unit_id, None, "unitId = 0 表示未指定单位码");
    }

    #[test]
    fn engineering_units_accepts_legacy_string_property() {
        let variant = ua::Variant::scalar(ua::String::new("bar").unwrap());
        let (name, unit_id) = parse_engineering_units(&variant);
        assert_eq!(name.as_deref(), Some("bar"));
        assert_eq!(unit_id, None);
    }

    #[test]
    fn enum_labels_format_numeric_values() {
        let metadata = crate::client::PointMetadata {
            enum_values: Some(vec![
                crate::client::EnumValue {
                    value: 0,
                    label: "Idle".into(),
                },
                crate::client::EnumValue {
                    value: 10,
                    label: "警告".into(),
                },
            ]),
            ..Default::default()
        };
        assert_eq!(metadata.format_value("0"), "Idle (0)");
        assert_eq!(metadata.format_value("10"), "警告 (10)");
        assert_eq!(metadata.format_value("5"), "5", "未定义值保持原样");
        assert_eq!(
            metadata.format_value("running"),
            "running",
            "非数值保持原样"
        );
        assert_eq!(metadata.enum_label(10), Some("警告"));
        assert_eq!(metadata.enum_label(5), None);

        let plain = crate::client::PointMetadata::default();
        assert_eq!(plain.format_value("10"), "10", "非枚举点位不改写");
    }
}
