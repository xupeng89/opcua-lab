//! 服务端 Methods：节点建模、InputArguments/OutputArguments 签名与写点位执行。
//!
//! 每个配置方法对应一个 `Write` 动作：固定值或唯一输入参数写入 `target` 点位
//! （复用 `PointStore::write_external` 的可写性/limits/类型校验），写入成功后按
//! 声明类型返回目标点位的新值。角色可执行性由 `LabAuthManager::is_user_executable`
//! 在 async-opcua `Call` 前置校验中拦截。

use std::collections::HashMap;

use anyhow::{Context, Result, bail};
use comm_core::{PointError, PointState, PointValue, PointWriteRequest};
use comm_points::{
    EnumConfig, MethodArgConfig, MethodArgType, MethodConfig, PointConfig, PointDataType,
    PointsConfig,
};
use opcua::server::address_space::{AddressSpace, MethodBuilder};
use opcua::types::{
    Argument, DataTypeId, LocalizedText, NodeId, QualifiedName, StatusCode, Variant,
};

use crate::mapping::{point_value_to_variant_with_codec, variant_to_string};
use crate::server::auth::LabAuthManager;
use crate::server::node_manager::{ServerShared, validate_structure_sample};
use crate::structure::CompiledStruct;

/// 枚举点位在 Methods 侧的可选值：数值 + 名称 + 展示名。
#[derive(Debug, Clone)]
pub(crate) struct EnumChoice {
    value: i32,
    name: String,
    display_name: String,
}

impl EnumChoice {
    fn matches(&self, text: &str) -> bool {
        self.name == text
            || self.name.eq_ignore_ascii_case(text)
            || self.display_name == text
            || self.display_name.eq_ignore_ascii_case(text)
    }
}

/// 一个已注册方法节点的执行绑定。
#[derive(Debug, Clone)]
pub(crate) struct MethodBinding {
    pub config_id: String,
    pub target: String,
    pub target_node: NodeId,
    pub target_type: PointDataType,
    pub fixed_value: Option<PointValue>,
    pub input_arg: Option<MethodArgConfig>,
    pub output_arg: Option<MethodArgConfig>,
    pub enum_choices: Option<Vec<EnumChoice>>,
}

fn enum_choices(target: &PointConfig, enums: &[EnumConfig]) -> Result<Vec<EnumChoice>> {
    let enum_name = target
        .enum_type
        .as_deref()
        .with_context(|| format!("枚举点位 {} 缺少 enum_type", target.id))?;
    let enum_config = enums
        .iter()
        .find(|item| item.id == enum_name)
        .with_context(|| format!("找不到枚举类型 {enum_name}"))?;
    Ok(enum_config
        .variants
        .iter()
        .map(|variant| EnumChoice {
            value: variant.value,
            name: variant.name.clone(),
            display_name: variant
                .display_name
                .clone()
                .unwrap_or_else(|| variant.name.clone()),
        })
        .collect())
}

fn fixed_point_value(
    method: &MethodConfig,
    target: &PointConfig,
    enums: &[EnumConfig],
) -> Result<PointValue> {
    let value = method
        .value
        .as_ref()
        .with_context(|| format!("{}: 缺少固定 value", method.id))?;

    let parsed = match target.data_type {
        PointDataType::Boolean => value
            .as_bool()
            .map(PointValue::Boolean)
            .with_context(|| format!("{}: value 必须是 Boolean", method.id))?,
        PointDataType::Int32 => value
            .as_integer()
            .and_then(|number| i32::try_from(number).ok())
            .map(PointValue::Int32)
            .with_context(|| format!("{}: value 超出 Int32 范围", method.id))?,
        PointDataType::Int64 => value
            .as_integer()
            .map(PointValue::Int64)
            .with_context(|| format!("{}: value 必须是 Int64", method.id))?,
        PointDataType::Double => {
            let number = value
                .as_float()
                .or_else(|| value.as_integer().map(|number| number as f64))
                .with_context(|| format!("{}: value 必须是 Double", method.id))?;
            anyhow::ensure!(
                number.is_finite(),
                "{}: value 不能是 NaN/Infinity",
                method.id
            );
            PointValue::Double(number)
        }
        PointDataType::String => value
            .as_str()
            .map(|text| PointValue::String(text.to_owned()))
            .with_context(|| format!("{}: value 必须是 String", method.id))?,
        PointDataType::DoubleArray => {
            let items = value
                .as_array()
                .with_context(|| format!("{}: value 必须是 Double[]", method.id))?;
            let mut numbers = Vec::with_capacity(items.len());
            for item in items {
                let number = item
                    .as_float()
                    .or_else(|| item.as_integer().map(|number| number as f64))
                    .with_context(|| format!("{}: value 元素必须是 Double", method.id))?;
                anyhow::ensure!(
                    number.is_finite(),
                    "{}: value 不能包含 NaN/Infinity",
                    method.id
                );
                numbers.push(number);
            }
            PointValue::DoubleArray(numbers)
        }
        PointDataType::Int32Array => {
            let items = value
                .as_array()
                .with_context(|| format!("{}: value 必须是 Int32[]", method.id))?;
            let mut numbers = Vec::with_capacity(items.len());
            for item in items {
                let number = item
                    .as_integer()
                    .and_then(|number| i32::try_from(number).ok())
                    .with_context(|| format!("{}: value 元素超出 Int32 范围", method.id))?;
                numbers.push(number);
            }
            PointValue::Int32Array(numbers)
        }
        PointDataType::Enum => {
            let enum_name = target
                .enum_type
                .as_deref()
                .with_context(|| format!("枚举点位 {} 缺少 enum_type", target.id))?;
            let enum_config = enums
                .iter()
                .find(|item| item.id == enum_name)
                .with_context(|| format!("找不到枚举类型 {enum_name}"))?;
            let resolved = enum_config
                .resolve_value(value)
                .map_err(anyhow::Error::msg)
                .with_context(|| {
                    format!("{}: value 不是枚举 {} 的合法取值", method.id, enum_name)
                })?;
            PointValue::Int32(resolved)
        }
        other => bail!(
            "{}: 目标点位类型 {:?} 不支持 Methods 写入",
            method.id,
            other
        ),
    };

    Ok(parsed)
}

fn data_type_id(kind: MethodArgType) -> DataTypeId {
    match kind {
        MethodArgType::Boolean => DataTypeId::Boolean,
        MethodArgType::Int32 | MethodArgType::Int32Array => DataTypeId::Int32,
        MethodArgType::UInt32 => DataTypeId::UInt32,
        MethodArgType::Int64 => DataTypeId::Int64,
        MethodArgType::Double | MethodArgType::DoubleArray => DataTypeId::Double,
        MethodArgType::String => DataTypeId::String,
        MethodArgType::Structure => DataTypeId::Structure,
    }
}

fn build_arguments(
    args: &[MethodArgConfig],
    struct_nodes: &HashMap<String, NodeId>,
) -> Result<Vec<Argument>> {
    args.iter()
        .map(|arg| {
            let data_type = match arg.data_type {
                MethodArgType::Structure => {
                    let struct_name = arg
                        .struct_type
                        .as_deref()
                        .with_context(|| format!("参数 {} 缺少 struct_type", arg.name))?;
                    struct_nodes.get(struct_name).cloned().with_context(|| {
                        format!("参数 {} 引用的结构类型 {struct_name} 未注册", arg.name)
                    })?
                }
                kind => data_type_id(kind).into(),
            };
            Ok(Argument {
                name: arg.name.as_str().into(),
                data_type,
                value_rank: arg.data_type.value_rank(),
                // value_rank > 0 时 OPC UA 二进制编码要求 array_dimensions 至少包含 rank 个维度；
                // 0 表示该维度长度未知（与 UA 规范一致）。
                array_dimensions: arg.data_type.is_array().then(|| vec![0]),
                description: arg
                    .description
                    .as_deref()
                    .map_or_else(LocalizedText::null, LocalizedText::from),
            })
        })
        .collect()
}

/// 注册全部 `[[methods]]` 节点并写入 `ServerShared::methods` 与认证器的角色策略。
pub(crate) fn register_methods(
    space: &mut AddressSpace,
    shared: &ServerShared,
    auth: &LabAuthManager,
    points: &PointsConfig,
    object_nodes: &HashMap<String, NodeId>,
    struct_nodes: &HashMap<String, NodeId>,
) -> Result<()> {
    let points_by_id: HashMap<&str, &PointConfig> = points
        .points
        .iter()
        .map(|point| (point.id.as_str(), point))
        .collect();

    for method in &points.methods {
        let parent_node = object_nodes
            .get(&method.parent)
            .cloned()
            .with_context(|| format!("找不到方法 {} 的父对象: {}", method.id, method.parent))?;
        let ns = parent_node.namespace;
        let target = points_by_id
            .get(method.target.as_str())
            .with_context(|| format!("找不到方法 {} 的目标点位: {}", method.id, method.target))?;
        let target_node = shared
            .node_by_point
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .get(&method.target)
            .cloned()
            .with_context(|| format!("方法 {} 的目标点位未注册: {}", method.id, method.target))?;
        anyhow::ensure!(
            target_node.namespace == ns,
            "方法 {} 与目标点位 {} 的 namespace 不一致",
            method.id,
            method.target
        );

        let input_arguments = build_arguments(&method.input_args, struct_nodes)?;
        let output_arguments = build_arguments(&method.output_args, struct_nodes)?;
        let enum_choices = if target.data_type == PointDataType::Enum {
            Some(enum_choices(target, &points.enums)?)
        } else {
            None
        };
        let fixed_value = method
            .value
            .as_ref()
            .map(|_| fixed_point_value(method, target, &points.enums))
            .transpose()?;

        let node_id = NodeId::new(ns, method.id.as_str());
        let mut builder = MethodBuilder::new(
            &node_id,
            QualifiedName::new(ns, method.browse_name()),
            method.display_name.as_str(),
        )
        .component_of(parent_node.clone())
        .executable(true)
        .user_executable(true);
        if let Some(description) = method.description.as_deref() {
            builder = builder.description(description);
        }
        if !input_arguments.is_empty() {
            let input_node_id = NodeId::new(ns, format!("{}.InputArguments", method.id).as_str());
            builder = builder.input_args(&mut *space, &input_node_id, &input_arguments);
        }
        if !output_arguments.is_empty() {
            let output_node_id = NodeId::new(ns, format!("{}.OutputArguments", method.id).as_str());
            builder = builder.output_args(&mut *space, &output_node_id, &output_arguments);
        }
        if !builder.insert(&mut *space) {
            bail!("创建方法节点 {}（{}）失败", method.id, node_id);
        }

        shared
            .methods
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .insert(
                node_id.clone(),
                MethodBinding {
                    config_id: method.id.clone(),
                    target: method.target.clone(),
                    target_node,
                    target_type: target.data_type,
                    fixed_value,
                    input_arg: method.input_arg().cloned(),
                    output_arg: method.output_arg().cloned(),
                    enum_choices,
                },
            );
        auth.register_method(node_id, &method.role);
    }
    Ok(())
}

/// 输入 Variant 先按声明类型校验，再转换为目标点位类型。
fn input_point_value(
    arg: &MethodArgConfig,
    variant: &Variant,
    target_type: PointDataType,
    enum_choices: Option<&[EnumChoice]>,
    structure: Option<&CompiledStruct>,
) -> Result<PointValue, StatusCode> {
    match arg.data_type {
        MethodArgType::Boolean => match variant {
            Variant::Boolean(value) => Ok(PointValue::Boolean(*value)),
            _ => Err(StatusCode::BadTypeMismatch),
        },
        MethodArgType::Int32 => {
            let Variant::Int32(value) = variant else {
                return Err(StatusCode::BadTypeMismatch);
            };
            if target_type == PointDataType::Enum
                && !enum_choices
                    .is_some_and(|choices| choices.iter().any(|entry| entry.value == *value))
            {
                return Err(StatusCode::BadOutOfRange);
            }
            Ok(PointValue::Int32(*value))
        }
        MethodArgType::UInt32 => {
            let Variant::UInt32(value) = variant else {
                return Err(StatusCode::BadTypeMismatch);
            };
            match target_type {
                PointDataType::Int64 => Ok(PointValue::Int64(i64::from(*value))),
                _ => Err(StatusCode::BadTypeMismatch),
            }
        }
        MethodArgType::Int64 => match variant {
            Variant::Int64(value) => Ok(PointValue::Int64(*value)),
            _ => Err(StatusCode::BadTypeMismatch),
        },
        MethodArgType::Double => {
            let Variant::Double(value) = variant else {
                return Err(StatusCode::BadTypeMismatch);
            };
            if value.is_finite() {
                Ok(PointValue::Double(*value))
            } else {
                Err(StatusCode::BadOutOfRange)
            }
        }
        MethodArgType::String => {
            let Variant::String(text) = variant else {
                return Err(StatusCode::BadTypeMismatch);
            };
            let text = text.as_ref();
            if text.contains('\0') {
                return Err(StatusCode::BadInvalidArgument);
            }
            if target_type == PointDataType::Enum {
                let choices = enum_choices.ok_or(StatusCode::BadTypeMismatch)?;
                let value = choices
                    .iter()
                    .find(|entry| entry.matches(text))
                    .map(|entry| entry.value)
                    .ok_or(StatusCode::BadInvalidArgument)?;
                return Ok(PointValue::Int32(value));
            }
            Ok(PointValue::String(text.to_owned()))
        }
        MethodArgType::DoubleArray => {
            let Variant::Array(array) = variant else {
                return Err(StatusCode::BadTypeMismatch);
            };
            let mut numbers = Vec::with_capacity(array.values.len());
            for item in &array.values {
                let Variant::Double(value) = item else {
                    return Err(StatusCode::BadTypeMismatch);
                };
                if !value.is_finite() {
                    return Err(StatusCode::BadOutOfRange);
                }
                numbers.push(*value);
            }
            Ok(PointValue::DoubleArray(numbers))
        }
        MethodArgType::Int32Array => {
            let Variant::Array(array) = variant else {
                return Err(StatusCode::BadTypeMismatch);
            };
            let mut numbers = Vec::with_capacity(array.values.len());
            for item in &array.values {
                let Variant::Int32(value) = item else {
                    return Err(StatusCode::BadTypeMismatch);
                };
                numbers.push(*value);
            }
            Ok(PointValue::Int32Array(numbers))
        }
        MethodArgType::Structure => {
            let codec = structure.ok_or(StatusCode::BadTypeMismatch)?;
            let value = codec
                .decode_point_value(variant)
                .ok_or(StatusCode::BadTypeMismatch)?;
            if let PointValue::Structure(struct_value) = &value {
                validate_structure_sample(struct_value)?;
            }
            Ok(value)
        }
    }
}

/// 目标点位的新值转换为声明输出类型；UInt32 由 Int64 做范围收窄。
fn output_variant(
    arg: &MethodArgConfig,
    value: &PointValue,
    structure: Option<&CompiledStruct>,
) -> Result<Variant, StatusCode> {
    match (arg.data_type, value) {
        (MethodArgType::Boolean, PointValue::Boolean(value)) => Ok(Variant::Boolean(*value)),
        (MethodArgType::Int32, PointValue::Int32(value)) => Ok(Variant::Int32(*value)),
        (MethodArgType::UInt32, PointValue::Int64(value)) => {
            let value = u32::try_from(*value).map_err(|_| StatusCode::BadOutOfRange)?;
            Ok(Variant::UInt32(value))
        }
        (MethodArgType::Int64, PointValue::Int64(value)) => Ok(Variant::Int64(*value)),
        (MethodArgType::Double, PointValue::Double(value)) => Ok(Variant::Double(*value)),
        (MethodArgType::String, PointValue::String(value)) => {
            Ok(Variant::String(value.as_str().into()))
        }
        (MethodArgType::DoubleArray, PointValue::DoubleArray(values)) => {
            Ok(Variant::from(values.clone()))
        }
        (MethodArgType::Int32Array, PointValue::Int32Array(values)) => {
            Ok(Variant::from(values.clone()))
        }
        (MethodArgType::Structure, PointValue::Structure(_)) => {
            let codec = structure.ok_or(StatusCode::BadInternalError)?;
            match point_value_to_variant_with_codec(value, Some(codec)) {
                Variant::Empty => Err(StatusCode::BadInternalError),
                variant => Ok(variant),
            }
        }
        _ => Err(StatusCode::BadTypeMismatch),
    }
}

fn point_error_status(error: &PointError) -> StatusCode {
    match error {
        PointError::NotFound(_) => StatusCode::BadNodeIdUnknown,
        PointError::NotWritable(_) => StatusCode::BadNotWritable,
        PointError::TypeMismatch(_) => StatusCode::BadTypeMismatch,
        PointError::OutOfRange { .. } => StatusCode::BadOutOfRange,
        PointError::InvalidValue(_) => StatusCode::BadInvalidArgument,
        PointError::AlreadyExists(_)
        | PointError::MappingConflict(_)
        | PointError::LockPoisoned => StatusCode::BadInternalError,
    }
}

/// 执行一次方法调用：参数校验 → 预检输出值 → PointStore 写入。
pub(crate) fn execute_method(
    shared: &ServerShared,
    binding: &MethodBinding,
    arguments: &[Variant],
) -> Result<(PointState, Vec<Variant>), (StatusCode, &'static str)> {
    let structure = shared.structure_codec_for_node(&binding.target_node);
    let value = match (&binding.input_arg, &binding.fixed_value) {
        (Some(arg), _) => {
            let Some(input) = arguments.first() else {
                return Err((StatusCode::BadArgumentsMissing, "argument-missing"));
            };
            if arguments.len() > 1 {
                return Err((StatusCode::BadTooManyArguments, "argument-count"));
            }
            input_point_value(
                arg,
                input,
                binding.target_type,
                binding.enum_choices.as_deref(),
                structure.as_deref(),
            )
            .map_err(|status| (status, "input-argument"))?
        }
        (None, Some(value)) => {
            if !arguments.is_empty() {
                return Err((StatusCode::BadTooManyArguments, "argument-count"));
            }
            value.clone()
        }
        (None, None) => return Err((StatusCode::BadInternalError, "missing-action-value")),
    };

    // 先校验输出参数能否表示目标值，再落库；避免“已经写入但返回参数失败”
    // 让调用方误以为方法整体失败。
    let outputs = match &binding.output_arg {
        Some(arg) => {
            vec![
                output_variant(arg, &value, structure.as_deref())
                    .map_err(|status| (status, "output-argument"))?,
            ]
        }
        None => Vec::new(),
    };

    let state = shared
        .point_store
        .write_external(&binding.target, value)
        .map_err(|error| (point_error_status(&error), "point-write"))?;
    // 与 Client Write 路径一致：写入成功落库后进入共享 WriteBackQueue，
    // 由数据源（如 DTSP）的写回线程按当前映射下发。
    if let Some(queue) = &shared.write_back {
        queue.push(PointWriteRequest {
            point_id: binding.target.clone(),
            value: state.value.clone(),
        });
    }
    Ok((state, outputs))
}

/// 审计参数文本：换行归一化并截断到 200 字符。
pub(crate) fn audit_args(arguments: &[Variant]) -> String {
    if arguments.is_empty() {
        return "-".into();
    }
    let mut text = arguments
        .iter()
        .map(variant_to_string)
        .collect::<Vec<_>>()
        .join(",");
    text = text.replace(['\r', '\n'], " ");
    if text.chars().count() > 200 {
        text = text.chars().take(200).collect();
        text.push('…');
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;
    use opcua::types::VariantScalarTypeId;

    fn arg(kind: MethodArgType) -> MethodArgConfig {
        MethodArgConfig {
            name: "Value".into(),
            data_type: kind,
            struct_type: None,
            description: None,
        }
    }

    #[test]
    fn string_input_rejects_embedded_nul() {
        let variant = Variant::String("a\0b".into());
        assert_eq!(
            input_point_value(
                &arg(MethodArgType::String),
                &variant,
                PointDataType::String,
                None,
                None
            ),
            Err(StatusCode::BadInvalidArgument)
        );
    }

    #[test]
    fn double_input_rejects_non_finite_values() {
        for value in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
            assert_eq!(
                input_point_value(
                    &arg(MethodArgType::Double),
                    &Variant::Double(value),
                    PointDataType::Double,
                    None,
                    None
                ),
                Err(StatusCode::BadOutOfRange)
            );
        }
    }

    #[test]
    fn uint32_input_maps_to_int64_target() {
        assert_eq!(
            input_point_value(
                &arg(MethodArgType::UInt32),
                &Variant::UInt32(42),
                PointDataType::Int64,
                None,
                None
            ),
            Ok(PointValue::Int64(42))
        );
    }

    #[test]
    fn array_inputs_require_matching_element_type() {
        let array = opcua::types::Array {
            value_type: VariantScalarTypeId::Double,
            values: vec![Variant::Double(1.0), Variant::Int32(2)],
            dimensions: None,
        };
        assert_eq!(
            input_point_value(
                &arg(MethodArgType::DoubleArray),
                &Variant::Array(Box::new(array)),
                PointDataType::DoubleArray,
                None,
                None
            ),
            Err(StatusCode::BadTypeMismatch)
        );
    }

    #[test]
    fn output_uint32_checks_range() {
        let arg = arg(MethodArgType::UInt32);
        assert_eq!(
            output_variant(&arg, &PointValue::Int64(42), None),
            Ok(Variant::UInt32(42))
        );
        assert_eq!(
            output_variant(&arg, &PointValue::Int64(i64::from(u32::MAX) + 1), None),
            Err(StatusCode::BadOutOfRange)
        );
    }

    #[test]
    fn audit_args_sanitizes_and_truncates() {
        let long = Variant::String(format!("line1\n{}", "x".repeat(300)).as_str().into());
        let text = audit_args(&[long]);
        assert!(!text.contains('\n'));
        assert!(text.chars().count() <= 201, "{}", text.chars().count());
    }
}
