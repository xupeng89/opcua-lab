//! OPC UA Methods 配置：方法节点签名与“写点位”动作。
//!
//! 只提供一种动作：把固定值或唯一输入参数写入 `target` 点位，并把写入后的
//! 值作为唯一输出参数返回。参数支持内置标量与一维数组（Double[] / Int32[]，
//! 数组目标仅支持对应类型）；方法节点本身不带业务逻辑，执行仍由 Server 侧完成；
//! 这样配置可以独立校验，客户端也能通过 `InputArguments` 读到完整签名。

use crate::points::{PointAccess, PointConfig, PointDataType, PointsConfig};
/// OPC UA 内置 DataType 的 Numeric NodeId（ns=0，遵循 OPC UA 标准）。
const UA_NS0ID_BOOLEAN: u32 = 1;
const UA_NS0ID_INT32: u32 = 6;
const UA_NS0ID_UINT32: u32 = 7;
const UA_NS0ID_INT64: u32 = 8;
const UA_NS0ID_DOUBLE: u32 = 11;
const UA_NS0ID_STRING: u32 = 12;
const UA_NS0ID_STRUCTURE: u32 = 22;
use serde::Deserialize;
use std::collections::{HashMap, HashSet};

/// 方法参数类型；覆盖内置标量、一维 Double[] / Int32[] 数组与配置内自定义结构。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MethodArgType {
    Boolean,
    Int32,
    #[serde(rename = "uint32")]
    UInt32,
    Int64,
    Double,
    String,
    DoubleArray,
    Int32Array,
    /// 自定义结构类型，需在参数上同时配置 `struct_type`。
    Structure,
}

impl MethodArgType {
    /// UA 内置类型的 Numeric NodeId（ns=0）。
    pub const fn ua_data_type_id(self) -> u32 {
        match self {
            Self::Boolean => UA_NS0ID_BOOLEAN,
            Self::Int32 => UA_NS0ID_INT32,
            Self::UInt32 => UA_NS0ID_UINT32,
            Self::Int64 => UA_NS0ID_INT64,
            Self::Double | Self::DoubleArray => UA_NS0ID_DOUBLE,
            Self::String => UA_NS0ID_STRING,
            Self::Int32Array => UA_NS0ID_INT32,
            // 结构参数的 Method 签名使用实际结构 DataType NodeId；此处仅作为标准基类型占位。
            Self::Structure => UA_NS0ID_STRUCTURE,
        }
    }

    /// 参数是否为数组类型（Argument.valueRank 为 1；标量为 -1）。
    pub const fn is_array(self) -> bool {
        matches!(self, Self::DoubleArray | Self::Int32Array)
    }

    /// 写入 `ua::Argument.value_rank` 的值。
    pub const fn value_rank(self) -> i32 {
        if self.is_array() { 1 } else { -1 }
    }

    /// 配置里展示的类型名；与方法签名、错误信息保持一致。
    pub const fn label(self) -> &'static str {
        match self {
            Self::Boolean => "Boolean",
            Self::Int32 => "Int32",
            Self::UInt32 => "UInt32",
            Self::Int64 => "Int64",
            Self::Double => "Double",
            Self::String => "String",
            Self::DoubleArray => "Double[]",
            Self::Int32Array => "Int32[]",
            Self::Structure => "Structure",
        }
    }

    /// 输入参数能否写入该点位类型。
    ///
    /// `UInt32` 是本项目唯一没有对应 PointValue 的标量：内部按 `Int64` 承载，
    /// 由回调做 0..=u32::MAX 的范围检查。
    pub const fn can_write(self, point: PointDataType) -> bool {
        matches!(
            (self, point),
            (Self::Boolean, PointDataType::Boolean)
                | (Self::Int32, PointDataType::Int32)
                | (Self::Int32, PointDataType::Enum)
                | (Self::UInt32, PointDataType::Int64)
                | (Self::Int64, PointDataType::Int64)
                | (Self::Double, PointDataType::Double)
                | (Self::String, PointDataType::String)
                | (Self::String, PointDataType::Enum)
                | (Self::DoubleArray, PointDataType::DoubleArray)
                | (Self::Int32Array, PointDataType::Int32Array)
                | (Self::Structure, PointDataType::Structure)
        )
    }

    /// 点位值能否作为该输出参数返回。
    pub const fn can_read(self, point: PointDataType) -> bool {
        matches!(
            (point, self),
            (PointDataType::Boolean, Self::Boolean)
                | (PointDataType::Int32, Self::Int32)
                | (PointDataType::Enum, Self::Int32)
                | (PointDataType::Int64, Self::UInt32)
                | (PointDataType::Int64, Self::Int64)
                | (PointDataType::Double, Self::Double)
                | (PointDataType::String, Self::String)
                | (PointDataType::DoubleArray, Self::DoubleArray)
                | (PointDataType::Int32Array, Self::Int32Array)
                | (PointDataType::Structure, Self::Structure)
        )
    }
}

/// 一个方法参数：名称、类型、可选描述。
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MethodArgConfig {
    pub name: String,
    #[serde(rename = "type")]
    pub data_type: MethodArgType,
    /// `type = "structure"` 时必填，指向 `[[struct_types]]` 的 ID。
    #[serde(default)]
    pub struct_type: Option<String>,
    #[serde(default)]
    pub description: Option<String>,
}

/// 一个方法节点及其写入动作。
///
/// 方法节点随 `parent` 对象所属命名空间注册；跨 ns 由端点校验负责。
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MethodConfig {
    pub id: String,
    pub display_name: String,
    pub parent: String,
    /// 可调用角色；`admin` 始终可调用。
    pub role: String,
    /// BrowseName；缺省使用 `id`，避免简单配置重复写两遍。
    #[serde(default)]
    pub browse_name: Option<String>,
    #[serde(default)]
    pub description: Option<String>,
    /// 非幂等方法由 TUI 做二次确认；协议层不强制。
    #[serde(default)]
    pub idempotent: bool,
    /// v1 最多一个输入参数；有固定 `value` 时不允许再配置输入参数。
    #[serde(default)]
    pub input_args: Vec<MethodArgConfig>,
    /// v1 最多一个输出参数；写入成功后返回目标点位的新值。
    #[serde(default)]
    pub output_args: Vec<MethodArgConfig>,
    /// 写入目标点位 ID。
    pub target: String,
    /// 固定写入值；缺省时使用唯一的输入参数。
    #[serde(default)]
    pub value: Option<toml::Value>,
}

impl MethodConfig {
    /// BrowseName 缺省回退 ID。
    pub fn browse_name(&self) -> &str {
        self.browse_name.as_deref().unwrap_or(&self.id)
    }

    /// 固定值模式下不允许输入参数；参数模式下必须且只能有一个输入参数。
    pub fn input_arg(&self) -> Option<&MethodArgConfig> {
        self.input_args.first()
    }

    pub fn output_arg(&self) -> Option<&MethodArgConfig> {
        self.output_args.first()
    }
}

/// 校验 `[[methods]]`；由 [`crate::validate_points`] 统一调用。
///
/// 节点 ID 与对象、点位共用命名空间；父节点必须是对象，目标必须是标量或一维数组点位。
pub fn validate_methods(config: &PointsConfig) -> anyhow::Result<()> {
    let object_ids: HashSet<&str> = config
        .objects
        .iter()
        .map(|object| object.id.as_str())
        .collect();
    let points: HashMap<&str, &PointConfig> = config
        .points
        .iter()
        .map(|point| (point.id.as_str(), point))
        .collect();

    let mut node_ids: HashSet<&str> = object_ids.iter().copied().collect();
    node_ids.extend(points.keys().copied());
    node_ids.extend(
        config
            .enums
            .iter()
            .map(|enum_config| enum_config.id.as_str()),
    );

    let mut method_ids = HashSet::new();

    for method in &config.methods {
        crate::validator::reject_nul_text(
            method.id.as_str(),
            "Method display_name",
            &method.display_name,
        )?;
        crate::validator::reject_nul_text(
            method.id.as_str(),
            "Method browse_name",
            method.browse_name(),
        )?;
        if method.id.trim().is_empty() || method.display_name.trim().is_empty() {
            anyhow::bail!("Method ID 和 DisplayName 不能为空");
        }
        if method.browse_name().trim().is_empty() {
            anyhow::bail!("{}: browse_name 不能为空白", method.id);
        }
        if method.role.trim().is_empty() {
            anyhow::bail!("{}: role 不能为空", method.id);
        }

        // 方法节点随父对象命名空间注册；跨 ns 由端点校验负责。
        if !node_ids.insert(method.id.as_str()) {
            anyhow::bail!("节点 ID 重复: {}", method.id);
        }
        if !method_ids.insert(method.id.as_str()) {
            anyhow::bail!("Method ID 重复: {}", method.id);
        }

        if !object_ids.contains(method.parent.as_str()) {
            anyhow::bail!("方法 {} 引用了不存在的父对象 {}", method.id, method.parent);
        }

        if let Some(description) = method.description.as_deref() {
            let trimmed = description.trim();
            if trimmed.is_empty() {
                anyhow::bail!("{}: description 不能为空白", method.id);
            }
            if trimmed.chars().count() > 200 {
                anyhow::bail!("{}: description 超过 200 字符", method.id);
            }
            crate::validator::reject_nul_text(
                method.id.as_str(),
                "Method description",
                description,
            )?;
        }

        // 方法/父对象/目标点位的 ns 一致性由端点视角的
        // validate_namespaces_for_endpoint 校验：未暴露节点应跳过而非阻断启动。

        let Some(target) = points.get(method.target.as_str()) else {
            anyhow::bail!(
                "方法 {} 引用了不存在的目标点位 {}",
                method.id,
                method.target
            );
        };
        // 目标点位与方法 ns 的一致性由端点校验负责（未暴露时跳过）。

        if target.access != PointAccess::ReadWrite {
            anyhow::bail!(
                "方法 {} 的目标点位 {} 是只读（access = read_only），不能作为写入目标",
                method.id,
                method.target
            );
        }
        if target.data_type == PointDataType::Structure && method.value.is_some() {
            anyhow::bail!(
                "方法 {} 的目标点位 {} 是结构类型，不支持固定 value；请使用 type = \"structure\" 的输入参数",
                method.id,
                method.target
            );
        }
        if !matches!(
            target.data_type,
            PointDataType::Boolean
                | PointDataType::Int32
                | PointDataType::Int64
                | PointDataType::Double
                | PointDataType::String
                | PointDataType::Enum
                | PointDataType::DoubleArray
                | PointDataType::Int32Array
                | PointDataType::Structure
        ) {
            anyhow::bail!(
                "方法 {} 的目标点位 {} 必须是标量、一维数组或结构（Boolean/Int32/Int64/Double/String/Enum/Double[]/Int32[]/Structure）",
                method.id,
                method.target
            );
        }

        if method.input_args.len() > 1 {
            anyhow::bail!("{}: v1 最多支持一个 input_args", method.id);
        }
        if method.output_args.len() > 1 {
            anyhow::bail!("{}: v1 最多支持一个 output_args", method.id);
        }

        let mut arg_names = HashSet::new();
        for arg in method.input_args.iter().chain(&method.output_args) {
            crate::validator::reject_nul_text(method.id.as_str(), "Method 参数 name", &arg.name)?;
            if arg.name.trim().is_empty() {
                anyhow::bail!("{}: 参数 name 不能为空", method.id);
            }
            if !arg_names.insert(arg.name.as_str()) {
                anyhow::bail!("{}: 参数名重复 {}", method.id, arg.name);
            }
            match arg.data_type {
                MethodArgType::Structure => {
                    let Some(struct_name) = arg.struct_type.as_deref() else {
                        anyhow::bail!(
                            "{}: 参数 {} 为 structure 类型，必须配置 struct_type",
                            method.id,
                            arg.name
                        );
                    };
                    if struct_name.trim().is_empty() {
                        anyhow::bail!("{}: 参数 {} 的 struct_type 不能为空白", method.id, arg.name);
                    }
                    if !config
                        .struct_types
                        .iter()
                        .any(|item| item.id == struct_name)
                    {
                        anyhow::bail!(
                            "{}: 参数 {} 引用了不存在的结构类型 {struct_name}",
                            method.id,
                            arg.name
                        );
                    }
                }
                _ if arg.struct_type.is_some() => anyhow::bail!(
                    "{}: 参数 {} 只有 type = \"structure\" 才能配置 struct_type",
                    method.id,
                    arg.name
                ),
                _ => {}
            }
            if let Some(description) = arg.description.as_deref() {
                let trimmed = description.trim();
                if trimmed.is_empty() {
                    anyhow::bail!("{}: 参数 {} description 不能为空白", method.id, arg.name);
                }
                if trimmed.chars().count() > 200 {
                    anyhow::bail!("{}: 参数 {} description 超过 200 字符", method.id, arg.name);
                }
                crate::validator::reject_nul_text(
                    method.id.as_str(),
                    "Method 参数 description",
                    description,
                )?;
            }
        }

        match (&method.value, method.input_arg()) {
            (Some(_), Some(arg)) => anyhow::bail!(
                "{}: 已配置固定 value，不能再配置 input_args（{}）",
                method.id,
                arg.name
            ),
            (None, None) => anyhow::bail!("{}: 缺少 value 时必须配置一个 input_args", method.id),
            (None, Some(arg)) if !arg.data_type.can_write(target.data_type) => anyhow::bail!(
                "{}: 输入参数 {} 类型 {} 无法写入目标点位 {}（{}）",
                method.id,
                arg.name,
                arg.data_type.label(),
                method.target,
                point_type_label(target.data_type)
            ),
            (None, Some(arg))
                if arg.data_type == MethodArgType::Structure
                    && arg.struct_type.as_deref() != target.struct_type.as_deref() =>
            {
                anyhow::bail!(
                    "{}: 输入参数 {} 的结构类型 {} 与目标点位 {} 的 struct_type {} 不一致",
                    method.id,
                    arg.name,
                    arg.struct_type.as_deref().unwrap_or("<missing>"),
                    method.target,
                    target.struct_type.as_deref().unwrap_or("<missing>")
                );
            }
            _ => {}
        }

        if let Some(value) = &method.value {
            validate_fixed_value(method, target, value, config)?;
        }

        if let Some(arg) = method.output_arg() {
            if !arg.data_type.can_read(target.data_type) {
                anyhow::bail!(
                    "{}: 输出参数 {} 类型 {} 无法返回目标点位 {}（{}）",
                    method.id,
                    arg.name,
                    arg.data_type.label(),
                    method.target,
                    point_type_label(target.data_type)
                );
            }
            if arg.data_type == MethodArgType::Structure
                && arg.struct_type.as_deref() != target.struct_type.as_deref()
            {
                anyhow::bail!(
                    "{}: 输出参数 {} 的结构类型 {} 与目标点位 {} 的 struct_type {} 不一致",
                    method.id,
                    arg.name,
                    arg.struct_type.as_deref().unwrap_or("<missing>"),
                    method.target,
                    target.struct_type.as_deref().unwrap_or("<missing>")
                );
            }
        }
    }

    Ok(())
}

fn validate_fixed_value(
    method: &MethodConfig,
    target: &PointConfig,
    value: &toml::Value,
    config: &PointsConfig,
) -> anyhow::Result<()> {
    if target.data_type == PointDataType::Enum {
        let Some(enum_name) = target.enum_type.as_deref() else {
            anyhow::bail!(
                "{}: 目标点位 {} 缺少 enum_type，无法校验 value",
                method.id,
                method.target
            );
        };
        let Some(enum_config) = config.enums.iter().find(|item| item.id == enum_name) else {
            anyhow::bail!(
                "{}: 目标点位 {} 引用了不存在的枚举类型 {enum_name}",
                method.id,
                method.target
            );
        };
        enum_config
            .resolve_value(value)
            .map_err(|message| anyhow::anyhow!("{}: {message}", method.id))?;
        return Ok(());
    }
    let valid = match target.data_type {
        PointDataType::Boolean => value.as_bool().is_some(),
        PointDataType::Int32 => value
            .as_integer()
            .and_then(|number| i32::try_from(number).ok())
            .is_some(),
        PointDataType::Int64 => value.as_integer().is_some(),
        PointDataType::Double => value
            .as_float()
            .or_else(|| value.as_integer().map(|number| number as f64))
            .is_some_and(f64::is_finite),
        PointDataType::String => value.as_str().is_some_and(|text| !text.contains('\0')),
        PointDataType::DoubleArray => value.as_array().is_some_and(|items| {
            items.iter().all(|item| {
                item.as_float()
                    .or_else(|| item.as_integer().map(|number| number as f64))
                    .is_some_and(f64::is_finite)
            })
        }),
        PointDataType::Int32Array => value.as_array().is_some_and(|items| {
            items.iter().all(|item| {
                item.as_integer()
                    .and_then(|number| i32::try_from(number).ok())
                    .is_some()
            })
        }),
        _ => false,
    };

    if !valid {
        anyhow::bail!(
            "{}: value 与目标点位 {} 的类型 {} 不匹配",
            method.id,
            method.target,
            point_type_label(target.data_type)
        );
    }
    Ok(())
}

fn point_type_label(point: PointDataType) -> &'static str {
    match point {
        PointDataType::Boolean => "Boolean",
        PointDataType::Int32 => "Int32",
        PointDataType::Int64 => "Int64",
        PointDataType::Double => "Double",
        PointDataType::String => "String",
        PointDataType::DoubleArray => "Double[]",
        PointDataType::Int32Array => "Int32[]",
        PointDataType::Struct => "Struct",
        PointDataType::Enum => "Enum",
        PointDataType::Structure => "Structure",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::validate_points;

    fn parse(methods: &str) -> PointsConfig {
        let text = format!(
            r#"[[objects]]
id = "Process"
browse_name = "Process"
display_name = "Process"

[[points]]
id = "Counter"
parent = "Process"
browse_name = "Counter"
display_name = "Counter"
data_type = "int64"
initial_value = 0
access = "read_write"

[[points]]
id = "Running"
parent = "Process"
browse_name = "Running"
display_name = "Running"
data_type = "boolean"
initial_value = false
access = "read_write"
{methods}"#
        );
        toml::from_str(&text).expect("解析点位配置失败")
    }

    #[test]
    fn method_text_fields_reject_embedded_nul() {
        let valid = r#"
[[methods]]
id = "ResetCounter"
display_name = "Reset Counter"
parent = "Process"
role = "operator"
target = "Counter"
value = 0
idempotent = true
"#;
        let cases = [
            (
                "Method display_name",
                valid.replace("Reset Counter", "Reset\\u0000Counter"),
            ),
            (
                "Method browse_name",
                valid.replace(
                    "display_name = \"Reset Counter\"",
                    "browse_name = \"Reset\\u0000Counter\"\ndisplay_name = \"Reset Counter\"",
                ),
            ),
            (
                "Method 参数 name",
                r#"
[[methods]]
id = "SetRunning"
display_name = "Set Running"
parent = "Process"
role = "operator"
target = "Running"
input_args = [{ name = "Flag\u0000", type = "boolean" }]
"#
                .to_owned(),
            ),
        ];
        for (label, methods) in cases {
            let error = validate_points(&parse(&methods)).expect_err(label);
            assert!(
                error.to_string().contains("NUL"),
                "{label}: 应报告 NUL，实际为 {error}"
            );
        }
    }

    #[test]
    fn fixed_value_method_passes_validation() {
        let config = parse(
            r#"
[[methods]]
id = "ResetCounter"
display_name = "Reset Counter"
parent = "Process"
role = "operator"
target = "Counter"
value = 0
idempotent = true
"#,
        );

        validate_points(&config).expect("固定值方法应通过校验");
        let method = &config.methods[0];
        assert_eq!(method.browse_name(), "ResetCounter");
    }

    #[test]
    fn fixed_string_value_rejects_embedded_nul() {
        let config = |value: &str| -> PointsConfig {
            toml::from_str(&format!(
                r#"[[objects]]
id = "Process"
browse_name = "Process"
display_name = "Process"

[[points]]
id = "Label"
parent = "Process"
browse_name = "Label"
display_name = "Label"
data_type = "string"
initial_value = "ok"
access = "read_write"

[[methods]]
id = "SetLabel"
display_name = "Set Label"
parent = "Process"
role = "operator"
target = "Label"
value = "{value}"
"#
            ))
            .expect("解析点位配置失败")
        };

        validate_points(&config("good")).expect("合法 String 固定值应通过校验");
        let error = validate_points(&config("bad\\u0000value")).expect_err("NUL 固定值应被拒绝");
        assert!(error.to_string().contains("value 与目标点位"), "{error}");
    }

    fn enum_points(methods: &str) -> PointsConfig {
        let text = format!(
            r#"[[objects]]
id = "Process"
browse_name = "Process"
display_name = "Process"

[[enums]]
id = "ProcessMode"
display_name = "过程模式"
variants = [
  {{ name = "Idle", value = 0 }},
  {{ name = "Running", value = 10, display_name = "运行" }},
]

[[points]]
id = "Mode"
parent = "Process"
browse_name = "Mode"
display_name = "模式"
data_type = "enum"
enum_type = "ProcessMode"
initial_value = "Idle"
access = "read_write"
{methods}"#
        );
        toml::from_str(&text).expect("解析枚举点位配置失败")
    }

    #[test]
    fn enum_method_accepts_variant_or_number_arguments() {
        let fixed_name = enum_points(
            r#"
[[methods]]
id = "SetModeFixed"
display_name = "Set Mode Fixed"
parent = "Process"
role = "operator"
target = "Mode"
value = "Running"
output_args = [{ name = "Current", type = "int32" }]
"#,
        );
        validate_points(&fixed_name).expect("固定值写枚举应按变体名校验");

        let fixed_number = enum_points(
            r#"
[[methods]]
id = "SetModeNumber"
display_name = "Set Mode Number"
parent = "Process"
role = "operator"
target = "Mode"
value = 10
"#,
        );
        validate_points(&fixed_number).expect("固定值写枚举应按枚举值校验");

        let by_int = enum_points(
            r#"
[[methods]]
id = "SetModeInt"
display_name = "Set Mode Int"
parent = "Process"
role = "operator"
target = "Mode"
input_args = [{ name = "Mode", type = "int32" }]
output_args = [{ name = "Current", type = "int32" }]
"#,
        );
        validate_points(&by_int).expect("Int32 参数应可写入枚举点位");

        let by_label = enum_points(
            r#"
[[methods]]
id = "SetModeLabel"
display_name = "Set Mode Label"
parent = "Process"
role = "operator"
target = "Mode"
input_args = [{ name = "Mode", type = "string" }]
"#,
        );
        validate_points(&by_label).expect("String 标签参数应可写入枚举点位");
    }

    #[test]
    fn enum_method_rejects_invalid_value_and_arguments() {
        let bad_fixed = enum_points(
            r#"
[[methods]]
id = "SetModeFixed"
display_name = "Set Mode Fixed"
parent = "Process"
role = "operator"
target = "Mode"
value = "Nope"
"#,
        );
        let error = validate_points(&bad_fixed).expect_err("未知变体名应报错");
        assert!(error.to_string().contains("枚举"), "{error}");

        let bad_number = enum_points(
            r#"
[[methods]]
id = "SetModeNumber"
display_name = "Set Mode Number"
parent = "Process"
role = "operator"
target = "Mode"
value = 5
"#,
        );
        let error = validate_points(&bad_number).expect_err("未定义枚举值应报错");
        assert!(error.to_string().contains("没有值为 5 的变体"), "{error}");

        let double_input = enum_points(
            r#"
[[methods]]
id = "SetModeDouble"
display_name = "Set Mode Double"
parent = "Process"
role = "operator"
target = "Mode"
input_args = [{ name = "Mode", type = "double" }]
"#,
        );
        let error = validate_points(&double_input).expect_err("Double 参数不能写枚举");
        assert!(error.to_string().contains("无法写入"), "{error}");

        let string_output = enum_points(
            r#"
[[methods]]
id = "SetModeOutputString"
display_name = "Set Mode Output"
parent = "Process"
role = "operator"
target = "Mode"
input_args = [{ name = "Mode", type = "int32" }]
output_args = [{ name = "Current", type = "string" }]
"#,
        );
        let error = validate_points(&string_output).expect_err("String 输出不能返回枚举");
        assert!(error.to_string().contains("无法返回"), "{error}");
    }

    #[test]
    fn input_argument_method_supports_uint32_to_int64() {
        let config = parse(
            r#"
[[methods]]
id = "SetCounter"
display_name = "Set Counter"
parent = "Process"
role = "operator"
target = "Counter"
input_args = [{ name = "Value", type = "uint32" }]
output_args = [{ name = "Current", type = "uint32" }]
"#,
        );

        validate_points(&config).expect("UInt32 参数应可映射到 Int64 点位");
    }

    #[test]
    fn fixed_value_and_input_argument_conflict() {
        let config = parse(
            r#"
[[methods]]
id = "SetCounter"
display_name = "Set Counter"
parent = "Process"
role = "operator"
target = "Counter"
value = 0
input_args = [{ name = "Value", type = "int64" }]
"#,
        );

        let error = validate_points(&config).expect_err("固定值与输入参数不能同时存在");
        assert!(
            error.to_string().contains("不能再配置 input_args"),
            "{error}"
        );
    }

    #[test]
    fn missing_value_and_input_argument_is_rejected() {
        let config = parse(
            r#"
[[methods]]
id = "SetCounter"
display_name = "Set Counter"
parent = "Process"
role = "operator"
target = "Counter"
"#,
        );

        let error = validate_points(&config).expect_err("缺少 value 和 input_args 应报错");
        assert!(
            error.to_string().contains("必须配置一个 input_args"),
            "{error}"
        );
    }

    #[test]
    fn method_target_must_be_writable() {
        let config = parse(
            r#"
[[points]]
id = "ReadOnlyValue"
parent = "Process"
browse_name = "ReadOnlyValue"
display_name = "ReadOnlyValue"
data_type = "int64"
initial_value = 0
access = "read_only"

[[methods]]
id = "ResetReadOnly"
display_name = "Reset ReadOnly"
parent = "Process"
role = "operator"
target = "ReadOnlyValue"
value = 0
"#,
        );

        let error = validate_points(&config).expect_err("只读点位不能作为方法写入目标");
        assert!(error.to_string().contains("只读"), "{error}");
    }

    #[test]
    fn method_id_cannot_collide_with_point() {
        let config = parse(
            r#"
[[methods]]
id = "Counter"
display_name = "Counter Method"
parent = "Process"
role = "operator"
target = "Counter"
value = 0
"#,
        );

        let error = validate_points(&config).expect_err("方法 ID 与点位 ID 不能重复");
        assert!(error.to_string().contains("节点 ID 重复"), "{error}");
    }

    #[test]
    fn fixed_value_type_must_match_target() {
        let config = parse(
            r#"
[[methods]]
id = "ResetCounter"
display_name = "Reset Counter"
parent = "Process"
role = "operator"
target = "Running"
value = 0
"#,
        );

        let error = validate_points(&config).expect_err("Boolean 点位不能写整数");
        assert!(error.to_string().contains("value 与目标点位"), "{error}");
    }

    #[test]
    fn label_matches_node_id() {
        // 锁定参数类型映射到标准 Numeric NodeId，防止枚举分支写错
        assert_eq!(MethodArgType::Boolean.ua_data_type_id(), 1);
        assert_eq!(MethodArgType::Int32.ua_data_type_id(), 6);
        assert_eq!(MethodArgType::UInt32.ua_data_type_id(), 7);
        assert_eq!(MethodArgType::Int64.ua_data_type_id(), 8);
        assert_eq!(MethodArgType::Double.ua_data_type_id(), 11);
        assert_eq!(MethodArgType::String.ua_data_type_id(), 12);
        assert_eq!(MethodArgType::DoubleArray.ua_data_type_id(), 11);
        assert_eq!(MethodArgType::Int32Array.ua_data_type_id(), 6);
        assert_eq!(MethodArgType::DoubleArray.value_rank(), 1);
        assert_eq!(MethodArgType::Int32Array.value_rank(), 1);
        assert_eq!(MethodArgType::Double.value_rank(), -1);

        // label 本身是给人看的，这里只做一个防呆检查
        assert_eq!(MethodArgType::Boolean.label(), "Boolean");
        assert_eq!(MethodArgType::DoubleArray.label(), "Double[]");
        assert_eq!(MethodArgType::Int32Array.label(), "Int32[]");
    }

    const ARRAY_METHOD_POINTS: &str = r#"[[objects]]
id = "Process"
browse_name = "Process"
display_name = "Process"

[[points]]
id = "Samples"
parent = "Process"
browse_name = "Samples"
display_name = "Samples"
data_type = "double_array"
initial_value = [0.0]
access = "read_write"

[[points]]
id = "Levels"
parent = "Process"
browse_name = "Levels"
display_name = "Levels"
data_type = "int32_array"
initial_value = [0]
access = "read_write"
"#;

    fn parse_array(methods: &str) -> Result<PointsConfig, toml::de::Error> {
        toml::from_str(&format!("{ARRAY_METHOD_POINTS}{methods}"))
    }

    #[test]
    fn array_method_accepts_input_output_and_fixed_value() {
        let input_output = parse_array(
            r#"
[[methods]]
id = "SetSamples"
display_name = "Set Samples"
parent = "Process"
role = "operator"
target = "Samples"
input_args = [{ name = "Values", type = "double_array" }]
output_args = [{ name = "Current", type = "double_array" }]
"#,
        )
        .expect("解析数组方法配置失败");
        validate_points(&input_output).expect("Double[] 输入输出应可写 Double[] 点位");
        assert_eq!(
            input_output.methods[0]
                .input_arg()
                .unwrap()
                .data_type
                .value_rank(),
            1
        );

        let fixed = parse_array(
            r#"
[[methods]]
id = "ResetLevels"
display_name = "Reset Levels"
parent = "Process"
role = "operator"
target = "Levels"
value = [1, -2, 3]
output_args = [{ name = "Current", type = "int32_array" }]
"#,
        )
        .expect("解析固定数组方法配置失败");
        validate_points(&fixed).expect("固定 Int32[] 值应可写 Int32[] 点位");
    }

    #[test]
    fn array_method_rejects_mismatched_or_invalid_values() {
        let scalar_to_array = parse_array(
            r#"
[[methods]]
id = "BadScalar"
display_name = "Bad Scalar"
parent = "Process"
role = "operator"
target = "Samples"
input_args = [{ name = "Value", type = "double" }]
"#,
        )
        .expect("解析方法配置失败");
        let error = validate_points(&scalar_to_array).expect_err("标量参数不能写数组点位");
        assert!(error.to_string().contains("无法写入"), "{error}");

        let wrong_array = parse_array(
            r#"
[[methods]]
id = "BadArrayKind"
display_name = "Bad Array Kind"
parent = "Process"
role = "operator"
target = "Levels"
input_args = [{ name = "Values", type = "double_array" }]
"#,
        )
        .expect("解析方法配置失败");
        let error = validate_points(&wrong_array).expect_err("Double[] 不能写 Int32[] 点位");
        assert!(error.to_string().contains("无法写入"), "{error}");

        let bad_fixed = parse_array(
            r#"
[[methods]]
id = "BadFixed"
display_name = "Bad Fixed"
parent = "Process"
role = "operator"
target = "Levels"
value = [1, 3000000000]
"#,
        )
        .expect("解析方法配置失败");
        let error = validate_points(&bad_fixed).expect_err("超出 Int32 范围的固定数组应报错");
        assert!(error.to_string().contains("value 与目标点位"), "{error}");
    }

    const STRUCT_METHOD_POINTS: &str = r#"[[objects]]
id = "Process"
browse_name = "Process"
display_name = "Process"

[[struct_types]]
id = "Config"
display_name = "Config"
fields = [
  { name = "Gain", data_type = "double" },
]

[[struct_types]]
id = "OtherConfig"
display_name = "Other Config"
fields = [
  { name = "Gain", data_type = "double" },
]

[[points]]
id = "Settings"
parent = "Process"
browse_name = "Settings"
display_name = "Settings"
data_type = "structure"
struct_type = "Config"
initial_value = { Gain = 1.0 }
access = "read_write"
"#;

    fn parse_struct(methods: &str) -> Result<PointsConfig, toml::de::Error> {
        toml::from_str(&format!("{STRUCT_METHOD_POINTS}{methods}"))
    }

    #[test]
    fn structure_method_accepts_matching_input_and_output() {
        let config = parse_struct(
            r#"
[[methods]]
id = "SetSettings"
display_name = "Set Settings"
parent = "Process"
role = "operator"
target = "Settings"
input_args = [{ name = "Value", type = "structure", struct_type = "Config" }]
output_args = [{ name = "Current", type = "structure", struct_type = "Config" }]
"#,
        )
        .expect("解析结构方法配置失败");
        validate_points(&config).expect("结构输入/输出与目标 struct_type 一致应通过");
        assert_eq!(MethodArgType::Structure.ua_data_type_id(), 22);
        assert_eq!(MethodArgType::Structure.value_rank(), -1);
        assert_eq!(MethodArgType::Structure.label(), "Structure");
        assert!(!MethodArgType::Structure.is_array());
    }

    #[test]
    fn structure_method_rejects_invalid_configuration() {
        let missing_struct_type = parse_struct(
            r#"
[[methods]]
id = "SetSettings"
display_name = "Set Settings"
parent = "Process"
role = "operator"
target = "Settings"
input_args = [{ name = "Value", type = "structure" }]
"#,
        )
        .expect("解析方法配置失败");
        let error =
            validate_points(&missing_struct_type).expect_err("结构参数缺少 struct_type 应报错");
        assert!(
            error.to_string().contains("必须配置 struct_type"),
            "{error}"
        );

        let unknown_struct_type = parse_struct(
            r#"
[[methods]]
id = "SetSettings"
display_name = "Set Settings"
parent = "Process"
role = "operator"
target = "Settings"
input_args = [{ name = "Value", type = "structure", struct_type = "Missing" }]
"#,
        )
        .expect("解析方法配置失败");
        let error = validate_points(&unknown_struct_type).expect_err("未知结构类型应报错");
        assert!(
            error.to_string().contains("不存在的结构类型 Missing"),
            "{error}"
        );

        let mismatched_input = parse_struct(
            r#"
[[methods]]
id = "SetSettings"
display_name = "Set Settings"
parent = "Process"
role = "operator"
target = "Settings"
input_args = [{ name = "Value", type = "structure", struct_type = "OtherConfig" }]
"#,
        )
        .expect("解析方法配置失败");
        let error = validate_points(&mismatched_input).expect_err("输入结构类型不一致应报错");
        assert!(
            error.to_string().contains("struct_type") && error.to_string().contains("不一致"),
            "{error}"
        );

        let mismatched_output = parse_struct(
            r#"
[[methods]]
id = "SetSettings"
display_name = "Set Settings"
parent = "Process"
role = "operator"
target = "Settings"
input_args = [{ name = "Value", type = "structure", struct_type = "Config" }]
output_args = [{ name = "Current", type = "structure", struct_type = "OtherConfig" }]
"#,
        )
        .expect("解析方法配置失败");
        let error = validate_points(&mismatched_output).expect_err("输出结构类型不一致应报错");
        assert!(
            error.to_string().contains("struct_type") && error.to_string().contains("不一致"),
            "{error}"
        );

        let scalar_with_struct_type = parse_struct(
            r#"
[[methods]]
id = "SetSettings"
display_name = "Set Settings"
parent = "Process"
role = "operator"
target = "Settings"
input_args = [{ name = "Value", type = "double", struct_type = "Config" }]
"#,
        )
        .expect("解析方法配置失败");
        let error = validate_points(&scalar_with_struct_type)
            .expect_err("非 structure 参数配置 struct_type 应报错");
        assert!(
            error.to_string().contains("只有 type = \"structure\""),
            "{error}"
        );

        let fixed_structure = parse_struct(
            r#"
[[methods]]
id = "SetSettings"
display_name = "Set Settings"
parent = "Process"
role = "operator"
target = "Settings"
value = { Gain = 2.0 }
"#,
        )
        .expect("解析方法配置失败");
        let error = validate_points(&fixed_structure).expect_err("结构目标不支持固定 value");
        assert!(error.to_string().contains("固定 value"), "{error}");
    }
}
