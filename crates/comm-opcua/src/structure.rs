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
    Array, DataTypeId, ExtensionObject, NodeId, StructureType, Variant, VariantScalarTypeId,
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
    /// 从结构 schema 构造包含全部嵌套类型的 `DataTypeTree` 与根 `StructTypeInfo`。
    pub(crate) fn from_schema(schema: &StructSchema) -> Result<Self> {
        let mut parent_ids = ParentIds::new();
        let mut types = Vec::new();
        let type_def = register_struct_type(schema, &mut parent_ids, &mut types)?;
        let mut type_tree = DataTypeTree::new(parent_ids);
        for (type_id, info) in types {
            type_tree.add_type(type_id, TypeInfo::Struct(info));
        }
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

    fn build_dynamic_variant(
        &self,
        schema: &StructSchema,
        values: Vec<Variant>,
    ) -> Result<Variant> {
        let type_id = schema
            .type_id
            .as_ref()
            .map(|node| node.as_ua_node_id().clone())
            .context("结构 schema 缺少 DataType NodeId")?;
        let type_def = self
            .type_tree
            .get_struct_type(&type_id)
            .with_context(|| format!("结构类型 {type_id} 未注册到类型树"))?;
        let dynamic =
            DynamicStructure::new_struct(type_def.clone(), self.type_tree.clone(), values)
                .map_err(|error| anyhow::anyhow!("构造结构值失败: {error}"))?;
        Ok(Variant::ExtensionObject(ExtensionObject::from_message(
            dynamic,
        )))
    }

    fn encode_fields(
        &self,
        schema: &StructSchema,
        structure: &StructureValue,
    ) -> Result<Vec<Variant>> {
        let mut values = Vec::with_capacity(schema.fields.len());
        for field in &schema.fields {
            let Some(value) = structure.field(&field.name) else {
                if field.optional {
                    values.push(Variant::Empty);
                    continue;
                }
                bail!("结构值缺少字段 {}", field.name);
            };
            values.push(
                self.encode_field_value(field, value)
                    .with_context(|| format!("结构字段 {} 编码失败", field.name))?,
            );
        }
        Ok(values)
    }

    fn encode_field_value(
        &self,
        field: &StructFieldMeta,
        value: &StructureFieldValue,
    ) -> Result<Variant> {
        if matches!(value, StructureFieldValue::Null) {
            if field.optional {
                return Ok(Variant::Empty);
            }
            bail!("非可选结构字段 {} 不能为空", field.name);
        }
        match (field.kind, value) {
            (StructFieldKind::Boolean, StructureFieldValue::Boolean(value)) => {
                Ok(Variant::Boolean(*value))
            }
            (StructFieldKind::Int32 | StructFieldKind::Enum, StructureFieldValue::Int32(value)) => {
                Ok(Variant::Int32(*value))
            }
            (StructFieldKind::Int64, StructureFieldValue::Int64(value)) => {
                Ok(Variant::Int64(*value))
            }
            (StructFieldKind::Double, StructureFieldValue::Double(value)) => {
                ensure_finite(*value, "结构字段")?;
                Ok(Variant::Double(*value))
            }
            (StructFieldKind::String, StructureFieldValue::String(value)) => {
                Ok(Variant::String(value.as_str().into()))
            }
            (StructFieldKind::DoubleArray, StructureFieldValue::DoubleArray(values)) => {
                double_array_variant(values)
            }
            (StructFieldKind::Int32Array, StructureFieldValue::Int32Array(values)) => {
                int32_array_variant(values)
            }
            (StructFieldKind::Structure, StructureFieldValue::Structure(nested)) => {
                let nested_schema = field
                    .structure
                    .as_deref()
                    .context("嵌套结构字段缺少 schema")?;
                let values = self.encode_fields(nested_schema, nested)?;
                self.build_dynamic_variant(nested_schema, values)
            }
            (StructFieldKind::StructureArray, StructureFieldValue::StructureArray(items)) => {
                let nested_schema = field
                    .structure
                    .as_deref()
                    .context("结构数组字段缺少 schema")?;
                let mut variants = Vec::with_capacity(items.len());
                for item in items {
                    let values = self.encode_fields(nested_schema, item)?;
                    variants.push(self.build_dynamic_variant(nested_schema, values)?);
                }
                extension_object_array_variant(variants)
            }
            _ => bail!("结构字段值类型与 schema 不一致"),
        }
    }

    fn decode_variant_structure(
        &self,
        schema: &StructSchema,
        variant: &Variant,
    ) -> Option<StructureValue> {
        let Variant::ExtensionObject(object) = variant else {
            return None;
        };
        let dynamic = object.inner_as::<DynamicStructure>()?;
        self.decode_dynamic_structure(schema, dynamic)
    }

    fn decode_dynamic_structure(
        &self,
        schema: &StructSchema,
        dynamic: &DynamicStructure,
    ) -> Option<StructureValue> {
        let values = dynamic.values();
        if values.len() != schema.fields.len() {
            return None;
        }
        let mut fields = Vec::with_capacity(schema.fields.len());
        for (field, value) in schema.fields.iter().zip(values) {
            fields.push(StructureField {
                name: field.name.clone(),
                value: self.decode_field_value(field, value)?,
            });
        }
        Some(StructureValue { fields })
    }

    fn decode_field_value(
        &self,
        field: &StructFieldMeta,
        variant: &Variant,
    ) -> Option<StructureFieldValue> {
        if matches!(variant, Variant::Empty) {
            return field.optional.then_some(StructureFieldValue::Null);
        }
        match field.kind {
            StructFieldKind::Boolean => match variant {
                Variant::Boolean(value) => Some(StructureFieldValue::Boolean(*value)),
                _ => None,
            },
            StructFieldKind::Int32 | StructFieldKind::Enum => match variant {
                Variant::Int32(value) => Some(StructureFieldValue::Int32(*value)),
                _ => None,
            },
            StructFieldKind::Int64 => match variant {
                Variant::Int64(value) => Some(StructureFieldValue::Int64(*value)),
                _ => None,
            },
            StructFieldKind::Double => match variant {
                Variant::Double(value) => Some(StructureFieldValue::Double(*value)),
                _ => None,
            },
            StructFieldKind::String => match variant {
                Variant::String(value) => {
                    Some(StructureFieldValue::String(value.as_ref().to_owned()))
                }
                _ => None,
            },
            StructFieldKind::DoubleArray => Some(StructureFieldValue::DoubleArray(
                variant_to_double_array(variant)?,
            )),
            StructFieldKind::Int32Array => Some(StructureFieldValue::Int32Array(
                variant_to_int32_array(variant)?,
            )),
            StructFieldKind::Structure => {
                let nested_schema = field.structure.as_deref()?;
                let nested = self.decode_variant_structure(nested_schema, variant)?;
                Some(StructureFieldValue::Structure(Box::new(nested)))
            }
            StructFieldKind::StructureArray => {
                let nested_schema = field.structure.as_deref()?;
                let Variant::Array(array) = variant else {
                    return None;
                };
                if array.value_type != VariantScalarTypeId::ExtensionObject
                    || array.dimensions.as_ref().is_some_and(|dims| dims.len() > 1)
                {
                    return None;
                }
                let mut items = Vec::with_capacity(array.values.len());
                for item in &array.values {
                    items.push(self.decode_variant_structure(nested_schema, item)?);
                }
                Some(StructureFieldValue::StructureArray(items))
            }
        }
    }

    /// 将业务结构值编码为带 `DynamicStructure` 的 `Variant::ExtensionObject`。
    pub(crate) fn encode_variant(&self, structure: &StructureValue) -> Result<Variant> {
        let values = self.encode_fields(&self.schema, structure)?;
        self.build_dynamic_variant(&self.schema, values)
    }

    /// 从客户端解码后的 `ExtensionObject` 还原业务结构值。
    pub(crate) fn decode_point_value(&self, variant: &Variant) -> Option<PointValue> {
        let structure = self.decode_variant_structure(&self.schema, variant)?;
        Some(PointValue::Structure(structure))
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
        self.build_dynamic_variant(&self.schema, values)
    }

    /// 按 schema 解析整值 JSON 输入（`{"Field": value, ...}`）。
    pub(crate) fn parse_json_variant(&self, input: &str) -> Result<Variant> {
        let parsed: Value =
            serde_json::from_str(input).context("结构整值必须是 JSON 对象，例如 {\"Gain\":1.0}")?;
        self.parse_json_value(&parsed)
    }

    fn parse_json_value(&self, parsed: &Value) -> Result<Variant> {
        let Value::Object(map) = parsed else {
            bail!("结构整值必须是 JSON 对象");
        };
        self.validate_json_keys(&self.schema, map)?;
        let mut values = Vec::with_capacity(self.schema.fields.len());
        for field in &self.schema.fields {
            let Some(raw) = map.get(&field.name) else {
                if field.optional {
                    values.push(Variant::Empty);
                    continue;
                }
                bail!("结构整值缺少字段 {}", field.name);
            };
            values.push(self.json_to_variant(field, raw)?);
        }
        self.build_dynamic_variant(&self.schema, values)
    }

    fn validate_json_keys(&self, schema: &StructSchema, map: &Map<String, Value>) -> Result<()> {
        for key in map.keys() {
            if !schema.fields.iter().any(|field| &field.name == key) {
                bail!("结构类型没有字段 {key}");
            }
        }
        Ok(())
    }

    fn json_to_variant(&self, field: &StructFieldMeta, raw: &Value) -> Result<Variant> {
        if raw.is_null() {
            if field.optional {
                return Ok(Variant::Empty);
            }
            bail!("字段 {} 不能为 null", field.name);
        }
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
            StructFieldKind::DoubleArray => {
                let Value::Array(items) = raw else {
                    bail!("字段 {} 必须是数字数组", field.name);
                };
                let mut values = Vec::with_capacity(items.len());
                for item in items {
                    let number = item
                        .as_f64()
                        .with_context(|| format!("字段 {} 的元素必须是数字", field.name))?;
                    ensure_finite(number, &field.name)?;
                    values.push(number);
                }
                double_array_variant(&values)
            }
            StructFieldKind::Int32Array => {
                let Value::Array(items) = raw else {
                    bail!("字段 {} 必须是整数数组", field.name);
                };
                let mut values = Vec::with_capacity(items.len());
                for item in items {
                    let number = item
                        .as_i64()
                        .and_then(|number| i32::try_from(number).ok())
                        .with_context(|| {
                            format!("字段 {} 的整数数组元素超出 Int32 范围", field.name)
                        })?;
                    values.push(number);
                }
                int32_array_variant(&values)
            }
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
            StructFieldKind::Structure => {
                let nested_schema = field
                    .structure
                    .as_deref()
                    .with_context(|| format!("字段 {} 缺少嵌套结构 schema", field.name))?;
                let Value::Object(map) = raw else {
                    bail!("字段 {} 必须是 JSON 对象", field.name);
                };
                self.validate_json_keys(nested_schema, map)
                    .with_context(|| format!("字段 {} 无效", field.name))?;
                let mut values = Vec::with_capacity(nested_schema.fields.len());
                for nested_field in &nested_schema.fields {
                    let Some(raw) = map.get(&nested_field.name) else {
                        if nested_field.optional {
                            values.push(Variant::Empty);
                            continue;
                        }
                        bail!("结构整值缺少字段 {}.{}", field.name, nested_field.name);
                    };
                    values.push(
                        self.json_to_variant(nested_field, raw)
                            .with_context(|| format!("字段 {} 无效", field.name))?,
                    );
                }
                self.build_dynamic_variant(nested_schema, values)
            }
            StructFieldKind::StructureArray => {
                let nested_schema = field
                    .structure
                    .as_deref()
                    .with_context(|| format!("字段 {} 缺少嵌套结构 schema", field.name))?;
                let Value::Array(items) = raw else {
                    bail!("字段 {} 必须是 JSON 对象数组", field.name);
                };
                let mut variants = Vec::with_capacity(items.len());
                for (index, item) in items.iter().enumerate() {
                    let Value::Object(map) = item else {
                        bail!("字段 {} 第 {index} 个元素必须是 JSON 对象", field.name);
                    };
                    self.validate_json_keys(nested_schema, map)
                        .with_context(|| format!("字段 {} 第 {index} 个元素无效", field.name))?;
                    let mut values = Vec::with_capacity(nested_schema.fields.len());
                    for nested_field in &nested_schema.fields {
                        let Some(raw) = map.get(&nested_field.name) else {
                            if nested_field.optional {
                                values.push(Variant::Empty);
                                continue;
                            }
                            bail!(
                                "字段 {} 第 {index} 个元素缺少字段 {}",
                                field.name,
                                nested_field.name
                            );
                        };
                        values.push(self.json_to_variant(nested_field, raw).with_context(
                            || format!("字段 {} 第 {index} 个元素无效", field.name),
                        )?);
                    }
                    variants.push(self.build_dynamic_variant(nested_schema, values)?);
                }
                extension_object_array_variant(variants)
            }
        }
    }
}

fn register_struct_type(
    schema: &StructSchema,
    parent_ids: &mut ParentIds,
    types: &mut Vec<(NodeId, Arc<StructTypeInfo>)>,
) -> Result<Arc<StructTypeInfo>> {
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
    parent_ids.add_type(type_id.clone(), NodeId::from(DataTypeId::Structure));

    let mut fields = Vec::with_capacity(schema.fields.len());
    let mut index_by_name = HashMap::with_capacity(schema.fields.len());
    for (index, field) in schema.fields.iter().enumerate() {
        let (field_type_id, scalar_type) = match field.kind {
            StructFieldKind::Structure | StructFieldKind::StructureArray => {
                let nested_schema = field
                    .structure
                    .as_deref()
                    .with_context(|| format!("嵌套结构字段 {} 缺少 schema", field.name))?;
                let nested = register_struct_type(nested_schema, parent_ids, types)?;
                if let Some(declared) = field.type_id.as_ref().map(|node| node.as_ua_node_id())
                    && declared != &nested.node_id
                {
                    bail!("结构字段 {} 的 DataType 与嵌套 schema 不一致", field.name);
                }
                (nested.node_id.clone(), VariantScalarTypeId::ExtensionObject)
            }
            _ => {
                let field_type_id = field
                    .type_id
                    .as_ref()
                    .map(|node| node.as_ua_node_id().clone())
                    .unwrap_or_else(|| builtin_field_type(field.kind));
                if field.kind == StructFieldKind::Enum {
                    parent_ids
                        .add_type(field_type_id.clone(), NodeId::from(DataTypeId::Enumeration));
                }
                (field_type_id, scalar_type_for(field.kind))
            }
        };
        fields.push(ParsedStructureField {
            name: field.name.clone(),
            type_id: field_type_id,
            value_rank: if matches!(
                field.kind,
                StructFieldKind::DoubleArray
                    | StructFieldKind::Int32Array
                    | StructFieldKind::StructureArray
            ) {
                1
            } else {
                -1
            },
            array_dimensions: None,
            is_optional: field.optional,
            scalar_type,
        });
        index_by_name.insert(field.name.clone(), index);
    }

    let structure_type = if schema.fields.iter().any(|field| field.optional) {
        StructureType::StructureWithOptionalFields
    } else {
        StructureType::Structure
    };
    let type_def = Arc::new(StructTypeInfo {
        structure_type,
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
    types.push((type_id, type_def.clone()));
    Ok(type_def)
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
    if field.optional && trimmed.eq_ignore_ascii_case("null") {
        return Ok(Variant::Empty);
    }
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
        StructFieldKind::DoubleArray => parse_double_array_text(input),
        StructFieldKind::Int32Array => parse_int32_array_text(input),
        StructFieldKind::Enum => parse_enum_input(field, trimmed),
        StructFieldKind::Structure => {
            let nested_schema = field
                .structure
                .as_deref()
                .with_context(|| format!("结构字段 {} 缺少嵌套 schema", field.name))?;
            let compiled = CompiledStruct::from_schema(nested_schema)?;
            compiled.parse_json_variant(input)
        }
        StructFieldKind::StructureArray => {
            let nested_schema = field
                .structure
                .as_deref()
                .with_context(|| format!("结构字段 {} 缺少嵌套 schema", field.name))?;
            let compiled = CompiledStruct::from_schema(nested_schema)?;
            let parsed: Value = serde_json::from_str(input)
                .with_context(|| format!("字段 {} 必须是 JSON 对象数组", field.name))?;
            compiled.json_to_variant(field, &parsed)
        }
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
        map.insert(field.name.clone(), field_variant_to_json(field, value)?);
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

fn field_variant_to_json(field: &StructFieldMeta, variant: &Variant) -> Option<Value> {
    if matches!(variant, Variant::Empty) {
        return field.optional.then_some(Value::Null);
    }
    if field.kind == StructFieldKind::DoubleArray {
        let values = variant_to_double_array(variant)?;
        if values.iter().any(|value| !value.is_finite()) {
            return None;
        }
        return Some(Value::Array(values.into_iter().map(Value::from).collect()));
    }
    if field.kind == StructFieldKind::Int32Array {
        let values = variant_to_int32_array(variant)?;
        return Some(Value::Array(values.into_iter().map(Value::from).collect()));
    }
    if field.kind == StructFieldKind::Structure {
        let nested_schema = field.structure.as_deref()?;
        let Variant::ExtensionObject(object) = variant else {
            return None;
        };
        let dynamic = object.inner_as::<DynamicStructure>()?;
        return dynamic_structure_to_json_value(nested_schema, dynamic);
    }
    if field.kind == StructFieldKind::StructureArray {
        let nested_schema = field.structure.as_deref()?;
        let Variant::Array(array) = variant else {
            return None;
        };
        if array.value_type != VariantScalarTypeId::ExtensionObject
            || array.dimensions.as_ref().is_some_and(|dims| dims.len() > 1)
        {
            return None;
        }
        let mut items = Vec::with_capacity(array.values.len());
        for item in &array.values {
            let Variant::ExtensionObject(object) = item else {
                return None;
            };
            let dynamic = object.inner_as::<DynamicStructure>()?;
            items.push(dynamic_structure_to_json_value(nested_schema, dynamic)?);
        }
        return Some(Value::Array(items));
    }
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

fn ensure_finite(value: f64, label: &str) -> Result<()> {
    if value.is_finite() {
        Ok(())
    } else {
        bail!("{label} 不能是 NaN/Infinity")
    }
}

fn double_array_variant(values: &[f64]) -> Result<Variant> {
    for value in values {
        ensure_finite(*value, "DoubleArray 字段")?;
    }
    Array::new(
        VariantScalarTypeId::Double,
        values
            .iter()
            .map(|value| Variant::Double(*value))
            .collect::<Vec<_>>(),
    )
    .map(|array| Variant::Array(Box::new(array)))
    .map_err(|_| anyhow::anyhow!("DoubleArray 内容与类型不匹配"))
}

fn extension_object_array_variant(items: Vec<Variant>) -> Result<Variant> {
    if items
        .iter()
        .any(|item| !matches!(item, Variant::ExtensionObject(_)))
    {
        bail!("结构数组元素必须是 ExtensionObject");
    }
    Array::new(VariantScalarTypeId::ExtensionObject, items)
        .map(|array| Variant::Array(Box::new(array)))
        .map_err(|_| anyhow::anyhow!("结构数组内容与类型不匹配"))
}

fn int32_array_variant(values: &[i32]) -> Result<Variant> {
    Array::new(
        VariantScalarTypeId::Int32,
        values
            .iter()
            .map(|value| Variant::Int32(*value))
            .collect::<Vec<_>>(),
    )
    .map(|array| Variant::Array(Box::new(array)))
    .map_err(|_| anyhow::anyhow!("Int32Array 内容与类型不匹配"))
}

fn variant_to_double_array(variant: &Variant) -> Option<Vec<f64>> {
    let Variant::Array(array) = variant else {
        return None;
    };
    if array.value_type != VariantScalarTypeId::Double
        || array.dimensions.as_ref().is_some_and(|dims| dims.len() > 1)
    {
        return None;
    }
    array
        .values
        .iter()
        .map(|item| match item {
            Variant::Double(value) => Some(*value),
            _ => None,
        })
        .collect()
}

fn variant_to_int32_array(variant: &Variant) -> Option<Vec<i32>> {
    let Variant::Array(array) = variant else {
        return None;
    };
    if array.value_type != VariantScalarTypeId::Int32
        || array.dimensions.as_ref().is_some_and(|dims| dims.len() > 1)
    {
        return None;
    }
    array
        .values
        .iter()
        .map(|item| match item {
            Variant::Int32(value) => Some(*value),
            _ => None,
        })
        .collect()
}

fn parse_double_array_text(input: &str) -> Result<Variant> {
    let trimmed = input.trim();
    let inner = trimmed
        .strip_prefix('[')
        .and_then(|text| text.strip_suffix(']'))
        .unwrap_or(trimmed);
    let mut values = Vec::new();
    if !inner.trim().is_empty() {
        for part in inner.split(',') {
            let token = part.trim();
            let number = token
                .parse::<f64>()
                .map_err(|_| anyhow::anyhow!("无法将 '{token}' 解析为 Double"))?;
            ensure_finite(number, "DoubleArray")?;
            values.push(number);
        }
    }
    double_array_variant(&values)
}

fn parse_int32_array_text(input: &str) -> Result<Variant> {
    let trimmed = input.trim();
    let inner = trimmed
        .strip_prefix('[')
        .and_then(|text| text.strip_suffix(']'))
        .unwrap_or(trimmed);
    let mut values = Vec::new();
    if !inner.trim().is_empty() {
        for part in inner.split(',') {
            let token = part.trim();
            let number = token
                .parse::<i32>()
                .map_err(|_| anyhow::anyhow!("无法将 '{token}' 解析为 Int32"))?;
            values.push(number);
        }
    }
    int32_array_variant(&values)
}

fn builtin_field_type(kind: StructFieldKind) -> NodeId {
    match kind {
        StructFieldKind::Boolean => NodeId::from(DataTypeId::Boolean),
        StructFieldKind::Int32 | StructFieldKind::Enum => NodeId::from(DataTypeId::Int32),
        StructFieldKind::Int64 => NodeId::from(DataTypeId::Int64),
        StructFieldKind::Double | StructFieldKind::DoubleArray => NodeId::from(DataTypeId::Double),
        StructFieldKind::String => NodeId::from(DataTypeId::String),
        StructFieldKind::Int32Array => NodeId::from(DataTypeId::Int32),
        StructFieldKind::Structure | StructFieldKind::StructureArray => NodeId::null(),
    }
}

fn scalar_type_for(kind: StructFieldKind) -> VariantScalarTypeId {
    match kind {
        StructFieldKind::Boolean => VariantScalarTypeId::Boolean,
        StructFieldKind::Int32 | StructFieldKind::Enum => VariantScalarTypeId::Int32,
        StructFieldKind::Int64 => VariantScalarTypeId::Int64,
        StructFieldKind::Double | StructFieldKind::DoubleArray => VariantScalarTypeId::Double,
        StructFieldKind::String => VariantScalarTypeId::String,
        StructFieldKind::Int32Array => VariantScalarTypeId::Int32,
        StructFieldKind::Structure | StructFieldKind::StructureArray => {
            VariantScalarTypeId::ExtensionObject
        }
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
                    structure: None,
                    optional: false,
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
                    structure: None,
                    optional: false,
                },
                StructFieldMeta {
                    name: "Gain".into(),
                    kind: StructFieldKind::Double,
                    enum_values: Vec::new(),
                    type_id: Some(NodeRef::from(NodeId::from(DataTypeId::Double))),
                    structure: None,
                    optional: false,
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

    #[test]
    fn array_fields_round_trip_json_and_field_input() {
        let schema = StructSchema {
            fields: vec![
                StructFieldMeta {
                    name: "Curve".into(),
                    kind: StructFieldKind::DoubleArray,
                    enum_values: Vec::new(),
                    type_id: Some(NodeRef::from(NodeId::from(DataTypeId::Double))),
                    structure: None,
                    optional: false,
                },
                StructFieldMeta {
                    name: "Codes".into(),
                    kind: StructFieldKind::Int32Array,
                    enum_values: Vec::new(),
                    type_id: Some(NodeRef::from(NodeId::from(DataTypeId::Int32))),
                    structure: None,
                    optional: false,
                },
            ],
            type_id: Some(NodeRef::string(2, "TrendConfig")),
            encoding_id: Some(NodeRef::string(2, "TrendConfig__Encoding_DefaultBinary")),
        };
        let compiled = CompiledStruct::from_schema(&schema).unwrap();
        let variant = compiled
            .parse_json_variant(r#"{"Curve":[1.5,2.0],"Codes":[3,-4]}"#)
            .unwrap();
        let json = variant_to_dynamic_json(&schema, &variant).unwrap();
        let value: Value = serde_json::from_str(&json).unwrap();
        assert_eq!(value["Curve"], serde_json::json!([1.5, 2.0]));
        assert_eq!(value["Codes"], serde_json::json!([3, -4]));
        let decoded = compiled.decode_point_value(&variant).unwrap();
        assert_eq!(
            decoded,
            PointValue::Structure(StructureValue {
                fields: vec![
                    StructureField {
                        name: "Curve".into(),
                        value: StructureFieldValue::DoubleArray(vec![1.5, 2.0]),
                    },
                    StructureField {
                        name: "Codes".into(),
                        value: StructureFieldValue::Int32Array(vec![3, -4]),
                    },
                ],
            })
        );

        let Variant::ExtensionObject(object) = &variant else {
            panic!("应为 ExtensionObject");
        };
        let dynamic = object.inner_as::<DynamicStructure>().unwrap();
        let next_curve = parse_field_input(&schema.fields[0], "[2.5, 3, -0.5]").unwrap();
        let updated = compiled
            .replace_field(dynamic, "Curve", next_curve)
            .unwrap();
        let PointValue::Structure(updated) = compiled.decode_point_value(&updated).unwrap() else {
            panic!("应为结构值");
        };
        assert_eq!(
            updated.field("Curve"),
            Some(&StructureFieldValue::DoubleArray(vec![2.5, 3.0, -0.5]))
        );
        assert!(parse_field_input(&schema.fields[0], "[NaN]").is_err());
        assert!(parse_int32_array_text("[]").is_ok());
    }

    #[test]
    fn nested_structure_round_trips_json_and_field_replacement() {
        let inner_schema = StructSchema {
            fields: vec![StructFieldMeta {
                name: "X".into(),
                kind: StructFieldKind::Double,
                enum_values: Vec::new(),
                type_id: Some(NodeRef::from(NodeId::from(DataTypeId::Double))),
                structure: None,
                optional: false,
            }],
            type_id: Some(NodeRef::string(2, "InnerConfig")),
            encoding_id: Some(NodeRef::string(2, "InnerConfig__Encoding_DefaultBinary")),
        };
        let outer_schema = StructSchema {
            fields: vec![
                StructFieldMeta {
                    name: "Inner".into(),
                    kind: StructFieldKind::Structure,
                    enum_values: Vec::new(),
                    type_id: Some(NodeRef::string(2, "InnerConfig")),
                    structure: Some(Box::new(inner_schema.clone())),
                    optional: false,
                },
                StructFieldMeta {
                    name: "Count".into(),
                    kind: StructFieldKind::Int32,
                    enum_values: Vec::new(),
                    type_id: Some(NodeRef::from(NodeId::from(DataTypeId::Int32))),
                    structure: None,
                    optional: false,
                },
            ],
            type_id: Some(NodeRef::string(2, "OuterConfig")),
            encoding_id: Some(NodeRef::string(2, "OuterConfig__Encoding_DefaultBinary")),
        };
        let compiled = CompiledStruct::from_schema(&outer_schema).unwrap();
        let variant = compiled
            .parse_json_variant(r#"{"Inner":{"X":1.25},"Count":3}"#)
            .unwrap();
        let json = variant_to_dynamic_json(&outer_schema, &variant).unwrap();
        let value: Value = serde_json::from_str(&json).unwrap();
        assert_eq!(value["Inner"]["X"], Value::from(1.25));
        assert_eq!(value["Count"], Value::from(3));
        let decoded = compiled.decode_point_value(&variant).unwrap();
        assert_eq!(
            decoded,
            PointValue::Structure(StructureValue {
                fields: vec![
                    StructureField {
                        name: "Inner".into(),
                        value: StructureFieldValue::Structure(Box::new(StructureValue {
                            fields: vec![StructureField {
                                name: "X".into(),
                                value: StructureFieldValue::Double(1.25),
                            }],
                        })),
                    },
                    StructureField {
                        name: "Count".into(),
                        value: StructureFieldValue::Int32(3),
                    },
                ],
            })
        );

        let Variant::ExtensionObject(object) = &variant else {
            panic!("应为 ExtensionObject");
        };
        let dynamic = object.inner_as::<DynamicStructure>().unwrap();
        let nested_compiled = CompiledStruct::from_schema(&inner_schema).unwrap();
        let next_inner = nested_compiled.parse_json_variant(r#"{"X":2.5}"#).unwrap();
        let updated = compiled
            .replace_field(dynamic, "Inner", next_inner)
            .unwrap();
        let PointValue::Structure(updated) = compiled.decode_point_value(&updated).unwrap() else {
            panic!("应为结构值");
        };
        let Some(StructureFieldValue::Structure(inner)) = updated.field("Inner") else {
            panic!("Inner 应为嵌套结构");
        };
        assert_eq!(inner.field("X"), Some(&StructureFieldValue::Double(2.5)));
    }

    #[test]
    fn optional_fields_encode_empty_mask_and_round_trip_json() {
        let mut schema = sample_schema();
        schema.fields[1].optional = true;
        schema.fields[2].optional = true;

        let compiled = CompiledStruct::from_schema(&schema).unwrap();
        assert_eq!(
            compiled.type_def.structure_type,
            StructureType::StructureWithOptionalFields
        );

        // 省略可选字段或显式 null 都编码为 Variant::Empty，解码还原为 Null。
        let variant = compiled
            .parse_json_variant(r#"{"Enabled":true,"Mode":null}"#)
            .unwrap();
        let json = variant_to_dynamic_json(&schema, &variant).unwrap();
        let value: Value = serde_json::from_str(&json).unwrap();
        assert_eq!(value["Enabled"], Value::Bool(true));
        assert_eq!(value["Mode"], Value::Null);
        assert_eq!(value["Gain"], Value::Null);

        let decoded = compiled.decode_point_value(&variant).unwrap();
        let PointValue::Structure(structure) = decoded else {
            panic!("应为结构值");
        };
        assert_eq!(structure.field("Mode"), Some(&StructureFieldValue::Null));
        assert_eq!(structure.field("Gain"), Some(&StructureFieldValue::Null));

        // 可选字段可经字段输入设为 null，重新构造动态值时掩码更新。
        let Variant::ExtensionObject(object) = &variant else {
            panic!("应为 ExtensionObject");
        };
        let dynamic = object.inner_as::<DynamicStructure>().unwrap();
        let next_gain = parse_field_input(&schema.fields[2], "null").unwrap();
        assert!(matches!(next_gain, Variant::Empty));
        let updated = compiled.replace_field(dynamic, "Gain", next_gain).unwrap();
        let PointValue::Structure(updated) = compiled.decode_point_value(&updated).unwrap() else {
            panic!("应为结构值");
        };
        assert_eq!(updated.field("Gain"), Some(&StructureFieldValue::Null));

        // 可选字段非空值仍按原类型编码；必填字段显式 null 必须拒绝。
        let filled = compiled
            .parse_json_variant(r#"{"Enabled":true,"Mode":"Running","Gain":2.5}"#)
            .unwrap();
        let PointValue::Structure(filled) = compiled.decode_point_value(&filled).unwrap() else {
            panic!("应为结构值");
        };
        assert_eq!(
            filled.field("Gain"),
            Some(&StructureFieldValue::Double(2.5))
        );
        assert_eq!(filled.field("Mode"), Some(&StructureFieldValue::Int32(10)));
        assert!(
            compiled
                .parse_json_variant(r#"{"Enabled":null,"Mode":0,"Gain":1.0}"#)
                .is_err()
        );
        // 必填字段仍不可省略。
        assert!(compiled.parse_json_variant(r#"{"Mode":0}"#).is_err());
    }
}
