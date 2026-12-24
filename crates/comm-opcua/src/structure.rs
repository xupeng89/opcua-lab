//! 自定义结构值编解码：把业务 `StructureValue` 与 async-opcua
//! `DynamicStructure` / `DataTypeTree` 互转。
//!
//! 客户端通过 `Session::add_type_loader` 安装动态类型加载器，服务端通过
//! `ServerHandle::info().add_type_loader` 安装，保证 ExtensionObject 中的结构体
//! 按 `StructureDefinition` 字段顺序编码/解码，而不是退化为原始字节。

use std::{collections::HashMap, sync::Arc};

use anyhow::{Context, Result, bail};
use comm_core::{PointValue, StructureField, StructureFieldValue, StructureValue};
use opcua::types::{
    DataTypeId, ExtensionObject, NodeId, StructureType, Variant, VariantScalarTypeId,
    custom::{
        DataTypeTree, DynamicStructure, DynamicTypeLoader, EncodingIds, ParentIds,
        ParsedStructureField, StructTypeInfo, TypeInfo,
    },
};
use serde_json::{Map, Value};

use crate::client::ClientHandle;
use crate::client::attributes::{StructFieldKind, StructFieldMeta, StructSchema};

/// 按一份 `StructSchema` 编译出的动态结构编解码器。
#[derive(Debug)]
pub(crate) struct CompiledStruct {
    schema: StructSchema,
    type_tree: Arc<DataTypeTree>,
    type_def: Arc<StructTypeInfo>,
}

impl CompiledStruct {
    /// 从结构 schema 构造 `DataTypeTree` 与 `StructTypeInfo`。
    pub(crate) fn from_schema(schema: &StructSchema) -> Result<Self> {
        let type_id = schema
            .type_id
            .as_ref()
            .map(|node| node.as_ua_node_id().clone())
            .context("结构 schema 缺少 DataType NodeId")?;
        let encoding_id = schema
            .encoding_id
            .as_ref()
            .map(|node| node.as_ua_node_id().clone())
            .context("结构 schema 缺少默认二进制编码 NodeId")?;

        let mut parent_ids = ParentIds::new();
        parent_ids.add_type(type_id.clone(), NodeId::from(DataTypeId::Structure));

        let mut fields = Vec::with_capacity(schema.fields.len());
        let mut index_by_name = HashMap::with_capacity(schema.fields.len());
        for (index, field) in schema.fields.iter().enumerate() {
            let field_type_id = field
                .type_id
                .as_ref()
                .map(|node| node.as_ua_node_id().clone())
                .unwrap_or_else(|| builtin_field_type(field.kind));
            if field.kind == StructFieldKind::Enum {
                parent_ids.add_type(field_type_id.clone(), NodeId::from(DataTypeId::Enumeration));
            }
            let scalar_type = scalar_type_for(field.kind);
            fields.push(ParsedStructureField {
                name: field.name.clone(),
                type_id: field_type_id,
                value_rank: -1,
                array_dimensions: None,
                is_optional: false,
                scalar_type,
            });
            index_by_name.insert(field.name.clone(), index);
        }

        let type_def = Arc::new(StructTypeInfo {
            structure_type: StructureType::Structure,
            fields,
            index_by_name,
            encoding_ids: EncodingIds {
                binary_id: encoding_id,
                json_id: NodeId::null(),
                xml_id: NodeId::null(),
            },
            is_abstract: false,
            node_id: type_id.clone(),
            name: "CustomStruct".to_owned(),
        });
        let mut type_tree = DataTypeTree::new(parent_ids);
        type_tree.add_type(type_id, TypeInfo::Struct(type_def.clone()));
        Ok(Self {
            schema: schema.clone(),
            type_tree: Arc::new(type_tree),
            type_def,
        })
    }

    pub(crate) fn type_tree(&self) -> Arc<DataTypeTree> {
        Arc::clone(&self.type_tree)
    }

    pub(crate) fn encoding_id(&self) -> &NodeId {
        &self.type_def.encoding_ids.binary_id
    }

    /// 将业务结构值编码为带 `DynamicStructure` 的 `Variant::ExtensionObject`。
    pub(crate) fn encode_variant(&self, structure: &StructureValue) -> Result<Variant> {
        let mut values = Vec::with_capacity(self.schema.fields.len());
        for field in &self.schema.fields {
            let value = structure
                .field(&field.name)
                .with_context(|| format!("结构值缺少字段 {}", field.name))?;
            values.push(field_value_to_variant(field.kind, value)?);
        }
        let dynamic =
            DynamicStructure::new_struct(self.type_def.clone(), self.type_tree.clone(), values)
                .map_err(|error| anyhow::anyhow!("构造结构值失败: {error}"))?;
        Ok(Variant::ExtensionObject(ExtensionObject::from_message(
            dynamic,
        )))
    }

    /// 从客户端解码后的 `ExtensionObject` 还原业务结构值。
    pub(crate) fn decode_point_value(&self, variant: &Variant) -> Option<PointValue> {
        let Variant::ExtensionObject(object) = variant else {
            return None;
        };
        let dynamic = object.inner_as::<DynamicStructure>()?;
        let values = dynamic.values();
        if values.len() != self.schema.fields.len() {
            return None;
        }
        let mut fields = Vec::with_capacity(self.schema.fields.len());
        for (field, value) in self.schema.fields.iter().zip(values) {
            fields.push(StructureField {
                name: field.name.clone(),
                value: variant_to_field_value(field.kind, value)?,
            });
        }
        Some(PointValue::Structure(StructureValue { fields }))
    }

    /// 在已解码结构值上替换单个字段，产生新的 ExtensionObject 写入值。
    pub(crate) fn replace_field(
        &self,
        current: &DynamicStructure,
        field: &str,
        value: Variant,
    ) -> Result<Variant> {
        let index = self
            .schema
            .fields
            .iter()
            .position(|meta| meta.name == field)
            .with_context(|| format!("结构类型没有字段 {field}"))?;
        let mut values = current.values().to_vec();
        if values.len() != self.schema.fields.len() {
            bail!("结构值字段数量与 schema 不一致");
        }
        values[index] = value;
        let dynamic =
            DynamicStructure::new_struct(self.type_def.clone(), self.type_tree.clone(), values)
                .map_err(|error| anyhow::anyhow!("构造结构值失败: {error}"))?;
        Ok(Variant::ExtensionObject(ExtensionObject::from_message(
            dynamic,
        )))
    }

    /// 按 schema 解析整值 JSON 输入（`{"Field": value, ...}`）。
    pub(crate) fn parse_json_variant(&self, input: &str) -> Result<Variant> {
        let parsed: Value =
            serde_json::from_str(input).context("结构整值必须是 JSON 对象，例如 {\"Gain\":1.0}")?;
        let Value::Object(map) = parsed else {
            bail!("结构整值必须是 JSON 对象");
        };
        for key in map.keys() {
            if !self.schema.fields.iter().any(|field| &field.name == key) {
                bail!("结构类型没有字段 {key}");
            }
        }
        let mut values = Vec::with_capacity(self.schema.fields.len());
        for field in &self.schema.fields {
            let raw = map
                .get(&field.name)
                .with_context(|| format!("结构整值缺少字段 {}", field.name))?;
            values.push(json_to_variant(field, raw)?);
        }
        let dynamic =
            DynamicStructure::new_struct(self.type_def.clone(), self.type_tree.clone(), values)
                .map_err(|error| anyhow::anyhow!("构造结构值失败: {error}"))?;
        Ok(Variant::ExtensionObject(ExtensionObject::from_message(
            dynamic,
        )))
    }
}

/// 把结构 schema 对应的动态类型加载器安装到客户端会话（幂等）。
pub(crate) fn install_schema_loader(client: &ClientHandle, schema: &StructSchema) -> Result<()> {
    let compiled = CompiledStruct::from_schema(schema)?;
    if client.struct_type_registered(compiled.encoding_id()) {
        return Ok(());
    }
    client
        .session()
        .add_type_loader(Arc::new(DynamicTypeLoader::new(compiled.type_tree())));
    Ok(())
}

/// 解析单个结构字段的文本输入（TUI 字段级写入使用）。
pub(crate) fn parse_field_input(field: &StructFieldMeta, input: &str) -> Result<Variant> {
    let trimmed = input.trim();
    match field.kind {
        StructFieldKind::Boolean => match trimmed.to_ascii_lowercase().as_str() {
            "true" | "1" => Ok(Variant::Boolean(true)),
            "false" | "0" => Ok(Variant::Boolean(false)),
            _ => bail!("无法将 '{input}' 解析为 Boolean"),
        },
        StructFieldKind::Int32 => trimmed
            .parse::<i32>()
            .map(Variant::Int32)
            .map_err(|_| anyhow::anyhow!("无法将 '{input}' 解析为 Int32")),
        StructFieldKind::Int64 => trimmed
            .parse::<i64>()
            .map(Variant::Int64)
            .map_err(|_| anyhow::anyhow!("无法将 '{input}' 解析为 Int64")),
        StructFieldKind::Double => {
            let number = trimmed
                .parse::<f64>()
                .map_err(|_| anyhow::anyhow!("无法将 '{input}' 解析为 Double"))?;
            ensure_finite(number, "Double")?;
            Ok(Variant::Double(number))
        }
        StructFieldKind::String => Ok(Variant::String(input.into())),
        StructFieldKind::Enum => parse_enum_input(field, trimmed),
    }
}

fn parse_enum_input(field: &StructFieldMeta, trimmed: &str) -> Result<Variant> {
    let value = if let Ok(number) = trimmed.parse::<i32>() {
        number
    } else {
        field
            .enum_values
            .iter()
            .find(|entry| entry.label == trimmed || entry.label.eq_ignore_ascii_case(trimmed))
            .with_context(|| format!("未知枚举值 {trimmed}"))?
            .value
    };
    if !field.enum_values.is_empty() && !field.enum_values.iter().any(|entry| entry.value == value)
    {
        bail!("枚举值 {value} 不在定义中");
    }
    Ok(Variant::Int32(value))
}

fn json_to_variant(field: &StructFieldMeta, raw: &Value) -> Result<Variant> {
    match field.kind {
        StructFieldKind::Boolean => raw
            .as_bool()
            .map(Variant::Boolean)
            .with_context(|| format!("字段 {} 必须是 true/false", field.name)),
        StructFieldKind::Int32 => {
            let number = raw
                .as_i64()
                .with_context(|| format!("字段 {} 必须是整数", field.name))?;
            Ok(Variant::Int32(i32::try_from(number).with_context(
                || format!("字段 {} 超出 Int32 范围", field.name),
            )?))
        }
        StructFieldKind::Int64 => raw
            .as_i64()
            .map(Variant::Int64)
            .with_context(|| format!("字段 {} 必须是整数", field.name)),
        StructFieldKind::Double => {
            let number = raw
                .as_f64()
                .with_context(|| format!("字段 {} 必须是数字", field.name))?;
            ensure_finite(number, &field.name)?;
            Ok(Variant::Double(number))
        }
        StructFieldKind::String => raw
            .as_str()
            .map(|text| Variant::String(text.into()))
            .with_context(|| format!("字段 {} 必须是字符串", field.name)),
        StructFieldKind::Enum => match raw {
            Value::Number(number) => {
                let value = number
                    .as_i64()
                    .and_then(|number| i32::try_from(number).ok())
                    .with_context(|| format!("字段 {} 枚举值超出 Int32 范围", field.name))?;
                ensure_enum_value(field, value)?;
                Ok(Variant::Int32(value))
            }
            Value::String(text) => parse_enum_input(field, text.trim()),
            _ => bail!("字段 {} 必须是枚举数值或名称", field.name),
        },
    }
}

fn ensure_enum_value(field: &StructFieldMeta, value: i32) -> Result<()> {
    if !field.enum_values.is_empty() && !field.enum_values.iter().any(|entry| entry.value == value)
    {
        bail!("字段 {} 的枚举值 {value} 不在定义中", field.name);
    }
    Ok(())
}

/// 将解码后的 `DynamicStructure` 按 schema 字段名转换为 JSON 对象；不支持的值返回 `None`。
pub(crate) fn dynamic_structure_to_json_value(
    schema: &StructSchema,
    dynamic: &DynamicStructure,
) -> Option<Value> {
    let values = dynamic.values();
    if schema.fields.len() != values.len() {
        return None;
    }
    let mut map = Map::new();
    for (field, value) in schema.fields.iter().zip(values) {
        map.insert(field.name.clone(), variant_to_json(value)?);
    }
    Some(Value::Object(map))
}

/// 将解码后的 `DynamicStructure` 按 schema 字段名格式化为 JSON 字符串；不支持的值返回 `None`。
pub(crate) fn dynamic_structure_to_json(
    schema: &StructSchema,
    dynamic: &DynamicStructure,
) -> Option<String> {
    Some(dynamic_structure_to_json_value(schema, dynamic)?.to_string())
}

/// 把结构体 `Variant::ExtensionObject` 解析成 JSON；不是动态结构返回 `None`。
pub(crate) fn variant_to_dynamic_json(schema: &StructSchema, variant: &Variant) -> Option<String> {
    let Variant::ExtensionObject(object) = variant else {
        return None;
    };
    let dynamic = object.inner_as::<DynamicStructure>()?;
    dynamic_structure_to_json(schema, dynamic)
}

fn variant_to_json(variant: &Variant) -> Option<Value> {
    match variant {
        Variant::Empty => Some(Value::Null),
        Variant::Boolean(value) => Some(Value::Bool(*value)),
        Variant::SByte(value) => Some(Value::from(*value)),
        Variant::Byte(value) => Some(Value::from(*value)),
        Variant::Int16(value) => Some(Value::from(*value)),
        Variant::UInt16(value) => Some(Value::from(*value)),
        Variant::Int32(value) => Some(Value::from(*value)),
        Variant::UInt32(value) => Some(Value::from(*value)),
        Variant::Int64(value) => Some(Value::from(*value)),
        Variant::UInt64(value) => Some(Value::from(*value)),
        Variant::Float(value) if value.is_finite() => Some(Value::from(f64::from(*value))),
        Variant::Double(value) if value.is_finite() => Some(Value::from(*value)),
        Variant::String(value) => Some(Value::String(value.as_ref().to_owned())),
        _ => None,
    }
}

fn field_value_to_variant(kind: StructFieldKind, value: &StructureFieldValue) -> Result<Variant> {
    match (kind, value) {
        (StructFieldKind::Boolean, StructureFieldValue::Boolean(value)) => {
            Ok(Variant::Boolean(*value))
        }
        (StructFieldKind::Int32 | StructFieldKind::Enum, StructureFieldValue::Int32(value)) => {
            Ok(Variant::Int32(*value))
        }
        (StructFieldKind::Int64, StructureFieldValue::Int64(value)) => Ok(Variant::Int64(*value)),
        (StructFieldKind::Double, StructureFieldValue::Double(value)) => {
            ensure_finite(*value, "结构字段")?;
            Ok(Variant::Double(*value))
        }
        (StructFieldKind::String, StructureFieldValue::String(value)) => {
            Ok(Variant::String(value.as_str().into()))
        }
        _ => bail!("结构字段值类型与 schema 不一致"),
    }
}

fn variant_to_field_value(kind: StructFieldKind, variant: &Variant) -> Option<StructureFieldValue> {
    match (kind, variant) {
        (StructFieldKind::Boolean, Variant::Boolean(value)) => {
            Some(StructureFieldValue::Boolean(*value))
        }
        (StructFieldKind::Int32 | StructFieldKind::Enum, Variant::Int32(value)) => {
            Some(StructureFieldValue::Int32(*value))
        }
        (StructFieldKind::Int64, Variant::Int64(value)) => Some(StructureFieldValue::Int64(*value)),
        (StructFieldKind::Double, Variant::Double(value)) => {
            Some(StructureFieldValue::Double(*value))
        }
        (StructFieldKind::String, Variant::String(value)) => {
            Some(StructureFieldValue::String(value.as_ref().to_owned()))
        }
        _ => None,
    }
}

fn ensure_finite(value: f64, label: &str) -> Result<()> {
    if value.is_finite() {
        Ok(())
    } else {
        bail!("{label} 不能是 NaN/Infinity")
    }
}

fn builtin_field_type(kind: StructFieldKind) -> NodeId {
    match kind {
        StructFieldKind::Boolean => NodeId::from(DataTypeId::Boolean),
        StructFieldKind::Int32 | StructFieldKind::Enum => NodeId::from(DataTypeId::Int32),
        StructFieldKind::Int64 => NodeId::from(DataTypeId::Int64),
        StructFieldKind::Double => NodeId::from(DataTypeId::Double),
        StructFieldKind::String => NodeId::from(DataTypeId::String),
    }
}

fn scalar_type_for(kind: StructFieldKind) -> VariantScalarTypeId {
    match kind {
        StructFieldKind::Boolean => VariantScalarTypeId::Boolean,
        StructFieldKind::Int32 | StructFieldKind::Enum => VariantScalarTypeId::Int32,
        StructFieldKind::Int64 => VariantScalarTypeId::Int64,
        StructFieldKind::Double => VariantScalarTypeId::Double,
        StructFieldKind::String => VariantScalarTypeId::String,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::client::NodeRef;
    use crate::client::attributes::EnumValue;

    fn sample_schema() -> StructSchema {
        StructSchema {
            fields: vec![
                StructFieldMeta {
                    name: "Enabled".into(),
                    kind: StructFieldKind::Boolean,
                    enum_values: Vec::new(),
                    type_id: Some(NodeRef::from(NodeId::from(DataTypeId::Boolean))),
                },
                StructFieldMeta {
                    name: "Mode".into(),
                    kind: StructFieldKind::Enum,
                    enum_values: vec![
                        EnumValue {
                            value: 0,
                            label: "Idle".into(),
                        },
                        EnumValue {
                            value: 10,
                            label: "Running".into(),
                        },
                    ],
                    type_id: Some(NodeRef::string(2, "ProcessMode")),
                },
                StructFieldMeta {
                    name: "Gain".into(),
                    kind: StructFieldKind::Double,
                    enum_values: Vec::new(),
                    type_id: Some(NodeRef::from(NodeId::from(DataTypeId::Double))),
                },
            ],
            type_id: Some(NodeRef::string(2, "ControllerConfig")),
            encoding_id: Some(NodeRef::string(
                2,
                "ControllerConfig__Encoding_DefaultBinary",
            )),
        }
    }

    #[test]
    fn round_trips_structure_value_and_json() {
        let schema = sample_schema();
        let compiled = CompiledStruct::from_schema(&schema).unwrap();
        let structure = StructureValue {
            fields: vec![
                StructureField {
                    name: "Enabled".into(),
                    value: StructureFieldValue::Boolean(true),
                },
                StructureField {
                    name: "Mode".into(),
                    value: StructureFieldValue::Int32(10),
                },
                StructureField {
                    name: "Gain".into(),
                    value: StructureFieldValue::Double(1.5),
                },
            ],
        };
        let variant = compiled.encode_variant(&structure).unwrap();
        let json = variant_to_dynamic_json(&schema, &variant).unwrap();
        let value: Value = serde_json::from_str(&json).unwrap();
        assert_eq!(value["Enabled"], Value::Bool(true));
        assert_eq!(value["Mode"], Value::from(10));
        assert_eq!(value["Gain"], Value::from(1.5));
        let decoded = compiled.decode_point_value(&variant).unwrap();
        assert_eq!(decoded, PointValue::Structure(structure));
    }

    #[test]
    fn parses_json_with_enum_label_and_replaces_field() {
        let schema = sample_schema();
        let compiled = CompiledStruct::from_schema(&schema).unwrap();
        let variant = compiled
            .parse_json_variant(r#"{"Enabled":false,"Mode":"Running","Gain":2.5}"#)
            .unwrap();
        let decoded = compiled.decode_point_value(&variant).unwrap();
        assert_eq!(
            decoded,
            PointValue::Structure(StructureValue {
                fields: vec![
                    StructureField {
                        name: "Enabled".into(),
                        value: StructureFieldValue::Boolean(false),
                    },
                    StructureField {
                        name: "Mode".into(),
                        value: StructureFieldValue::Int32(10),
                    },
                    StructureField {
                        name: "Gain".into(),
                        value: StructureFieldValue::Double(2.5),
                    },
                ],
            })
        );
        let Variant::ExtensionObject(object) = &variant else {
            panic!("应为 ExtensionObject");
        };
        let dynamic = object.inner_as::<DynamicStructure>().unwrap();
        let updated = compiled
            .replace_field(dynamic, "Gain", Variant::Double(4.0))
            .unwrap();
        let decoded = compiled.decode_point_value(&updated).unwrap();
        let PointValue::Structure(value) = decoded else {
            panic!("应为结构值");
        };
        assert_eq!(value.field("Gain"), Some(&StructureFieldValue::Double(4.0)));
    }
}
